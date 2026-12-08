use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

/// What we know about each link across restarts. librqbit's own session keeps the pieces;
/// this maps our links to its torrents and keeps their metadata, so a link that never got
/// as far as the session (queued, or still resolving at quit) needs no second lookup.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Index {
    #[serde(default)]
    links: HashMap<String, Entry>,
    #[serde(skip)]
    path: PathBuf,
    /// The saved index couldn't be read: what's here isn't everything that was known.
    #[serde(skip)]
    damaged: bool,
    /// Nor may it be written over (it couldn't be set aside).
    #[serde(skip)]
    keep: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Entry {
    /// Info hash, hex.
    pub(crate) hash: String,
    /// Where its files go.
    pub(crate) folder: PathBuf,
    /// Its files were created by us, so reopening them is safe.
    #[serde(default)]
    pub(crate) created: bool,
}

impl Index {
    /// None saved yet is an empty index. One that can't be read or makes no sense is set aside
    /// as `<name>.bad` (when it can be) and the index starts empty but [`Self::damaged`].
    pub(crate) fn load(path: PathBuf) -> Self {
        let mut index = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                let aside = path.with_extension("json.bad");
                let kept = fs::copy(&path, &aside);
                tracing::warn!(error = %e, file = %path.display(), aside = %aside.display(),
                    "unreadable torrent index; starting afresh, a copy kept aside");
                Self { damaged: true, keep: kept.is_err(), ..Self::default() }
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                tracing::warn!(error = %e, file = %path.display(), "can't read the torrent index; left as it is");
                Self { damaged: true, keep: true, ..Self::default() }
            }
        };
        index.path = path;
        index
    }

    /// The saved index couldn't be read this run: a torrent missing from it may still be
    /// known, so nothing is to be concluded from its absence.
    pub(crate) fn damaged(&self) -> bool {
        self.damaged
    }

    pub(crate) fn get(&self, link: &str) -> Option<&Entry> {
        self.links.get(link)
    }

    pub(crate) fn insert(&mut self, link: &str, entry: Entry) {
        if self.links.get(link) != Some(&entry) {
            self.links.insert(link.to_owned(), entry);
            self.save();
        }
    }

    pub(crate) fn remove(&mut self, link: &str) -> Option<Entry> {
        let entry = self.links.remove(link);
        if entry.is_some() {
            self.save();
        }
        entry
    }

    /// Another link still uses `hash`.
    pub(crate) fn shares(&self, hash: &str) -> bool {
        self.links.values().any(|e| e.hash == hash)
    }

    fn save(&self) {
        if self.keep {
            return;
        }
        if let Err(e) = write_atomic(&self.path, self) {
            tracing::warn!(error = %e, file = %self.path.display(), "could not save torrent index");
        }
    }
}

fn write_atomic(path: &Path, index: &Index) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(index).map_err(io::Error::other)?;
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survives_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let entry = Entry { hash: "ab".into(), folder: "/x".into(), created: true };
        let mut index = Index::load(path.clone());
        assert!(index.get("magnet:a").is_none());
        index.insert("magnet:a", entry.clone());
        assert!(index.shares("ab"));

        let mut index = Index::load(path.clone());
        assert_eq!(index.get("magnet:a"), Some(&entry));
        assert_eq!(index.remove("magnet:a"), Some(entry));
        assert!(Index::load(path.clone()).get("magnet:a").is_none());
        assert!(!Index::load(path).damaged());
    }

    #[test]
    fn none_saved_is_empty_and_whole() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::load(dir.path().join("index.json"));
        assert!(index.get("magnet:a").is_none());
        assert!(!index.damaged());
    }

    /// A broken index is kept aside and said to be broken, not taken for "nothing known".
    #[test]
    fn a_broken_index_is_kept_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        fs::write(&path, b"{\"links\": {\"magnet:a\": {\"hash\": ").unwrap();
        let mut index = Index::load(path.clone());
        assert!(index.damaged());
        assert_eq!(
            fs::read(dir.path().join("index.json.bad")).unwrap(),
            b"{\"links\": {\"magnet:a\": {\"hash\": "
        );
        index.insert("magnet:b", Entry { hash: "cd".into(), folder: "/y".into(), created: false });
        assert!(Index::load(path).get("magnet:b").is_some(), "the copy is aside: saving carries on");
    }

    /// One that can't be read at all is left as it is.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_index_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        // A folder where the file should be: reading it fails, and not as "not there".
        fs::create_dir(&path).unwrap();
        let mut index = Index::load(path.clone());
        assert!(index.damaged());
        index.insert("magnet:b", Entry { hash: "cd".into(), folder: "/y".into(), created: false });
        assert!(path.is_dir(), "not written over");
    }
}
