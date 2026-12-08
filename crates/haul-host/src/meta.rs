//! What the host keeps about a task beyond its store record: queue, priority, limits, rules,
//! duplicate and safety findings, post-download commands.

use std::{collections::HashMap, path::PathBuf};

use haul_ipc::{Duplicate, Hook, HookRun, Priority, SafetyReport, ZynkAction, ZynkRun};
use haul_store::Store;
use haul_types::{Rate, TaskId};
use serde::{Deserialize, Serialize};

const KEY: &str = "task_meta";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct TaskMeta {
    pub(crate) queue: Option<String>,
    pub(crate) priority: Option<Priority>,
    pub(crate) speed_limit: Option<Rate>,
    /// Most connections, from a rule.
    pub(crate) connections: Option<u32>,
    pub(crate) hooks: Vec<Hook>,
    pub(crate) rules: Vec<String>,
    /// Set by the user or the add request: rules don't pick a folder.
    pub(crate) chosen_dir: bool,
    /// Keep this batch in the folder the user picked, including after completion.
    #[serde(default)]
    pub(crate) keep_batch_folder: bool,
    /// Completion crossed a removal while the worker was stopping. Run its actions on Undo.
    pub(crate) deferred: Option<Deferred>,
    /// A folder rules chose once the name and size were known; the file moves there when done.
    pub(crate) move_to: Option<PathBuf>,
    /// The page the link was found on.
    pub(crate) referrer: Option<String>,
    /// Who sent it; Haul's own window when `None`.
    pub(crate) via: Option<haul_ipc::Via>,
    /// The extractor that fetched it and its version, once finished.
    pub(crate) tool: Option<String>,
    /// SHA-256 of the finished file, lower-case hex.
    pub(crate) sha256: Option<String>,
    pub(crate) duplicate: Option<Duplicate>,
    /// The user asked to download it even though it's a duplicate.
    pub(crate) allow_duplicate: bool,
    pub(crate) safety: Option<SafetyReport>,
    pub(crate) hook_runs: Vec<HookRun>,
    /// The file's validator, kept past the download so LAN peers can match it.
    pub(crate) validator: Option<haul_engine::Validator>,
    /// A rule said to unpack it (`true`) or not on its own (`false`).
    pub(crate) unpack_rule: Option<bool>,
    /// Unpacking it with baler, once it's a finished archive.
    pub(crate) unpack: Option<haul_ipc::UnpackView>,
    /// A seeding torrent's unpacked archives (each set's volumes), for the Trash once it stops.
    pub(crate) trash_later: Vec<Vec<crate::host::Kept>>,
    /// The playlist it was added from.
    pub(crate) group: Option<haul_ipc::TaskGroup>,
    /// Its line in the playlist download archive, written once it's downloaded.
    pub(crate) archive_line: Option<String>,
    /// Post-download Zynk send/share action from a rule or request.
    pub(crate) zynk: Option<ZynkAction>,
    /// Status of the post-download Zynk action once started.
    pub(crate) zynk_run: Option<ZynkRun>,
}

/// Work that completed after a user removed an entry. Deliver its consequences on restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Deferred {
    Finish,
    Checked { infected: bool },
    Failed,
}

pub(crate) fn load(store: &Store) -> HashMap<TaskId, TaskMeta> {
    let saved: Vec<(TaskId, TaskMeta)> = store.setting(KEY).ok().flatten().unwrap_or_default();
    saved.into_iter().collect()
}

pub(crate) fn save<'a>(store: &Store, metas: impl Iterator<Item = (TaskId, &'a TaskMeta)>) {
    let default = TaskMeta::default();
    let saved: Vec<_> = metas.filter(|(_, m)| **m != default).collect();
    if let Err(e) = store.set_setting(KEY, &saved) {
        tracing::warn!(error = %e, "could not save task details");
    }
}
