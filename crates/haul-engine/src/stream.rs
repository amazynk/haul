//! Streaming a file while it downloads: which bytes are on disk, and where the reader is.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use haul_types::{ByteRange, RangeSet};
use tokio::sync::watch;

const NOWHERE: u64 = u64::MAX;

/// What a reader may read so far.
#[derive(Debug, Clone, Default)]
pub struct Available {
    pub size: Option<u64>,
    /// Bytes handed to the OS, readable from `file`.
    pub written: RangeSet,
    /// The part file being written; it keeps its contents when renamed at the end.
    pub file: Option<PathBuf>,
    /// The download ended (finished, stopped or failed): nothing more is coming this run.
    pub ended: bool,
}

/// Shared by a download and its readers. The reader's position pulls the scheduler there.
#[derive(Debug, Clone)]
pub struct Playhead {
    position: Arc<AtomicU64>,
    available: watch::Sender<Available>,
}

impl Default for Playhead {
    fn default() -> Self {
        Self {
            position: Arc::new(AtomicU64::new(NOWHERE)),
            available: watch::Sender::new(Available::default()),
        }
    }
}

impl Playhead {
    pub fn new() -> Self {
        Self::default()
    }

    /// A reader wants bytes from `offset` next.
    pub fn seek(&self, offset: u64) {
        self.position.store(offset, Ordering::Relaxed);
    }

    /// No reader any more: the download goes back to its usual order.
    pub fn release(&self) {
        self.position.store(NOWHERE, Ordering::Relaxed);
    }

    pub fn position(&self) -> Option<u64> {
        Some(self.position.load(Ordering::Relaxed)).filter(|&p| p != NOWHERE)
    }

    pub fn subscribe(&self) -> watch::Receiver<Available> {
        self.available.subscribe()
    }

    pub fn available(&self) -> Available {
        self.available.borrow().clone()
    }

    pub(crate) fn begin(&self, file: Option<PathBuf>, size: Option<u64>, written: RangeSet) {
        self.available.send_replace(Available { size, written, file, ended: false });
    }

    pub(crate) fn wrote(&self, range: ByteRange) {
        self.available.send_modify(|a| a.written.insert(range));
    }

    /// `finished` is the completed file, which the part file was renamed to.
    pub(crate) fn end(&self, finished: Option<PathBuf>) {
        self.available.send_modify(|a| {
            a.ended = true;
            if finished.is_some() {
                a.file = finished;
            }
        });
    }

    /// Someone is reading.
    pub(crate) fn active(&self) -> bool {
        self.position().is_some()
    }
}
