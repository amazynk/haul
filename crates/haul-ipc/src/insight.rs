//! What the host finds out about a task beyond its progress.

use haul_types::{Rate, TaskId};
use serde::{Deserialize, Serialize};

/// What limits a download's speed right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Bottleneck {
    /// The server caps each connection; more connections help (Haul adds them).
    ServerPerConnection,
    /// The server refuses connections beyond a number.
    ServerConnections,
    /// The server sends no faster in total, however many connections.
    ServerTotal,
    /// The server asked us to slow down (429/503).
    Throttled,
    /// A speed limit set in Haul (global, queue, host, rule or "finish by").
    OurLimit,
    /// The connection is full: this is as fast as the link goes.
    Link,
    /// Writing to disk is slower than the network.
    Disk,
    /// Far away: each request takes a long round trip.
    Latency,
    /// Connections keep stalling or dropping.
    Loss,
    /// Tasks above it in the queue take the bandwidth.
    Queue,
    /// Backing off because other traffic needs the connection.
    Polite,
}

/// The verdict on why a task is slow, refreshed while it runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnosis {
    pub bottleneck: Bottleneck,
    /// One plain sentence for the row.
    pub summary: String,
    /// The numbers behind it, for a "details" expander.
    pub details: String,
}

/// Why a task looks like another download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DuplicateReason {
    SameLink,
    /// It saves to a file that already exists.
    SameFile,
    /// Same expected checksum as a finished download.
    SameChecksum,
    /// Same name and size as a finished download.
    SameNameAndSize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Duplicate {
    pub reason: DuplicateReason,
    /// The task it duplicates, if still in the list.
    pub of: Option<TaskId>,
}

/// A virus scanner's verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScanResult {
    Running,
    Clean,
    /// What the scanner reported.
    Infected(String),
    /// The scanner couldn't run or gave an unknown answer.
    Failed(String),
}

/// What the host checked on a finished file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SafetyReport {
    /// The file runs code when opened (a program, installer or script).
    pub executable: bool,
    /// Marked as from the internet (Mark of the Web, quarantine or origin xattr).
    pub marked: bool,
    pub scan: Option<ScanResult>,
}

/// A post-download command and how it went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookRun {
    pub program: String,
    pub outcome: HookOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HookOutcome {
    Running,
    /// Exit code (`None` if killed by a signal).
    Exited(Option<i32>),
    TimedOut,
    Failed(String),
}

/// Outcome of an automatic post-download Zynk action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ZynkState {
    Running,
    /// Completed; carries the created web-share link when one was produced.
    Done(Option<String>),
    Failed(String),
}

/// An automatic post-download Zynk action and its status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZynkRun {
    pub action: haul_rules::ZynkAction,
    pub state: ZynkState,
}

/// Polite mode's current state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoliteState {
    /// What Haul allows itself while backing off; `None` when not backing off.
    pub cap: Option<Rate>,
    /// Latency without load, and now, in milliseconds.
    pub baseline_ms: Option<u32>,
    pub latest_ms: Option<u32>,
    /// Whether the user is at the computer, when polite mode watches for that and the desktop
    /// reports it.
    #[serde(default)]
    pub user_active: Option<bool>,
}
