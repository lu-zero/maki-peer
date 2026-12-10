//! The shared spool directory: where it is and what lives under it.

use std::{
    io,
    path::{Path, PathBuf},
};

pub const OWNERS_DIR: &str = "owners";
pub const INBOXES_DIR: &str = "inboxes";
pub const NODE_FILE: &str = "node.json";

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
