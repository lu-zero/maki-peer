//! The shared spool directory: where it is and what lives under it.

use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde_json::Value;

pub const OWNERS_DIR: &str = "owners";
pub const INBOXES_DIR: &str = "inboxes";
pub const NODE_FILE: &str = "node.json";

/// The record limits every host enforces. The daemon must not write a record
/// a host refuses to read, nor read an unbounded file from the spool.
pub const MAX_BODY_BYTES: usize = 262_144;
pub const MAX_RECORD_BYTES: usize = MAX_BODY_BYTES + 4096;
pub const MESSAGE_PROTOCOL: u32 = 1;

/// Resolve the spool root the way every host does.
///
/// `MAKI_PEER_SPOOL` wins, then a `~/.maki` directory takes over every path,
/// then the XDG state directory. See `docs/architecture.md`.
pub fn resolve_spool(
    home: &Path,
    state_home: Option<&Path>,
    override_dir: Option<&Path>,
    legacy_is_dir: bool,
) -> PathBuf {
    if let Some(dir) = override_dir {
        return dir.to_path_buf();
    }
    if legacy_is_dir {
        return home.join(".maki").join("peers");
    }
    match state_home {
        Some(state) => state.join("maki").join("peers"),
        None => home.join(".local").join("state").join("maki").join("peers"),
    }
}

/// Peer and message ids: ASCII letters, digits, underscore and hyphen.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().count() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spool {
    root: PathBuf,
}

impl Spool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The spool this process uses, read from the environment.
    pub fn resolve() -> io::Result<Self> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;
        let state_home = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from);
        let override_dir = std::env::var_os("MAKI_PEER_SPOOL").map(PathBuf::from);
        let legacy_is_dir = home.join(".maki").is_dir();
        Ok(Self::new(resolve_spool(
            &home,
            state_home.as_deref(),
            override_dir.as_deref(),
            legacy_is_dir,
        )))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn owners_dir(&self) -> PathBuf {
        self.root.join(OWNERS_DIR)
    }

    pub fn inboxes_dir(&self) -> PathBuf {
        self.root.join(INBOXES_DIR)
    }

    pub fn inbox_dir(&self, peer: &str) -> PathBuf {
        self.inboxes_dir().join(peer)
    }

    pub fn prepare(&self) -> io::Result<()> {
        std::fs::create_dir_all(self.owners_dir())?;
        std::fs::create_dir_all(self.inboxes_dir())
    }

    pub fn inbox_files(&self, peer: &str) -> io::Result<Vec<PathBuf>> {
        let entries = match std::fs::read_dir(self.inbox_dir(peer)) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let mut paths = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            if file_type.is_file() && path.extension().is_some_and(|ext| ext == "json") {
                paths.push(path);
            }
        }
        paths.sort();
        Ok(paths)
    }

    pub fn owner_path(&self, id: &str) -> PathBuf {
        self.owners_dir().join(format!("{id}.json"))
    }

    /// Every owner record on disk, claims and temporaries excluded.
    pub fn owner_files(&self) -> io::Result<Vec<PathBuf>> {
        let entries = match std::fs::read_dir(self.owners_dir()) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let mut paths = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            if file_type.is_file() && path.extension().is_some_and(|ext| ext == "json") {
                paths.push(path);
            }
        }
        paths.sort();
        Ok(paths)
    }

    pub fn read_record(&self, path: &Path) -> io::Result<Value> {
        let file = std::fs::File::open(path)?;
        if file.metadata()?.len() > MAX_RECORD_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record is too large",
            ));
        }
        let mut bytes = Vec::new();
        // Bound the read itself: a file can grow between metadata and read.
        file.take(MAX_RECORD_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record is too large",
            ));
        }
        serde_json::from_slice(&bytes)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }

    /// Write a record atomically, the way the hosts do.
    pub fn write_record(&self, path: &Path, value: &Value) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = encode_record(value)?;
        let temp = temp_path(path);
        let result = std::fs::write(&temp, &bytes).and_then(|()| std::fs::rename(&temp, path));
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }

    /// Write a record only if nothing is at `path` yet, atomically. Returns
    /// whether this call wrote it.
    pub fn write_record_new(&self, path: &Path, value: &Value) -> io::Result<bool> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = encode_record(value)?;
        let temp = temp_path(path);
        let result = (|| -> io::Result<bool> {
            std::fs::write(&temp, &bytes)?;
            match std::fs::hard_link(&temp, path) {
                Ok(()) => Ok(true),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(false),
                Err(err) => Err(err),
            }
        })();
        let _ = std::fs::remove_file(&temp);
        result
    }
}

fn encode_record(value: &Value) -> io::Result<Vec<u8>> {
    let bytes =
        serde_json::to_vec(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "record is too large",
        ));
    }
    Ok(bytes)
}

/// A unique temporary name in the same directory as `path`, so a rename or
/// hard link is atomic and two writers never share a temporary.
pub fn temp_path(path: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    path.with_extension(format!("{}.{seq}.tmp", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_override_wins_over_everything() {
        let home = Path::new("/home/u");
        let override_dir = Path::new("/tmp/spool");
        assert_eq!(
            resolve_spool(home, Some(Path::new("/state")), Some(override_dir), true),
            PathBuf::from("/tmp/spool")
        );
    }

    #[test]
    fn write_record_new_never_overwrites_and_enforces_the_size_cap() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path().join("spool"));
        let path = spool.owner_path("mk-1");
        assert!(
            spool
                .write_record_new(&path, &serde_json::json!({ "id": "first" }))
                .unwrap()
        );
        assert!(
            !spool
                .write_record_new(&path, &serde_json::json!({ "id": "second" }))
                .unwrap()
        );
        assert_eq!(
            spool.read_record(&path).unwrap()["id"],
            serde_json::json!("first")
        );

        let big = serde_json::json!({ "body": "x".repeat(MAX_RECORD_BYTES) });
        let err = spool
            .write_record_new(&spool.owner_path("mk-2"), &big)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!spool.owner_path("mk-2").exists());
    }

    #[test]
    fn a_legacy_maki_directory_takes_over_the_state_dir() {
        assert_eq!(
            resolve_spool(Path::new("/home/u"), Some(Path::new("/state")), None, true),
            PathBuf::from("/home/u/.maki/peers")
        );
    }

    #[test]
    fn the_state_dir_is_used_without_a_legacy_directory() {
        assert_eq!(
            resolve_spool(Path::new("/home/u"), Some(Path::new("/state")), None, false),
            PathBuf::from("/state/maki/peers")
        );
        assert_eq!(
            resolve_spool(Path::new("/home/u"), None, None, false),
            PathBuf::from("/home/u/.local/state/maki/peers")
        );
    }
}
