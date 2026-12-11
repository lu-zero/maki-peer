//! One session over a link: presence both ways, and mail to this peer.
//!
//! Each side sends the change in its local owner set every period. The
//! receiver stamps arrivals with its own clock, so only a peer that keeps
//! sending stays live.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::PathBuf,
    time::{Duration, Instant},
};

use serde_json::Value;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::{self, MissedTickBehavior},
};

use super::{delivery, node::Node, presence, proto::Wire, spool::Spool, transport::link::Link};

pub const PRESENCE_PERIOD: Duration = Duration::from_secs(2);

const RETRY: Duration = Duration::from_secs(5);

pub async fn run<S>(
    link: &mut Link<S>,
    spool: &Spool,
    node: &Node,
    period: Duration,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let source = link.peer().node.clone();
    let mut sent: BTreeMap<String, Value> = BTreeMap::new();
    let mut in_flight: BTreeMap<String, Flight> = BTreeMap::new();
    let mut ticker = time::interval(period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let now = presence::now_secs();
                let current = presence::local_snapshot(spool, node, now)?;
                let (upsert, remove) = diff(&sent, &current);
                if !upsert.is_empty() || !remove.is_empty() {
                    link.send(&Wire::Presence { upsert, remove }).await?;
                    sent = current;
                }
                forward(link, spool, &source, &mut in_flight, now).await?;
            }
            frame = link.recv() => {
                match frame? {
                    Some(Wire::Presence { upsert, remove }) => {
                        let now = presence::now_secs();
                        presence::accept(spool, node, &source, &upsert, now)?;
                        presence::forget(spool, node, &source, &remove)?;
                    }
                    Some(Wire::Message { id, to, remaining_ms, record }) => {
                        let now = presence::now_secs();
                        if delivery::land(spool, &to, &id, remaining_ms, &record, now)? {
                            link.send(&Wire::Ack { id }).await?;
                        }
                    }
                    Some(Wire::Ack { id }) => {
                        if let Some(flight) = in_flight.remove(&id) {
                            let _ = std::fs::remove_file(flight.path);
                        }
                    }
                    Some(Wire::Ping { t }) => link.send(&Wire::Pong { t }).await?,
                    Some(Wire::Pong { .. }) => {}
                    Some(Wire::Bye { .. }) | None => return Ok(()),
                    Some(_) => {}
                }
            }
        }
    }
}

struct Flight {
    path: PathBuf,
    sent: Instant,
}

/// Send what waits for this peer, retrying unacknowledged messages.
async fn forward<S>(
    link: &mut Link<S>,
    spool: &Spool,
    source: &str,
    in_flight: &mut BTreeMap<String, Flight>,
    now: f64,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let owned: BTreeSet<String> = presence::owned_by(spool, source, now)?
        .into_keys()
        .collect();
    let pending = delivery::pending_for(spool, &owned, now)?;
    let waiting: BTreeSet<String> = pending.iter().map(|message| message.id.clone()).collect();
    in_flight.retain(|id, _| waiting.contains(id));
    for message in pending {
        if let Some(flight) = in_flight.get(&message.id)
            && flight.sent.elapsed() < RETRY
        {
            continue;
        }
        link.send(&Wire::Message {
            id: message.id.clone(),
            to: message.to,
            remaining_ms: message.remaining_ms,
            record: message.record,
        })
        .await?;
        in_flight.insert(
            message.id,
            Flight {
                path: message.path,
                sent: Instant::now(),
            },
        );
    }
    Ok(())
}

fn diff(
    sent: &BTreeMap<String, Value>,
    current: &BTreeMap<String, Value>,
) -> (Vec<Value>, Vec<String>) {
    let mut upsert = Vec::new();
    for (id, record) in current {
        if sent.get(id) != Some(record) {
            upsert.push(record.clone());
        }
    }
    let remove = sent
        .keys()
        .filter(|id| !current.contains_key(*id))
        .cloned()
        .collect();
    (upsert, remove)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::daemon::transport::link::Link;

    fn node(id: &str) -> Node {
        Node {
            id: id.to_owned(),
            name: None,
        }
    }

    fn owner(id: &str, node: &str, last_seen: f64) -> Value {
        json!({
            "protocol": 1,
            "id": id,
            "name": id,
            "started": 1.0,
            "last_seen": last_seen,
            "status": "idle",
            "origin": { "host": "maki", "node": node }
        })
    }

    #[tokio::test]
    async fn two_sessions_exchange_presence() {
        let dir = tempfile::tempdir().unwrap();
        let spool_a = Spool::new(dir.path().join("a"));
        let spool_b = Spool::new(dir.path().join("b"));
        spool_a.prepare().unwrap();
        spool_b.prepare().unwrap();
        spool_a
            .write_record(
                &spool_a.owner_path("mk-a"),
                &owner("mk-a", "node-a", presence::now_secs()),
            )
            .unwrap();

        let (node_a, node_b) = (node("node-a"), node("node-b"));
        let landed = spool_b.owner_path("mk-a");
        let spool_b_task = spool_b.clone();
        let (stream_a, stream_b) = tokio::io::duplex(64 * 1024);
        let task = tokio::spawn(async move {
            let (link_a, link_b) = tokio::join!(
                Link::connect(stream_a, &node_a),
                Link::connect(stream_b, &node_b)
            );
            let (mut link_a, mut link_b) = (link_a.unwrap(), link_b.unwrap());
            tokio::join!(
                run(&mut link_a, &spool_a, &node_a, Duration::from_millis(10)),
                run(
                    &mut link_b,
                    &spool_b_task,
                    &node_b,
                    Duration::from_millis(10)
                ),
            )
        });

        tokio::time::timeout(Duration::from_secs(2), async {
            while !landed.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        task.abort();

        let record = spool_b.read_record(&landed).unwrap();
        assert_eq!(record["origin"]["node"], json!("node-a"));
    }

    async fn wait_for(what: &str, check: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while !check() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    #[tokio::test]
    async fn a_message_reaches_the_peer_node_and_is_acknowledged() {
        let dir = tempfile::tempdir().unwrap();
        let spool_a = Spool::new(dir.path().join("a"));
        let spool_b = Spool::new(dir.path().join("b"));
        spool_a.prepare().unwrap();
        spool_b.prepare().unwrap();
        let now = presence::now_secs();
        spool_a
            .write_record(&spool_a.owner_path("mk-a"), &owner("mk-a", "node-a", now))
            .unwrap();
        spool_b
            .write_record(&spool_b.owner_path("mk-b"), &owner("mk-b", "node-b", now))
            .unwrap();

        let (node_a, node_b) = (node("node-a"), node("node-b"));
        let (task_a, task_b) = (spool_a.clone(), spool_b.clone());
        let (stream_a, stream_b) = tokio::io::duplex(256 * 1024);
        let task = tokio::spawn(async move {
            let (link_a, link_b) = tokio::join!(
                Link::connect(stream_a, &node_a),
                Link::connect(stream_b, &node_b)
            );
            let (mut link_a, mut link_b) = (link_a.unwrap(), link_b.unwrap());
            tokio::join!(
                run(&mut link_a, &task_a, &node_a, Duration::from_millis(10)),
                run(&mut link_b, &task_b, &node_b, Duration::from_millis(10)),
            )
        });

        let replicated = spool_a.owner_path("mk-b");
        wait_for("mk-b to reach node a", || replicated.exists()).await;

        let message = json!({
            "protocol": 1,
            "id": "m1",
            "from": "mk-a",
            "from_name": "maki-a",
            "to": "mk-b",
            "kind": "observation",
            "body": "hello",
            "created": now,
            "expires": now + 300.0,
            "origin": { "host": "maki", "node": "node-a" }
        });
        let source = spool_a.inbox_dir("mk-b").join("m1.json");
        spool_a.write_record(&source, &message).unwrap();

        let landed = spool_b.inbox_dir("mk-b").join("m1.json");
        wait_for("the message to land on node b", || landed.exists()).await;
        wait_for("the sender copy to be acknowledged", || !source.exists()).await;
        task.abort();

        let record = spool_b.read_record(&landed).unwrap();
        assert_eq!(record["body"], json!("hello"));
        assert_eq!(record["origin"]["node"], json!("node-a"));
    }

    #[test]
    fn a_diff_carries_only_what_changed() {
        let sent = BTreeMap::from([
            ("a".to_owned(), json!({ "id": "a" })),
            ("b".to_owned(), json!({ "id": "b" })),
        ]);
        let current = BTreeMap::from([
            ("a".to_owned(), json!({ "id": "a" })),
            ("c".to_owned(), json!({ "id": "c" })),
        ]);
        let (upsert, remove) = diff(&sent, &current);
        assert_eq!(upsert, vec![json!({ "id": "c" })]);
        assert_eq!(remove, vec!["b".to_owned()]);
    }
}
