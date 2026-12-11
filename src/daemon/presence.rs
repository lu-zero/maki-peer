//! Presence: which owner records are live, which node they belong to, and how
//! a peer's records land on this node.
//!
//! Remote records are stamped with this node's clock when they arrive, so a
//! peer that stops sending simply ages out through the usual stale window. No
//! clock on another machine is trusted for liveness.

use std::{collections::BTreeMap, io, path::Path};

use serde_json::Value;

use super::{
    node::Node,
    spool::{self, Spool},
};

pub const OWNER_STALE_SECS: f64 = 15.0;

#[derive(Debug, Default, PartialEq)]
pub struct Peers {
    pub local: Vec<Value>,
    pub remote: Vec<Value>,
}

pub fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

/// The live owner records on the spool, split into this node's and the rest.
///
/// A record without `origin.node` counts as local: only a local host could
/// have written it, since remote records always come through this daemon.
pub fn live_owners(spool: &Spool, node: &Node, now: f64) -> io::Result<Peers> {
    let mut local = BTreeMap::new();
    let mut remote = BTreeMap::new();
    for path in spool.owner_files()? {
        let Ok(record) = spool.read_record(&path) else {
            continue;
        };
        let Some(id) = record.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(last_seen) = record.get("last_seen").and_then(Value::as_f64) else {
            continue;
        };
        if now - last_seen > OWNER_STALE_SECS {
            continue;
        }
        match origin_node(&record) {
            Some(peer) if peer != node.id => remote.insert(id.to_owned(), record),
            _ => local.insert(id.to_owned(), record),
        };
    }
    Ok(Peers {
        local: local.into_values().collect(),
        remote: remote.into_values().collect(),
    })
}

/// Land a peer's presence records, stamping the receipt time and the source
/// node. A record that already belongs to a local peer is left alone.
pub fn accept(
    spool: &Spool,
    node: &Node,
    source: &str,
    records: &[Value],
    now: f64,
) -> io::Result<usize> {
    if source == node.id {
        return Ok(0);
    }
    let mut landed = 0;
    for record in records {
        let Some(id) = record.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !spool::valid_id(id) {
            continue;
        }
        if let Some(claimed) = origin_node(record)
            && claimed != source
        {
            continue;
        }
        let path = spool.owner_path(id);
        if local_owner(spool, &path, node)? {
            continue;
        }
        let mut record = record.clone();
        stamp(&mut record, source, now);
        spool.write_record(&path, &record)?;
        landed += 1;
    }
    Ok(landed)
}

/// This node's live owner records, keyed by peer id.
pub fn local_snapshot(spool: &Spool, node: &Node, now: f64) -> io::Result<BTreeMap<String, Value>> {
    let mut snapshot = BTreeMap::new();
    for record in live_owners(spool, node, now)?.local {
        if let Some(id) = record.get("id").and_then(Value::as_str) {
            snapshot.insert(id.to_owned(), record);
        }
    }
    Ok(snapshot)
}

/// Drop records a peer says it no longer has. A local record is never touched.
pub fn forget(spool: &Spool, node: &Node, source: &str, ids: &[String]) -> io::Result<usize> {
    if source == node.id {
        return Ok(0);
    }
    let mut removed = 0;
    for id in ids {
        if !spool::valid_id(id) {
            continue;
        }
        let path = spool.owner_path(id);
        match spool.read_record(&path) {
            Ok(record) if origin_node(&record) == Some(source) => {
                std::fs::remove_file(&path)?;
                removed += 1;
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(removed)
}

/// The live peer ids a node owns, by reading its replicated presence.
pub fn owned_by(spool: &Spool, source: &str, now: f64) -> io::Result<BTreeMap<String, Value>> {
    let mut owned = BTreeMap::new();
    for path in spool.owner_files()? {
        let Ok(record) = spool.read_record(&path) else {
            continue;
        };
        let Some(id) = record.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(last_seen) = record.get("last_seen").and_then(Value::as_f64) else {
            continue;
        };
        if now - last_seen > OWNER_STALE_SECS {
            continue;
        }
        if origin_node(&record) == Some(source) {
            owned.insert(id.to_owned(), record);
        }
    }
    Ok(owned)
}

fn origin_node(record: &Value) -> Option<&str> {
    record
        .get("origin")?
        .get("node")?
        .as_str()
        .filter(|node| !node.is_empty())
}

fn local_owner(spool: &Spool, path: &Path, node: &Node) -> io::Result<bool> {
    match spool.read_record(path) {
        Ok(record) => Ok(origin_node(&record).is_none_or(|origin| origin == node.id)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn stamp(record: &mut Value, source: &str, now: f64) {
    record["last_seen"] = Value::from(now);
    match record.get_mut("origin").and_then(Value::as_object_mut) {
        Some(origin) => {
            origin.insert("node".to_owned(), Value::from(source));
        }
        None => record["origin"] = serde_json::json!({ "node": source }),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn node(id: &str) -> Node {
        Node {
            id: id.to_owned(),
            name: None,
        }
    }

    fn spool(dir: &Path) -> Spool {
        let spool = Spool::new(dir.join("spool"));
        spool.prepare().unwrap();
        spool
    }

    fn owner(id: &str, node: Option<&str>, last_seen: f64) -> Value {
        let mut value = json!({
            "protocol": 1,
            "id": id,
            "name": id,
            "started": 1.0,
            "last_seen": last_seen,
            "status": "idle",
            "origin": { "host": "maki" }
        });
        if let Some(node) = node {
            value["origin"]["node"] = json!(node);
        }
        value
    }

    fn ids(records: &[Value]) -> Vec<String> {
        records
            .iter()
            .map(|record| record["id"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn live_owners_splits_by_node_and_drops_the_stale() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool(dir.path());
        spool
            .write_record(&spool.owner_path("mk-1"), &owner("mk-1", None, 100.0))
            .unwrap();
        spool
            .write_record(
                &spool.owner_path("mk-2"),
                &owner("mk-2", Some("node-a"), 100.0),
            )
            .unwrap();
        spool
            .write_record(
                &spool.owner_path("gk-3"),
                &owner("gk-3", Some("node-b"), 100.0),
            )
            .unwrap();
        spool
            .write_record(
                &spool.owner_path("gk-4"),
                &owner("gk-4", Some("node-b"), 10.0),
            )
            .unwrap();

        let peers = live_owners(&spool, &node("node-a"), 110.0).unwrap();
        assert_eq!(ids(&peers.local), vec!["mk-1", "mk-2"]);
        assert_eq!(ids(&peers.remote), vec!["gk-3"]);
    }

    #[test]
    fn accept_stamps_the_receipt_and_the_source_node() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool(dir.path());
        let landed = accept(
            &spool,
            &node("node-b"),
            "node-a",
            &[owner("mk-1", None, 1.0)],
            200.0,
        )
        .unwrap();
        assert_eq!(landed, 1);

        let record = spool.read_record(&spool.owner_path("mk-1")).unwrap();
        assert_eq!(record["last_seen"], json!(200.0));
        assert_eq!(record["origin"]["node"], json!("node-a"));
        assert_eq!(record["origin"]["host"], json!("maki"));
    }

    #[test]
    fn accept_keeps_a_local_peer() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool(dir.path());
        let local = owner("mk-1", Some("node-b"), 100.0);
        spool
            .write_record(&spool.owner_path("mk-1"), &local)
            .unwrap();

        let landed = accept(
            &spool,
            &node("node-b"),
            "node-a",
            &[owner("mk-1", None, 1.0)],
            200.0,
        )
        .unwrap();
        assert_eq!(landed, 0);
        assert_eq!(spool.read_record(&spool.owner_path("mk-1")).unwrap(), local);
    }

    #[test]
    fn accept_ignores_a_record_that_claims_another_node() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool(dir.path());
        let landed = accept(
            &spool,
            &node("node-b"),
            "node-a",
            &[owner("mk-1", Some("node-c"), 1.0)],
            200.0,
        )
        .unwrap();
        assert_eq!(landed, 0);
    }

    #[test]
    fn accept_rejects_a_bad_id() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool(dir.path());
        let landed = accept(
            &spool,
            &node("node-b"),
            "node-a",
            &[owner("../escape", None, 1.0)],
            200.0,
        )
        .unwrap();
        assert_eq!(landed, 0);
    }
}
