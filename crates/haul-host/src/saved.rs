use haul_ipc::{HostSettings, Until};
use haul_store::Store;
use haul_types::{Rate, TaskId};
use serde::{Deserialize, Serialize};

const SETTINGS: &str = "host_settings";
const STATE: &str = "host_state";

/// Host-wide choices that survive a restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Saved {
    pub(crate) limit: Option<Rate>,
    pub(crate) paused_until: Option<Until>,
    /// Tasks "pause until" paused, to resume when it ends.
    pub(crate) held: Vec<TaskId>,
    pub(crate) finish_by: Option<u64>,
    /// Unix seconds up to which scheduled starts have fired.
    pub(crate) schedule_checked: u64,
    /// The wake-up set with the OS, to cancel it when the schedule changes.
    pub(crate) armed_wake: Option<u64>,
}

pub(crate) fn load_settings(store: &Store) -> Option<HostSettings> {
    store.setting(SETTINGS).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "could not load settings");
        None
    })
}

pub(crate) fn save_settings(store: &Store, settings: &HostSettings) {
    if let Err(e) = store.set_setting(SETTINGS, settings) {
        tracing::warn!(error = %e, "could not save settings");
    }
}

pub(crate) fn load(store: &Store) -> Saved {
    store.setting(STATE).ok().flatten().unwrap_or_default()
}

pub(crate) fn save(store: &Store, saved: &Saved) {
    if let Err(e) = store.set_setting(STATE, saved) {
        tracing::warn!(error = %e, "could not save host state");
    }
}
