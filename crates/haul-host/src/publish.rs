use std::time::{Duration, Instant};

use haul_ipc::{Server, Snapshot};

/// Progress is coalesced to this rate; state changes go out at once.
const INTERVAL: Duration = Duration::from_millis(100);

/// Sends snapshots only when they differ, so an idle host sends nothing.
#[derive(Debug)]
pub(crate) struct Publisher {
    /// `None` until the first, which always goes out: clients wait for it.
    last: Option<Snapshot>,
    at: Instant,
    /// Progress arrived since the last snapshot.
    pub(crate) dirty: bool,
}

impl Default for Publisher {
    fn default() -> Self {
        Self { last: None, at: Instant::now(), dirty: false }
    }
}

impl Publisher {
    pub(crate) fn now(&mut self, server: &Server, snapshot: Snapshot) {
        self.at = Instant::now();
        self.dirty = false;
        if self.last.as_ref() != Some(&snapshot) {
            self.last = Some(snapshot.clone());
            server.publish(snapshot);
        }
    }

    pub(crate) fn due(&self) -> Instant {
        self.at + INTERVAL
    }
}
