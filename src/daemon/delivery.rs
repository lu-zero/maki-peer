//! Moving inbox messages between nodes.
//!
//! A message keeps its id as its file name, and only the time left on it
//! crosses the wire. The receiver turns that back into an absolute expiry with
//! its own clock, so two machines never have to agree on the time.

use std::{
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
};

use serde_json::Value;

use super::spool::{self, Spool};

#[derive(Clone, Debug, PartialEq)]
pub struct Pending {
    pub to: String,
    pub id: String,
    pub path: PathBuf,
    pub remaining_ms: u64,
    pub record: Value,
}

/// Messages waiting in the inboxes of peers this node owns, expired ones
/// removed on the way.
pub fn pending_for(spool: &Spool, owned: &BTreeSet<String>, now: f64) -> io::Result<Vec<Pending>> {
    let mut pending = Vec::new();
    for peer in owned {
        for path in spool.inbox_files(peer)? {
            let Ok(record) = spool.read_record(&path) else {
                continue;
            };
            let Some(id) = record.get("id").and_then(Value::as_str) else {
                continue;
            };
            if record.get("to").and_then(Value::as_str) != Some(peer) {
                continue;
            }
            let Some(expires) = record.get("expires").and_then(Value::as_f64) else {
                continue;
            };
            let remaining = expires - now;
            if remaining <= 0.0 {
                std::fs::remove_file(&path)?;
                continue;
            }
            pending.push(Pending {
                to: peer.clone(),
                id: id.to_owned(),
                path,
                remaining_ms: (remaining * 1000.0) as u64,
                record,
            });
        }
    }
    pending.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(pending)
}

/// Land one message from a peer.
///
/// Returns whether to acknowledge it: a written, already present, already
/// claimed or expired message is done, while a malformed one is refused and
/// left for the sender to retry.
pub fn land(
    spool: &Spool,
    to: &str,
    id: &str,
    remaining_ms: u64,
    record: &Value,
    now: f64,
) -> io::Result<bool> {
    if !spool::valid_id(to) || !spool::valid_id(id) {
        return Ok(false);
    }
    if record.get("id").and_then(Value::as_str) != Some(id)
        || record.get("to").and_then(Value::as_str) != Some(to)
    {
        return Ok(false);
    }
    if remaining_ms == 0 {
        return Ok(true);
    }
    let dir = spool.inbox_dir(to);
    let path = dir.join(format!("{id}.json"));
    if path.exists() || claimed(&dir, id)? {
        return Ok(true);
    }
    let mut record = record.clone();
    record["expires"] = Value::from(now + remaining_ms as f64 / 1000.0);
    spool.write_record(&path, &record)?;
    Ok(true)
}

fn claimed(dir: &Path, id: &str) -> io::Result<bool> {
    let prefix = format!("{id}.json.");
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str()
            && name.starts_with(&prefix)
            && name.ends_with(".claim")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn spool(dir: &Path) -> Spool {
        let spool = Spool::new(dir.join("spool"));
        spool.prepare().unwrap();
        spool
    }

    fn message(to: &str, id: &str, expires: f64) -> Value {
        json!({
            "protocol": 1,
            "id": id,
            "from": "mk-a",
            "from_name": "maki-a",
            "to": to,
            "kind": "observation",
            "body": "hello",
            "created": 1.0,
            "expires": expires,
            "origin": { "host": "maki", "node": "node-a" }
        })
    }

    #[test]
    fn pending_carries_the_time_left_and_drops_expired_files() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool(dir.path());
        let owned = BTreeSet::from(["mk-b".to_owned()]);
        spool
            .write_record(
                &spool.inbox_dir("mk-b").join("live.json"),
                &message("mk-b", "live", 110.0),
            )
            .unwrap();
        spool
            .write_record(
                &spool.inbox_dir("mk-b").join("dead.json"),
                &message("mk-b", "dead", 90.0),
            )
            .unwrap();
        spool
            .write_record(
                &spool.inbox_dir("mk-c").join("other.json"),
                &message("mk-c", "other", 110.0),
            )
            .unwrap();

        let pending = pending_for(&spool, &owned, 100.0).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, "live");
        assert_eq!(pending[0].remaining_ms, 10_000);
        assert!(!spool.inbox_dir("mk-b").join("dead.json").exists());
        assert!(spool.inbox_dir("mk-c").join("other.json").exists());
    }

    #[test]
    fn land_restamps_the_expiry_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool(dir.path());
        let record = message("mk-b", "m1", 50.0);

        assert!(land(&spool, "mk-b", "m1", 5_000, &record, 1_000.0).unwrap());
        let landed = spool
            .read_record(&spool.inbox_dir("mk-b").join("m1.json"))
            .unwrap();
        assert_eq!(landed["expires"], json!(1_005.0));

        assert!(land(&spool, "mk-b", "m1", 5_000, &record, 2_000.0).unwrap());
        let again = spool
            .read_record(&spool.inbox_dir("mk-b").join("m1.json"))
            .unwrap();
        assert_eq!(again["expires"], json!(1_005.0));
    }

    #[test]
    fn land_refuses_a_record_that_does_not_match_its_envelope() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool(dir.path());
        let record = message("mk-b", "m1", 50.0);

        assert!(land(&spool, "mk-b", "m1", 0, &record, 1_000.0).unwrap());
        assert!(!spool.inbox_dir("mk-b").join("m1.json").exists());

        assert!(!land(&spool, "mk-b", "m2", 5_000, &record, 1_000.0).unwrap());
        assert!(!land(&spool, "../escape", "m1", 5_000, &record, 1_000.0).unwrap());
    }

    #[test]
    fn land_does_not_duplicate_a_claimed_message() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool(dir.path());
        let inbox = spool.inbox_dir("mk-b");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::write(inbox.join("m1.json.grok-1.claim"), "{}").unwrap();

        assert!(
            land(
                &spool,
                "mk-b",
                "m1",
                5_000,
                &message("mk-b", "m1", 50.0),
                1_000.0
            )
            .unwrap()
        );
        assert!(!inbox.join("m1.json").exists());
    }
}
