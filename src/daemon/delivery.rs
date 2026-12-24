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
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
                continue;
            }
            pending.push(Pending {
                to: peer.clone(),
                id: id.to_owned(),
                path,
                // Round up: truncating a sub-millisecond remainder would make
                // `land` treat a still-live message as expired.
                remaining_ms: (remaining * 1000.0).ceil() as u64,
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
    if !spool::valid_id(to) || !spool::valid_id(id) || !valid_record(to, id, record) {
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
    // The rewritten expiry can be longer than the incoming one: refuse rather
    // than ack a record the hosts would reject, and never fail the link for it.
    let size = serde_json::to_vec(&record).map_or(usize::MAX, |bytes| bytes.len());
    if size > spool::MAX_RECORD_BYTES {
        return Ok(false);
    }
    // Never overwrite a record another writer landed there first.
    spool.write_record_new(&path, &record)?;
    Ok(true)
}

/// Whether every host will accept this record once it lands.
///
/// Acking a record a host refuses to parse loses the message: the sender
/// deletes its copy as soon as the ack arrives. Validate against the strictest
/// reader (Maki requires `from_name`, the TS half requires `created` and
/// `kind`) and keep the serialized size inside the hosts' record cap.
fn valid_record(to: &str, id: &str, record: &Value) -> bool {
    if record.get("protocol").and_then(Value::as_f64) != Some(spool::MESSAGE_PROTOCOL as f64) {
        return false;
    }
    if record.get("id").and_then(Value::as_str) != Some(id)
        || record.get("to").and_then(Value::as_str) != Some(to)
    {
        return false;
    }
    if !record
        .get("from")
        .and_then(Value::as_str)
        .is_some_and(spool::valid_id)
    {
        return false;
    }
    if !record.get("from_name").and_then(Value::as_str).is_some() {
        return false;
    }
    let Some(body) = record.get("body").and_then(Value::as_str) else {
        return false;
    };
    if body.len() > spool::MAX_BODY_BYTES {
        return false;
    }
    if !matches!(
        record.get("kind").and_then(Value::as_str),
        Some("observation" | "status")
    ) {
        return false;
    }
    for key in ["created", "expires"] {
        if !record
            .get(key)
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite)
        {
            return false;
        }
    }
    for key in ["session", "topic"] {
        if record.get(key).is_some_and(|value| !value.is_string()) {
            return false;
        }
    }
    if record.get("wake").is_some_and(|value| !value.is_boolean()) {
        return false;
    }
    serde_json::to_vec(record).is_ok_and(|bytes| bytes.len() <= spool::MAX_RECORD_BYTES)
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

    #[test]
    fn land_refuses_a_record_no_host_would_accept() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool(dir.path());

        let mut bad_kind = message("mk-b", "m1", 50.0);
        bad_kind["kind"] = json!("unknown");
        assert!(!land(&spool, "mk-b", "m1", 5_000, &bad_kind, 1_000.0).unwrap());

        let mut no_created = message("mk-b", "m1", 50.0);
        no_created.as_object_mut().unwrap().remove("created");
        assert!(!land(&spool, "mk-b", "m1", 5_000, &no_created, 1_000.0).unwrap());

        let mut oversized = message("mk-b", "m1", 50.0);
        oversized["body"] = json!("x".repeat(spool::MAX_BODY_BYTES + 1));
        assert!(!land(&spool, "mk-b", "m1", 5_000, &oversized, 1_000.0).unwrap());

        assert!(!spool.inbox_dir("mk-b").join("m1.json").exists());
    }

    #[test]
    fn land_refuses_a_record_that_crosses_the_cap_when_expiry_is_restamped() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool(dir.path());
        let mut base = message("mk-b", "m1", 50.0);
        base["body"] = json!("");
        let base_len = serde_json::to_vec(&base).unwrap().len();
        let extra = spool::MAX_RECORD_BYTES - 1 - base_len;
        let body = format!("{}{}", "\u{1}".repeat(extra / 6), "x".repeat(extra % 6));
        let mut record = base;
        record["body"] = json!(body);
        assert_eq!(
            serde_json::to_vec(&record).unwrap().len(),
            spool::MAX_RECORD_BYTES - 1
        );
        // 1005.0 is two bytes longer than 50.0.
        assert!(!land(&spool, "mk-b", "m1", 5_000, &record, 1_000.0).unwrap());
        assert!(!spool.inbox_dir("mk-b").join("m1.json").exists());
    }
}
