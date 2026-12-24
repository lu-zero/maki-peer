//! The node identity shared by every host on this machine.
//!
//! `node.json` lives in the spool root and is created once. The daemon writes
//! it and the other hosts read it, so a record from this machine carries the
//! same `origin.node` whoever wrote it.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    thread::sleep,
    time::Duration,
};

use serde_json::Value;

use super::spool::NODE_FILE;

const MAX_ID_CHARS: usize = 128;
const MAX_NAME_CHARS: usize = 64;
const READ_RETRIES: usize = 20;
const READ_RETRY_DELAY: Duration = Duration::from_millis(10);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub id: String,
    pub name: Option<String>,
}

impl Node {
    pub fn encode(&self) -> String {
        let mut value = serde_json::json!({ "id": self.id });
        if let Some(name) = &self.name {
            value["name"] = Value::String(name.clone());
        }
        value.to_string()
    }

    pub fn parse(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text).ok()?;
        let id = valid_id(value.get("id")?.as_str()?)?;
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .and_then(sanitize_name);
        Some(Self { id, name })
    }
}

/// The display name is free text printed on the status line, so keep it on
/// one line and bounded.
fn sanitize_name(name: &str) -> Option<String> {
    let flat = name
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>();
    let collapsed = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    Some(collapsed.chars().take(MAX_NAME_CHARS).collect())
}

/// Read the node identity, creating it on first use.
///
/// Creation writes a complete temporary file and hard-links it into place, so
/// a race leaves exactly one winner, every loser reads the winner's file, and
/// a crash never leaves an empty `node.json` behind. A file that exists but
/// has no id is retried briefly, then reported as an error rather than
/// overwritten.
pub fn load_or_create(spool_root: &Path) -> io::Result<Node> {
    std::fs::create_dir_all(spool_root)?;
    let path = spool_root.join(NODE_FILE);
    for attempt in 0..=READ_RETRIES {
        if let Some(node) = read(&path)? {
            return Ok(node);
        }
        if attempt == READ_RETRIES {
            break;
        }
        let node = Node {
            id: random_id()?,
            name: None,
        };
        if create_once(&path, &node)? {
            return Ok(node);
        }
        sleep(READ_RETRY_DELAY);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{} has no node id", path.display()),
    ))
}

/// Write a complete identity file and link it into place only if `path` does
/// not exist yet. Returns whether this caller was the one that created it.
fn create_once(path: &Path, node: &Node) -> io::Result<bool> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(".{NODE_FILE}.{}.{seq}.tmp", std::process::id()));
    let written = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        let result = file
            .write_all(node.encode().as_bytes())
            .and_then(|()| file.sync_all());
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    })();
    written
        .and_then(|()| match std::fs::hard_link(&temp, path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(err) => Err(err),
        })
        .inspect(|_| {
            let _ = std::fs::remove_file(&temp);
        })
}

fn read(path: &Path) -> io::Result<Option<Node>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    Ok(Node::parse(&text))
}

pub fn valid_id(id: &str) -> Option<String> {
    let id = id.trim();
    if id.chars().count() > MAX_ID_CHARS || !super::spool::valid_id(id) {
        return None;
    }
    Some(id.to_owned())
}

fn random_id() -> io::Result<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let mut id = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        id.push(HEX[(byte >> 4) as usize] as char);
        id.push(HEX[(byte & 0xf) as usize] as char);
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_once_and_keeps_the_same_id() {
        let dir = tempfile::tempdir().unwrap();
        let first = load_or_create(dir.path()).unwrap();
        let second = load_or_create(dir.path()).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.id.len(), 32);
        assert!(first.id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn an_existing_file_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(NODE_FILE),
            r#"{"id":"node-a","name":"desk"}"#,
        )
        .unwrap();
        let node = load_or_create(dir.path()).unwrap();
        assert_eq!(node.id, "node-a");
        assert_eq!(node.name.as_deref(), Some("desk"));
        assert!(
            std::fs::read_to_string(dir.path().join(NODE_FILE))
                .unwrap()
                .contains("node-a")
        );
    }

    #[test]
    fn a_display_name_is_one_safe_line() {
        let node = Node::parse(r#"{"id":"node-a","name":" desk\n\u001b[31m evil "}"#).unwrap();
        assert_eq!(node.name.as_deref(), Some("desk [31m evil"));
        let blank = Node::parse(r#"{"id":"node-a","name":"\n\t"}"#).unwrap();
        assert_eq!(blank.name, None);
    }

    #[test]
    fn a_file_without_a_valid_id_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(NODE_FILE), r#"{"id":""}"#).unwrap();
        assert!(load_or_create(dir.path()).is_err());
    }

    #[test]
    fn concurrent_creators_agree_on_one_id() {
        let dir = tempfile::tempdir().unwrap();
        let ids = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| load_or_create(dir.path()).unwrap().id))
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(ids.windows(2).all(|pair| pair[0] == pair[1]), "{ids:?}");
    }
}
