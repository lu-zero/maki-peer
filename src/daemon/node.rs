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
    thread::sleep,
    time::Duration,
};

use serde_json::Value;

use super::spool::NODE_FILE;

const MAX_ID_CHARS: usize = 128;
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
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        Some(Self { id, name })
    }
}

/// Read the node identity, creating it on first use.
///
/// Creation is `create_new`, so a race leaves exactly one winner and every
/// loser reads the winner's file. A file that exists but has no id yet is
/// retried briefly, then reported as an error rather than overwritten.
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
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(mut file) => {
                let node = Node {
                    id: random_id()?,
                    name: None,
                };
                file.write_all(node.encode().as_bytes())?;
                file.sync_all()?;
                return Ok(node);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => sleep(READ_RETRY_DELAY),
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{} has no node id", path.display()),
    ))
}

fn read(path: &Path) -> io::Result<Option<Node>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    Ok(Node::parse(&text))
}

fn valid_id(id: &str) -> Option<String> {
    let id = id.trim();
    if id.is_empty() || id.chars().count() > MAX_ID_CHARS {
        return None;
    }
    id.chars()
        .all(|c| c.is_ascii_graphic())
        .then(|| id.to_owned())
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
