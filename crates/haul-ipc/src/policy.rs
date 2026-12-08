//! Settings for queues, hosts, rules and what happens around a download.

use haul_types::{Rate, TaskId};
use serde::{Deserialize, Serialize};

/// How the queue order shares connections and bandwidth.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PriorityMode {
    /// The top tasks run, up to each queue's `max_active`.
    #[default]
    Strict,
    /// Running tasks share bandwidth by position: about 50%, 25%, 12%...
    Weighted,
}

/// Where [`crate::Command::Reorder`] puts tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Position {
    Top,
    Bottom,
    Before(TaskId),
    After(TaskId),
}

/// A named queue with its own concurrency, e.g. "Overnight". Tasks with no queue are in the
/// main queue, which uses [`crate::HostSettings::max_active`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QueueConfig {
    pub name: String,
    pub max_active: u32,
    /// Shared by the queue's downloads, under the global limit.
    pub limit: Option<Rate>,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self { name: String::new(), max_active: 1, limit: None }
    }
}

/// The user's choices for one host (and its subdomains). Unset fields use what Haul learned.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostProfile {
    pub host: String,
    pub max_connections: Option<u32>,
    /// Shared by every download from the host.
    pub speed_limit: Option<Rate>,
    /// Sent with every request to the host.
    pub headers: Vec<(String, String)>,
    pub proxy: Option<crate::Proxy>,
}

/// What Haul knows about a host, for display.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostInfo {
    pub host: String,
    /// Connection count that worked best last time; new downloads start from it.
    pub best_connections: Option<u32>,
    /// Most connections the server accepted before refusing more.
    pub server_cap: Option<u32>,
    /// Fastest whole-download rate seen.
    pub best_rate: Option<Rate>,
    /// Downloads finished from it.
    pub downloads: u32,
    /// The user's profile, if any.
    pub profile: Option<HostProfile>,
}

/// What to do when a new download looks like one already in the list or on disk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DuplicateAction {
    /// Add it anyway and flag it.
    Warn,
    /// Don't add the same link twice; stop one that turns out to be a file already downloaded.
    #[default]
    Skip,
    /// Add it and save under a new name.
    Rename,
}

/// Backs off when other traffic needs the connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Polite {
    pub enabled: bool,
    /// Latency rise over the quiet baseline that means someone else needs the link.
    pub rise_ms: u32,
    /// Connections to any one host, across all downloads.
    pub max_per_host: Option<u32>,
    /// Also back off while the user is at the computer (keyboard or mouse used within
    /// `idle_after_s`). Where the desktop doesn't report input, only latency counts.
    pub when_active: bool,
    /// Seconds without input after which the user counts as away.
    pub idle_after_s: u32,
}

impl Default for Polite {
    fn default() -> Self {
        Self { enabled: false, rise_ms: 40, max_per_host: None, when_active: true, idle_after_s: 120 }
    }
}

/// The aria2-compatible JSON-RPC endpoint (for `AriaNg` and scripts), on localhost only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RpcSettings {
    pub enabled: bool,
    pub port: u16,
    /// aria2's `--rpc-secret`; required from web pages.
    pub secret: String,
}

impl Default for RpcSettings {
    fn default() -> Self {
        Self { enabled: false, port: 6800, secret: String::new() }
    }
}

/// Virus scanner run on finished files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scanner {
    #[default]
    None,
    /// Microsoft Defender on Windows, `clamdscan`/`clamscan` elsewhere, if installed.
    Auto,
    /// A program and arguments; `{path}` is the file. Exit code 0 means clean.
    Command(Vec<String>),
}

/// Post-download safety.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Safety {
    /// Mark files as downloaded from the internet (Mark of the Web, quarantine, origin xattr).
    pub mark_origin: bool,
    pub scanner: Scanner,
    /// Flag programs and scripts.
    pub warn_executables: bool,
}

impl Default for Safety {
    fn default() -> Self {
        Self { mark_origin: true, scanner: Scanner::None, warn_executables: true }
    }
}

/// Starts downloads at a time, waking the computer for it if asked.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScheduledStart {
    /// Unix seconds of the first start.
    pub at: u64,
    pub daily: bool,
    /// Only this queue's tasks; every paused task when `None`.
    pub queue: Option<String>,
    /// Wake the computer from sleep for it.
    pub wake: bool,
}
