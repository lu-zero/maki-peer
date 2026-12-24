//! A polling watcher over the shared spool.
//!
//! Polling rather than inotify keeps the daemon portable and needs no extra
//! dependency. A record is identified by path, modification time and length,
//! which is enough for the small JSON records the hosts write.

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use super::spool::Spool;

pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Owner,
    Message,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Upsert { kind: Kind, path: PathBuf },
    Remove { kind: Kind, path: PathBuf },
}

impl Change {
    pub fn kind(&self) -> Kind {
        match self {
            Self::Upsert { kind, .. } | Self::Remove { kind, .. } => *kind,
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::Upsert { path, .. } | Self::Remove { path, .. } => path,
        }
    }
}

type Stamp = (Kind, SystemTime, u64);

pub struct Watcher {
    spool: Spool,
    interval: Duration,
    seen: BTreeMap<PathBuf, Stamp>,
}

impl Watcher {
    pub fn new(spool: Spool, interval: Duration) -> Self {
        Self {
            spool,
            interval,
            seen: BTreeMap::new(),
        }
    }

    /// Diff the spool against the previous scan.
    ///
    /// The first scan reports every record, which is what a starting daemon
    /// wants. Changes come back sorted by path.
    pub fn scan(&mut self) -> io::Result<Vec<Change>> {
        let mut current = BTreeMap::new();
        collect(&self.spool.owners_dir(), Kind::Owner, false, &mut current)?;
        collect(&self.spool.inboxes_dir(), Kind::Message, true, &mut current)?;

        let mut changes = Vec::new();
        for (path, stamp) in &current {
            if self.seen.get(path) != Some(stamp) {
                changes.push(Change::Upsert {
                    kind: stamp.0,
                    path: path.clone(),
                });
            }
        }
        for (path, stamp) in &self.seen {
            if !current.contains_key(path) {
                changes.push(Change::Remove {
                    kind: stamp.0,
                    path: path.clone(),
                });
            }
        }
        changes.sort_by(|a, b| a.path().cmp(b.path()));
        self.seen = current;
        Ok(changes)
    }

    /// Wait one interval, then scan.
    pub async fn next(&mut self) -> io::Result<Vec<Change>> {
        tokio::time::sleep(self.interval).await;
        self.scan()
    }
}

fn collect(
    dir: &Path,
    kind: Kind,
    nested: bool,
    out: &mut BTreeMap<PathBuf, Stamp>,
) -> io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let path = entry.path();
        // An entry can vanish between readdir and stat; skip it rather than
        // aborting the whole scan.
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        if nested && file_type.is_dir() {
            collect(&path, kind, false, out)?;
            continue;
        }
        if !file_type.is_file() || path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        out.insert(path, (kind, metadata.modified()?, metadata.len()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn watcher(dir: &Path) -> Watcher {
        let spool = Spool::new(dir);
        spool.prepare().unwrap();
        Watcher::new(spool, Duration::from_millis(1))
    }

    #[test]
    fn the_first_scan_reports_every_record() {
        let dir = tempfile::tempdir().unwrap();
        let mut watch = watcher(dir.path());
        fs::write(dir.path().join("owners/mk-a.json"), "{}").unwrap();
        fs::create_dir_all(dir.path().join("inboxes/mk-a")).unwrap();
        fs::write(dir.path().join("inboxes/mk-a/m1.json"), "{}").unwrap();

        assert_eq!(
            watch.scan().unwrap(),
            vec![
                Change::Upsert {
                    kind: Kind::Message,
                    path: dir.path().join("inboxes/mk-a/m1.json"),
                },
                Change::Upsert {
                    kind: Kind::Owner,
                    path: dir.path().join("owners/mk-a.json"),
                },
            ]
        );
        assert!(watch.scan().unwrap().is_empty());
    }

    #[test]
    fn a_changed_or_removed_record_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let mut watch = watcher(dir.path());
        let owner = dir.path().join("owners/mk-a.json");
        fs::write(&owner, "{}").unwrap();
        watch.scan().unwrap();

        fs::write(&owner, "{\"status\":\"idle\"}").unwrap();
        assert_eq!(
            watch.scan().unwrap(),
            vec![Change::Upsert {
                kind: Kind::Owner,
                path: owner.clone(),
            }]
        );

        fs::remove_file(&owner).unwrap();
        assert_eq!(
            watch.scan().unwrap(),
            vec![Change::Remove {
                kind: Kind::Owner,
                path: owner,
            }]
        );
    }

    #[test]
    fn claims_and_temporaries_are_not_records() {
        let dir = tempfile::tempdir().unwrap();
        let mut watch = watcher(dir.path());
        let inbox = dir.path().join("inboxes/mk-a");
        fs::create_dir_all(&inbox).unwrap();
        fs::write(inbox.join("m1.json.grok-1.claim"), "{}").unwrap();
        fs::write(inbox.join("m2.json.tmp"), "{}").unwrap();
        fs::write(inbox.join("m3.json"), "{}").unwrap();

        assert_eq!(
            watch.scan().unwrap(),
            vec![Change::Upsert {
                kind: Kind::Message,
                path: inbox.join("m3.json"),
            }]
        );
    }

    #[test]
    fn a_missing_spool_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let mut watch = Watcher::new(Spool::new(dir.path().join("missing")), DEFAULT_INTERVAL);
        assert!(watch.scan().unwrap().is_empty());
    }

    #[tokio::test]
    async fn next_waits_then_reports() {
        let dir = tempfile::tempdir().unwrap();
        let mut watch = watcher(dir.path());
        watch.scan().unwrap();
        fs::write(dir.path().join("owners/mk-b.json"), "{}").unwrap();
        assert_eq!(
            watch.next().await.unwrap(),
            vec![Change::Upsert {
                kind: Kind::Owner,
                path: dir.path().join("owners/mk-b.json"),
            }]
        );
    }
}
