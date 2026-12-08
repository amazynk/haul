//! Durable state for Haul on redb: download checkpoints, the task list and measured link capacity.

#![forbid(unsafe_code)]

mod keyring;
mod tasks;
mod vault;

use std::{
    io,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime},
};

use haul_engine::{Checkpoint, Journal};
use haul_types::Rate;
pub use keyring::{KeyringVault, OsKeyring, Secrets, os_vault};
use redb::{Database, ReadableDatabase, TableDefinition, TableError};
use serde::{Serialize, de::DeserializeOwned};
pub use tasks::{TaskRecord, TaskStatus};
pub use vault::{ARCHIVE_PREFIX, Vault, task_login};

const CHECKPOINTS: TableDefinition<&str, &[u8]> = TableDefinition::new("checkpoints");
const LINKS: TableDefinition<&str, &[u8]> = TableDefinition::new("links");
const SETTINGS: TableDefinition<&str, &[u8]> = TableDefinition::new("settings");

/// Key for the link-capacity record until per-network detection lands.
pub const NETWORK: &str = "default";

/// Bumped on incompatible changes; older records are ignored. Additive fields use `#[serde(default)]`.
const FORMAT: u8 = 3;

#[derive(Debug)]
pub struct Store {
    db: Database,
}

impl Store {
    /// Opens the database at `path`, making it first if there's none. A new one is made whole
    /// under another name and then moved into place, so being killed while making it never
    /// leaves a file at `path` that isn't a database (Haul couldn't start after that).
    ///
    /// Only a `path` that's really not there is made: one that can't be looked at, or a link
    /// to somewhere that isn't there now (a disk not mounted), is an error, never replaced.
    pub fn open(path: &Path) -> io::Result<Self> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() && !path.try_exists()? => {
                let target = std::fs::read_link(path)?;
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("{} links to {}, which isn't there", path.display(), target.display()),
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => make(path)?,
            Err(e) => return Err(e),
        }
        Ok(Self { db: Database::create(path).map_err(io::Error::other)? })
    }

    /// Download capacity measured by the speed test for `network`.
    pub fn link_capacity(&self, network: &str) -> io::Result<Option<Rate>> {
        self.get(LINKS, network)
    }

    pub fn set_link_capacity(&self, network: &str, rate: Rate) -> io::Result<()> {
        self.put(LINKS, network, &rate)
    }

    /// A setting saved by `set_setting`; `None` if absent or unreadable.
    pub fn setting<T: DeserializeOwned>(&self, key: &str) -> io::Result<Option<T>> {
        self.get(SETTINGS, key)
    }

    pub fn set_setting<T: Serialize>(&self, key: &str, value: &T) -> io::Result<()> {
        self.put(SETTINGS, key, value)
    }

    fn get<T: DeserializeOwned>(
        &self,
        table: TableDefinition<&str, &[u8]>,
        key: &str,
    ) -> io::Result<Option<T>> {
        let txn = self.db.begin_read().map_err(io::Error::other)?;
        let table = match txn.open_table(table) {
            Ok(t) => t,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => return Err(io::Error::other(e)),
        };
        let Some(value) = table.get(key).map_err(io::Error::other)? else { return Ok(None) };
        Ok(decode(value.value()))
    }

    fn put<T: Serialize>(&self, table: TableDefinition<&str, &[u8]>, key: &str, value: &T) -> io::Result<()> {
        let bytes = encode(value)?;
        let txn = self.db.begin_write().map_err(io::Error::other)?;
        txn.open_table(table)
            .map_err(io::Error::other)?
            .insert(key, bytes.as_slice())
            .map_err(io::Error::other)?;
        txn.commit().map_err(io::Error::other)
    }

    fn delete(&self, table: TableDefinition<&str, &[u8]>, key: &str) -> io::Result<()> {
        let txn = self.db.begin_write().map_err(io::Error::other)?;
        txn.open_table(table).map_err(io::Error::other)?.remove(key).map_err(io::Error::other)?;
        txn.commit().map_err(io::Error::other)
    }
}

/// Makes a new database at `path`. Each maker has a name of its own to make it under, and
/// links it into place only if nothing is there yet: when two processes start at once (the app
/// and `haul get`), one database is kept and the other process opens it (or finds it locked).
fn make(path: &Path) -> io::Result<()> {
    static MADE: AtomicU64 = AtomicU64::new(0);
    let base = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let own = format!("{base}.{}-{}.new", std::process::id(), MADE.fetch_add(1, Ordering::Relaxed));
    let new = path.with_file_name(own);
    // Left by a run killed while making it (with this process's id, long ago).
    remove_missing(&new)?;
    drop(Database::create(&new).map_err(io::Error::other)?);
    let linked = match std::fs::hard_link(&new, path) {
        // No hard links here (some network and FAT disks): moved instead, if still not there.
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists && !path.try_exists()? => {
            std::fs::rename(&new, path)
        }
        // Linked, or another process made it first: theirs is the one.
        _ => Ok(()),
    };
    remove_missing(&new)?;
    linked?;
    sweep(path, &base);
    Ok(())
}

fn remove_missing(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Removes databases half made by runs killed while making them: old ones only, so another
/// process's in the making is left alone.
fn sweep(path: &Path, base: &str) {
    let Some(dir) = path.parent() else { return };
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let old = |entry: &std::fs::DirEntry| {
        let modified = entry.metadata().and_then(|m| m.modified());
        modified
            .is_ok_and(|m| SystemTime::now().duration_since(m).is_ok_and(|age| age > Duration::from_mins(1)))
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let half_made = name
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with('.') && rest.strip_suffix(".new").is_some());
        if half_made && old(&entry) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn encode<T: Serialize>(value: &T) -> io::Result<Vec<u8>> {
    let mut bytes = vec![FORMAT];
    serde_json::to_writer(&mut bytes, value).map_err(io::Error::other)?;
    Ok(bytes)
}

fn decode<T: DeserializeOwned>(raw: &[u8]) -> Option<T> {
    match raw.split_first() {
        Some((&FORMAT, bytes)) => serde_json::from_slice(bytes).ok(),
        _ => None,
    }
}

impl Journal for Store {
    fn load(&self, key: &str) -> io::Result<Option<Checkpoint>> {
        self.get(CHECKPOINTS, key)
    }

    fn save(&self, key: &str, checkpoint: &Checkpoint) -> io::Result<()> {
        self.put(CHECKPOINTS, key, checkpoint)
    }

    fn remove(&self, key: &str) -> io::Result<()> {
        self.delete(CHECKPOINTS, key)
    }
}

#[cfg(test)]
mod tests {
    use haul_engine::Validator;
    use haul_types::{ByteRange, RangeSet};

    use super::*;

    /// A database half made by a run that was killed is never the one opened.
    #[test]
    fn a_half_made_database_is_made_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.redb");
        let left = dir.path().join("state.redb.new");
        std::fs::write(&left, b"redb\x1a\x0a\xa9 cut short").unwrap();
        let long_ago = SystemTime::now() - Duration::from_hours(1);
        std::fs::File::options().write(true).open(&left).unwrap().set_modified(long_ago).unwrap();
        let store = Store::open(&path).unwrap();
        store.set_setting("k", &1u32).unwrap();
        drop(store);
        assert!(!left.exists());
        assert_eq!(Store::open(&path).unwrap().setting::<u32>("k").unwrap(), Some(1));
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["state.redb"]);
    }

    /// A database that's a link to a disk not there now is an error; the link stays.
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_missing_disk_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.redb");
        let target = dir.path().join("unmounted").join("state.redb");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let err = Store::open(&path).unwrap_err();
        assert!(err.to_string().contains("isn't there"), "{err}");
        assert_eq!(std::fs::read_link(&path).unwrap(), target, "still the link");
        assert!(!target.exists());
    }

    /// Two processes making the database at once (the app and `haul get` on a first run): one
    /// database is made, and whoever doesn't get it finds it locked, nothing stranger.
    #[test]
    fn makers_at_once_share_one_database() {
        for _ in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("state.redb");
            let start = std::sync::Barrier::new(4);
            let opened: Vec<io::Result<Store>> = std::thread::scope(|s| {
                let makers: Vec<_> = (0..4)
                    .map(|_| {
                        s.spawn(|| {
                            start.wait();
                            Store::open(&path)
                        })
                    })
                    .collect();
                makers.into_iter().map(|m| m.join().unwrap()).collect()
            });
            assert!(opened.iter().any(Result::is_ok));
            for err in opened.iter().filter_map(|o| o.as_ref().err()) {
                assert!(err.to_string().to_ascii_lowercase().contains("already open"), "{err}");
            }
            let first = opened.into_iter().find_map(Result::ok).unwrap();
            first.set_setting("k", &1u32).unwrap();
            drop(first);
            assert_eq!(Store::open(&path).unwrap().setting::<u32>("k").unwrap(), Some(1));
            let names: Vec<_> =
                std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(names, ["state.redb"], "nothing half made left");
        }
    }

    #[test]
    fn checkpoints_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.redb");
        let mut written = RangeSet::new();
        written.insert(ByteRange::new(0, 100).unwrap());
        let cp = Checkpoint {
            url: "https://x/y".into(),
            size: 1000,
            validator: Validator::ETag("\"e\"".into()),
            synced: written.clone(),
            written,
            boot_id: Some("boot".into()),
            file: None,
        };

        let store = Store::open(&path).unwrap();
        assert_eq!(store.load("k").unwrap(), None);
        store.save("k", &cp).unwrap();
        store.set_link_capacity("home", Rate(12_500_000)).unwrap();
        drop(store);

        let store = Store::open(&path).unwrap();
        assert_eq!(store.load("k").unwrap(), Some(cp));
        assert_eq!(store.link_capacity("home").unwrap(), Some(Rate(12_500_000)));
        store.remove("k").unwrap();
        assert_eq!(store.load("k").unwrap(), None);
    }

    #[test]
    fn settings_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.redb")).unwrap();
        assert_eq!(store.setting::<Vec<u32>>("x").unwrap(), None);
        store.set_setting("x", &vec![1_u32, 2]).unwrap();
        assert_eq!(store.setting::<Vec<u32>>("x").unwrap(), Some(vec![1, 2]));
        assert_eq!(store.setting::<String>("x").unwrap(), None, "wrong shape reads as absent");
    }
}
