use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use haul_ipc::AddRequest;

use crate::{Error, Format, Import, read_file};

/// What an import would add, for the user to pick from before anything is added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    pub format: Format,
    pub entries: Vec<Entry>,
    /// Entries without a usable URL.
    pub skipped: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub request: AddRequest,
    pub include: bool,
    /// Haul already has this URL; excluded unless the user picks it.
    pub existing: bool,
}

/// How the picked entries are added.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Apply {
    /// Start them instead of adding them paused.
    pub start: bool,
    /// For entries whose source doesn't name a folder.
    pub dir: Option<PathBuf>,
}

/// Reads `path` as [`read_file`] does, with every entry included.
pub fn preview(path: &Path) -> Result<Preview, Error> {
    read_file(path).map(Preview::from)
}

impl From<Import> for Preview {
    fn from(import: Import) -> Self {
        let entries = import
            .requests
            .into_iter()
            .map(|request| Entry { request, include: true, existing: false })
            .collect();
        Self { format: import.format, entries, skipped: import.skipped }
    }
}

impl Preview {
    /// Includes or excludes one entry; out-of-range indices are ignored.
    pub fn set_included(&mut self, index: usize, include: bool) {
        if let Some(entry) = self.entries.get_mut(index) {
            entry.include = include;
        }
    }

    pub fn set_all_included(&mut self, include: bool) {
        for entry in &mut self.entries {
            entry.include = include;
        }
    }

    /// Marks and excludes entries whose URL (or a mirror) Haul already has.
    pub fn mark_existing<'a>(&mut self, urls: impl IntoIterator<Item = &'a str>) {
        let urls: HashSet<&str> = urls.into_iter().collect();
        for entry in &mut self.entries {
            let request = &entry.request;
            if urls.contains(request.url.as_str())
                || request.mirrors.iter().any(|m| urls.contains(m.as_str()))
            {
                entry.existing = true;
                entry.include = false;
            }
        }
    }

    pub fn included(&self) -> usize {
        self.entries.iter().filter(|e| e.include).count()
    }

    /// The included entries as requests to send, in source order.
    pub fn requests(&self, apply: &Apply) -> Vec<AddRequest> {
        self.entries
            .iter()
            .filter(|e| e.include)
            .map(|e| {
                let mut request = e.request.clone();
                request.paused = !apply.start;
                if request.dir.is_none() {
                    request.dir.clone_from(&apply.dir);
                }
                request
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::parse;

    #[test]
    fn pick_then_apply() {
        let text =
            "https://a.example/1\thttps://m.example/1\n dir=/srv\nhttps://a.example/2\nhttps://a.example/3\n";
        let mut preview = Preview::from(parse(text, Some("in.session")).unwrap());
        assert_eq!((preview.entries.len(), preview.included()), (3, 3));

        preview.mark_existing(["https://m.example/1", "https://unrelated.example/"]);
        assert!(preview.entries[0].existing && !preview.entries[0].include);
        preview.set_included(2, false);
        preview.set_included(99, false);
        assert_eq!(preview.included(), 1);

        let apply = Apply { start: true, dir: Some("/home/me/In".into()) };
        let requests = preview.requests(&apply);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url, "https://a.example/2");
        assert!(!requests[0].paused);
        assert_eq!(requests[0].dir.as_deref(), Some(Path::new("/home/me/In")));

        preview.set_all_included(true);
        let requests = preview.requests(&Apply::default());
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|r| r.paused));
        assert_eq!(requests[0].dir.as_deref(), Some(Path::new("/srv")), "the source's folder wins");
    }

    #[test]
    fn preview_reads_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.reg");
        std::fs::write(&path, include_str!("../tests/fixtures/idm.reg")).unwrap();
        let preview = preview(&path).unwrap();
        assert_eq!((preview.format, preview.included(), preview.skipped), (Format::Idm, 3, 1));
    }
}
