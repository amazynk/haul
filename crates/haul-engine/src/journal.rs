use std::{
    collections::HashMap,
    ffi::OsString,
    fmt,
    fs::{self, File, Metadata},
    io,
    path::Path,
    sync::Mutex,
    time::SystemTime,
};

use haul_types::RangeSet;
use serde::{Deserialize, Serialize};

use crate::Validator;

/// Progress of one download.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub url: String,
    pub size: u64,
    pub validator: Validator,
    /// Bytes handed to the OS; they survive an app crash but not an OS crash.
    pub written: RangeSet,
    /// Bytes known to be on disk.
    pub synced: RangeSet,
    /// Boot the checkpoint was taken in.
    pub boot_id: Option<String>,
    /// Older checkpoints did not identify the local file that contains these bytes.
    #[serde(default)]
    pub file: Option<PartialFile>,
}

/// Identifies the opened partial file. Only its leaf name is needed to find it in a requested folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartialFile {
    pub(crate) name: OsString,
    device: u64,
    index: u64,
    created: Option<SystemTime>,
}

impl PartialFile {
    /// The current length if this destination's partial still refers to the file in the checkpoint.
    pub fn length_at(&self, dest: &Path) -> io::Result<Option<u64>> {
        let path = crate::part_path(dest);
        if !fs::symlink_metadata(&path)?.is_file() {
            return Ok(None);
        }
        let metadata = File::open(path)?.metadata()?;
        Ok((Self::identify(dest, &metadata).as_ref() == Some(self)).then_some(metadata.len()))
    }

    pub(crate) fn identify(dest: &Path, metadata: &Metadata) -> Option<Self> {
        #[cfg(unix)]
        let (device, index) = {
            use std::os::unix::fs::MetadataExt as _;
            (metadata.dev(), metadata.ino())
        };
        #[cfg(windows)]
        let (device, index) = {
            use std::os::windows::fs::MetadataExt as _;
            (u64::from(metadata.volume_serial_number()?), metadata.file_index()?)
        };
        let name = dest.file_name()?;
        (index != 0).then(|| Self { name: name.to_owned(), device, index, created: metadata.created().ok() })
    }
}

impl Checkpoint {
    /// Bytes that can be trusted now: everything written if the OS hasn't restarted since.
    pub fn trusted(&self, boot_id: Option<&str>) -> &RangeSet {
        let same_boot = boot_id.is_some() && self.boot_id.as_deref() == boot_id;
        if same_boot { &self.written } else { &self.synced }
    }
}

/// Reads Linux's boot ID for [`Checkpoint::trusted`]. Without it, only synced ranges are trusted.
pub fn boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok().map(|s| s.trim().to_owned())
}

pub trait Journal: Send + Sync + fmt::Debug {
    fn load(&self, key: &str) -> io::Result<Option<Checkpoint>>;
    fn save(&self, key: &str, checkpoint: &Checkpoint) -> io::Result<()>;
    fn remove(&self, key: &str) -> io::Result<()>;
}

/// In-memory journal for tests and throwaway downloads.
#[derive(Debug, Default)]
pub struct MemoryJournal(Mutex<HashMap<String, Checkpoint>>);

impl MemoryJournal {
    fn map(&self) -> io::Result<std::sync::MutexGuard<'_, HashMap<String, Checkpoint>>> {
        self.0.lock().map_err(|_| io::Error::other("journal lock poisoned"))
    }
}

impl Journal for MemoryJournal {
    fn load(&self, key: &str) -> io::Result<Option<Checkpoint>> {
        Ok(self.map()?.get(key).cloned())
    }

    fn save(&self, key: &str, checkpoint: &Checkpoint) -> io::Result<()> {
        self.map()?.insert(key.to_owned(), checkpoint.clone());
        Ok(())
    }

    fn remove(&self, key: &str) -> io::Result<()> {
        self.map()?.remove(key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use haul_types::ByteRange;

    use super::*;

    #[test]
    fn trusts_page_cache_only_within_the_same_boot() {
        let set = |end| {
            let mut s = RangeSet::new();
            s.insert(ByteRange::up_to(end));
            s
        };
        let cp = Checkpoint {
            url: String::new(),
            size: 100,
            validator: Validator::ETag("e".into()),
            written: set(80),
            synced: set(30),
            boot_id: Some("boot-a".into()),
            file: None,
        };
        assert_eq!(cp.trusted(Some("boot-a")).covered(), 80);
        assert_eq!(cp.trusted(Some("boot-b")).covered(), 30);
        assert_eq!(cp.trusted(None).covered(), 30);
    }
}
