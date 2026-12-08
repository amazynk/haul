//! Messages between the engine host and its clients (UI, CLI, browser host).
//!
//! Clients send [`Command`]s and watch a [`Snapshot`] of every task. In the app process the
//! transport is [`channel`]; other processes reach it through [`serve`] with a
//! [`RemoteClient`] over a per-user local socket (a named pipe on Windows).

#![forbid(unsafe_code)]

mod browser;
mod endpoint;
mod failure;
mod frame;
mod insight;
mod lan;
mod launch;
mod media;
mod model;
pub mod msg;
mod policy;
mod remote;
mod serve;
mod sys;
mod transport;
mod unpack;
mod wire;

pub use browser::stale_browser_task;
pub use endpoint::Endpoint;
pub use failure::{Failure, NO_TORRENTS, describe};
pub use haul_rules::{Actions, Hook, HookEvent, Match, Priority, Rule, ZynkAction};
pub use haul_types::{Checksum, Credentials, HashAlgo, MediaSpec, StreamFormat};
pub use insight::{
    Bottleneck, Diagnosis, Duplicate, DuplicateReason, HookOutcome, HookRun, PoliteState, SafetyReport,
    ScanResult, ZynkRun, ZynkState,
};
pub use lan::{LanFound, LanPeer, LanView};
pub use launch::{connect_or_start, start};
pub use media::{
    BulkPolicy, NO_YTDLP, PageFormat, PageInfo, PageMedia, PlaylistAdd, PlaylistEntry, PlaylistInfo,
    WATCH_DAILY, Watch, WatchedPlaylist, YtdlpCopy, YtdlpJob, YtdlpSource, YtdlpStatus,
};
pub use model::{
    AUTO_CONNECTIONS, AddRequest, Added, CHECKSUM_MISMATCH, Command, Cull, DUPLICATE, HostProxy,
    HostSettings, INFECTED, KEY_PASSPHRASE_NEEDED, Kind, LOGIN_FAILED, LOGIN_NEEDED, Lane, LiveRecording,
    Origin, Proxy, QueueChange, Retry, Snapshot, State, TailRace, TaskGroup, TaskView, TorrentFile,
    TorrentStats, Totals, Until, Via,
};
pub use msg::Msg;
pub use policy::{
    DuplicateAction, HostInfo, HostProfile, Polite, Position, PriorityMode, QueueConfig, RpcSettings, Safety,
    Scanner, ScheduledStart,
};
pub use remote::{ConnectError, RemoteClient, RequestError};
pub use serve::{BindError, Listener, serve};
pub use transport::{Answer, Client, Closed, MAX_REVIEW_LINKS, ReviewLink, Server, channel};
pub use unpack::{BALER_HOMEPAGE, BalerStatus, UnpackMode, UnpackSettings, UnpackState, UnpackView};
pub use wire::Hello;
