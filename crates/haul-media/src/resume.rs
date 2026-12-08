//! Segment progress kept beside an unfinished stream download (`<file>.haulmedia`), so the next
//! run carries on instead of starting over. Data is synced before each save, so what the file
//! says was written is on disk.

use std::{
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

const SAVE_EVERY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Saved {
    pub(crate) url: String,
    pub(crate) tracks: Vec<TrackState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TrackState {
    /// The finished track's name; it downloads into its part file.
    pub(crate) path: PathBuf,
    /// Segments complete, counting from the playlist's first.
    pub(crate) segments: u32,
    /// Bytes of the part file they fill.
    pub(crate) bytes: u64,
    /// Bytes of its initialisation section, at the start.
    #[serde(default)]
    pub(crate) init: u64,
    /// Milliseconds of media in the complete segments; 0 when an older run didn't say.
    #[serde(default)]
    pub(crate) millis: u64,
}

pub(crate) fn sidecar(out: &Path) -> PathBuf {
    let mut name = out.as_os_str().to_owned();
    name.push(".haulmedia");
    PathBuf::from(name)
}

pub(crate) fn load(out: &Path) -> Option<Saved> {
    serde_json::from_slice(&std::fs::read(sidecar(out)).ok()?).ok()
}

/// Deletes an unfinished download's progress and the part files it names.
pub fn remove(out: &Path) {
    if let Some(saved) = load(out) {
        for t in saved.tracks {
            let _ = std::fs::remove_file(crate::part(&t.path));
        }
    }
    let _ = std::fs::remove_file(sidecar(out));
}

/// Writes the progress file at most once a second, unless forced.
#[derive(Debug)]
pub(crate) struct Saver {
    path: PathBuf,
    saved: Saved,
    last: Option<Instant>,
}

impl Saver {
    pub(crate) fn new(out: &Path, saved: Saved) -> Self {
        Self { path: sidecar(out), saved, last: None }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn track(&self, i: usize) -> Option<&TrackState> {
        self.saved.tracks.get(i)
    }

    pub(crate) fn due(&self) -> bool {
        self.last.is_none_or(|t| t.elapsed() >= SAVE_EVERY)
    }

    pub(crate) fn init(&mut self, i: usize, len: u64) {
        if let Some(t) = self.saved.tracks.get_mut(i) {
            t.init = len;
        }
    }

    /// Call only once the bytes are synced.
    pub(crate) fn record(&mut self, i: usize, segments: u32, bytes: u64, millis: u64) -> io::Result<()> {
        if let Some(t) = self.saved.tracks.get_mut(i) {
            (t.segments, t.bytes, t.millis) = (segments, bytes, millis);
        }
        self.save()
    }

    pub(crate) fn save(&mut self) -> io::Result<()> {
        self.last = Some(Instant::now());
        let tmp = self.path.with_extension("haulmedia.tmp");
        std::fs::write(&tmp, serde_json::to_vec(&self.saved).map_err(io::Error::other)?)?;
        std::fs::rename(tmp, &self.path)
    }
}
