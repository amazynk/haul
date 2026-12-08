use std::path::PathBuf;

use haul_rules::{Hook, Priority, Rule, ZynkAction};
use haul_types::{Checksum, Credentials, MediaSpec, Rate, TaskId};
use serde::{Deserialize, Serialize};

use crate::{
    insight::{Diagnosis, Duplicate, HookRun, PoliteState, SafetyReport, ZynkRun},
    lan::LanView,
    policy::{
        DuplicateAction, HostInfo, HostProfile, Polite, Position, PriorityMode, QueueConfig, RpcSettings,
        Safety, ScheduledStart,
    },
};

/// The specific change an Undo button belongs to. A later edit can concern the same IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueueChange {
    Added(Vec<TaskId>),
    Removed(Vec<TaskId>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    Add(AddRequest),
    Pause(TaskId),
    Resume(TaskId),
    /// Forgets the task; `delete_file` also removes what was downloaded.
    Remove {
        id: TaskId,
        delete_file: bool,
    },
    /// Removes a desktop selection as one reversible edit, keeping files and checkpoints.
    Archive(Vec<TaskId>),
    /// With IDs, only undoes the matching add or removal (for a toast).
    UndoQueue {
        expected: Option<QueueChange>,
    },
    RedoQueue,
    PauseAll,
    ResumeAll,
    /// Global download limit; `None` is unlimited.
    SetLimit(Option<Rate>),
    /// Moves a task to `index` in the queue; earlier tasks start first.
    Move {
        id: TaskId,
        index: usize,
    },
    /// Pauses everything until the condition holds, then resumes.
    PauseUntil(Until),
    /// Paces downloads to finish just in time (Unix seconds), leaving bandwidth to others; `None` clears it.
    FinishBy(Option<u64>),
    /// Puts the computer to sleep once the queue is empty.
    SleepWhenDone(bool),
    Configure(HostSettings),
    /// Points a task at a fresh link (an expired signed URL, say). Progress is kept when the
    /// file's size and validator still match; otherwise it starts over.
    RefreshLink {
        id: TaskId,
        url: String,
        headers: Vec<(String, String)>,
    },
    /// Gives a task (typically one that failed with [`LOGIN_NEEDED`]) a login and resumes it;
    /// `remember` also saves it for the task's host.
    Login {
        id: TaskId,
        credentials: Credentials,
        remember: bool,
    },
    /// Forgets the saved login for a host.
    ForgetLogin(String),
    /// Gives a task that failed with [`KEY_PASSPHRASE_NEEDED`] the passphrase of its SSH key and
    /// resumes it; `remember` keeps it in the vault for later SFTP downloads too.
    Passphrase {
        id: TaskId,
        passphrase: String,
        remember: bool,
    },
    /// Moves tasks, keeping their order, to the top, the bottom or next to another task.
    Reorder {
        ids: Vec<TaskId>,
        to: Position,
    },
    SetPriority {
        ids: Vec<TaskId>,
        priority: Priority,
    },
    /// Moves tasks to a named queue from [`HostSettings::queues`]; `None` is the main queue.
    SetQueue {
        ids: Vec<TaskId>,
        queue: Option<String>,
    },
    /// A task's own speed limit; `None` lifts it.
    SetTaskLimit {
        id: TaskId,
        limit: Option<Rate>,
    },
    /// Adds every link a batch pattern expands to (`file[001-120].jpg`, `{a,b}`), each like
    /// `request`.
    AddPattern {
        pattern: String,
        request: AddRequest,
    },
    /// Adds every link in a text list (one or more per line, `#` comments), each like `request`.
    AddList {
        text: String,
        request: AddRequest,
    },
    /// Downloads a task stopped as a duplicate anyway.
    AllowDuplicate(TaskId),
    /// Serves the task's file on a local URL ([`TaskView::stream_url`]) that players can open
    /// while it's still downloading; reads pull the download there first.
    Stream(TaskId),
    /// [`Command::Stream`], then opens the URL in `player`, or else a video player found on
    /// the system.
    Play {
        id: TaskId,
        player: Option<PathBuf>,
    },
    /// Stops serving the task's stream URL.
    StopStream(TaskId),
    /// Asks yt-dlp what a video page offers; the answer appears in [`Totals::pages`]. Add the
    /// page with [`MediaSpec`] format `Page` and a chosen `format_id` to download it.
    ResolveMedia {
        url: String,
        headers: Vec<(String, String)>,
    },
    /// Opens pairing for two minutes; the code appears in [`LanView::pairing_code`].
    LanStartPairing,
    LanStopPairing,
    /// Pairs with the instance at `addr` (`ip:port`) showing `code`.
    LanPair {
        addr: String,
        code: String,
    },
    /// Forgets a paired instance by its full fingerprint.
    LanUnpair(String),
    /// Downloads Haul's own copy of yt-dlp (the official standalone build, checked against the
    /// release's checksums) into its data folder, or updates it if it's installed. Progress
    /// and failures show in [`Totals::ytdlp`].
    InstallYtdlp,
    /// Deletes Haul's own copy of yt-dlp.
    RemoveYtdlp,
    /// Unpacks a finished archive (or the split set it belongs to) with baler, next to it;
    /// `password` for an encrypted one, `remember` keeps it in the vault for the site the
    /// archive came from.
    Unpack {
        id: TaskId,
        password: Option<String>,
        remember: bool,
    },
    /// Opens a finished archive in baler's window.
    OpenInBaler(TaskId),
    /// Opens the local installer for Baler. [`Totals::baler`] reports progress and errors.
    GetBaler,
    /// Adds the chosen videos of a playlist [`Command::ResolveMedia`] listed, each as a single
    /// video in `format` (a yt-dlp format selector), grouped under the playlist. Refused unless
    /// the site's [`crate::BulkPolicy`] allows it.
    AddPlaylist(Box<crate::PlaylistAdd>),
    /// A playlist link from the browser: looked at like [`Command::ResolveMedia`], and shown to
    /// the user to pick from (it appears in [`Totals::pages`] with `pick` set).
    PickPlaylist {
        url: String,
        headers: Vec<(String, String)>,
    },
    /// Starts, changes or (`None`) stops checking a playlist that videos were added from (by
    /// its [`TaskGroup::id`]) for new videos. New ones are added like the first ones, at most
    /// [`crate::Watch::max`] per check (the rest wait for the next checks); refused unless the
    /// site's policy allows it at the time.
    WatchPlaylist {
        group: u64,
        watch: Option<crate::Watch>,
    },
    /// Checks a watched playlist now rather than when it's due.
    CheckPlaylist(u64),
    /// Checks a watched playlist now and adds every new video it finds, including those
    /// waiting from earlier checks, ignoring [`crate::Watch::max`] this once.
    CatchUpPlaylist(u64),
    /// The browser reached the native host and this running instance.
    BrowserContact,
    /// Queues the files the user confirmed together in the desktop link review.
    AddReviewed(Vec<AddRequest>),
}

/// `State::Failed` id when the file was already downloaded (see [`TaskView::duplicate`]).
pub const DUPLICATE: &str = "download-duplicate";
/// `State::Failed` id when the virus scanner flagged the file.
pub const INFECTED: &str = "download-infected";

/// `State::Failed` id when a site wants a login and none was given.
pub const LOGIN_NEEDED: &str = "download-login-needed";
/// `State::Failed` id when the site refused the login given.
pub const LOGIN_FAILED: &str = "download-login-refused";
/// `State::Failed` id when an SFTP server wants a key that is encrypted and no (working)
/// passphrase was given; clients can ask for one and send [`Command::Passphrase`].
pub const KEY_PASSPHRASE_NEEDED: &str = "download-passphrase-needed";
/// `State::Failed` id when the file doesn't match its expected checksum.
pub const CHECKSUM_MISMATCH: &str = "download-checksum";

/// When a "pause until" ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Until {
    /// Unix seconds.
    Time(u64),
    /// Running on mains power.
    AcPower,
    /// On a network that isn't metered.
    Unmetered,
    /// The next time the app starts.
    Restart,
}

/// The most connections one file may use with [`HostSettings::auto_connections`]; the
/// controller stops well below it unless every extra connection still adds speed.
pub const AUTO_CONNECTIONS: u32 = 32;

/// Host behaviour the user can change in Settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[expect(clippy::struct_excessive_bools, reason = "independent switches in Settings")]
pub struct HostSettings {
    /// Where new downloads go. The host always reports the folder in use; an empty one sent to
    /// it (or saved) means the default.
    pub download_dir: PathBuf,
    /// Downloads the main queue runs at once when `auto_active` is off.
    pub max_active: u32,
    /// Measure how many downloads at once give the most throughput, and keep adjusting as
    /// sources and the network change, instead of using `max_active`.
    pub auto_active: bool,
    /// Upper bound for the adaptive connection count per file when `auto_connections` is off.
    pub max_connections: u32,
    /// Each file uses as many connections as raise its speed, up to [`AUTO_CONNECTIONS`],
    /// instead of at most `max_connections`.
    pub auto_connections: bool,
    /// Sort finished files into per-category subfolders.
    pub categorise: bool,
    /// Keep the computer awake while something is downloading.
    pub keep_awake: bool,
    /// Finished torrents upload until they've sent this many times their size, or until
    /// paused; `None` seeds until paused, `Some(0.0)` not at all.
    pub seed_ratio: Option<f32>,
    /// How HTTP(S), FTP and SFTP connections reach the network (FTP and SFTP tunnel through an
    /// HTTP proxy's `CONNECT` or SOCKS5). HTTP/3 is off through a proxy.
    pub proxy: Proxy,
    /// A proxy auto-config (PAC) script, an `http(s)://` or `file://` URL or a path; when set it
    /// chooses the proxy for each link instead of `proxy`.
    pub pac: Option<String>,
    /// Hosts (and their subdomains) that use another proxy, or none.
    pub host_proxies: Vec<HostProxy>,
    pub priority_mode: PriorityMode,
    /// Named queues besides the main one.
    pub queues: Vec<QueueConfig>,
    /// Per-host overrides.
    pub host_profiles: Vec<HostProfile>,
    /// Checked in order when a task is added and again once its name and size are known.
    pub rules: Vec<Rule>,
    pub duplicates: DuplicateAction,
    pub polite: Polite,
    pub rpc: RpcSettings,
    pub safety: Safety,
    /// Commands run after every download.
    pub hooks: Vec<Hook>,
    pub schedule: Vec<ScheduledStart>,
    /// Unpacking finished archives with baler.
    pub unpack: crate::UnpackSettings,
    /// Share downloads with paired Haul instances on the local network.
    pub lan_sharing: bool,
    /// Shown to other instances; the computer's name when empty.
    pub lan_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Proxy {
    /// Direct connections.
    None,
    /// `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and `NO_PROXY`, then the OS settings: Windows,
    /// macOS, and GNOME or KDE on Linux (their PAC scripts included).
    #[default]
    System,
    /// `http://`, `https://`, `socks5://` (local DNS) or `socks5h://` (proxy resolves names), with
    /// optional `user:password@`.
    Url(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostProxy {
    /// e.g. `example.com`, which also covers `files.example.com`.
    pub host: String,
    pub proxy: Proxy,
}

// The host never stores a NaN ratio, so equality is reflexive.
impl Eq for HostSettings {}

impl Default for HostSettings {
    fn default() -> Self {
        Self {
            download_dir: PathBuf::new(),
            max_active: 3,
            auto_active: true,
            max_connections: 16,
            auto_connections: true,
            categorise: false,
            keep_awake: true,
            seed_ratio: Some(1.0),
            proxy: Proxy::default(),
            host_proxies: Vec::new(),
            pac: None,
            priority_mode: PriorityMode::default(),
            queues: Vec::new(),
            host_profiles: Vec::new(),
            rules: Vec::new(),
            duplicates: DuplicateAction::default(),
            polite: Polite::default(),
            rpc: RpcSettings::default(),
            safety: Safety::default(),
            hooks: Vec::new(),
            schedule: Vec::new(),
            unpack: crate::UnpackSettings::default(),
            lan_sharing: false,
            lan_name: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddRequest {
    pub url: String,
    /// Destination directory; the host's default when `None`.
    pub dir: Option<PathBuf>,
    /// Extra request headers, e.g. a cookie from the browser.
    pub headers: Vec<(String, String)>,
    /// Added paused instead of starting.
    pub paused: bool,
    /// File name to save as (e.g. the browser's choice); sanitised by the host.
    #[serde(default)]
    pub name: Option<String>,
    /// The URL is a streaming manifest; download the video it describes.
    #[serde(default)]
    pub media: Option<MediaSpec>,
    /// Contents of a `.torrent` file, read by the client; `url` is then only a label.
    #[serde(default)]
    pub torrent: Option<Vec<u8>>,
    /// More URLs of the same file; connections are spread across all of them.
    #[serde(default)]
    pub mirrors: Vec<String>,
    /// Expected digest; the download fails with [`CHECKSUM_MISMATCH`] if the file differs.
    #[serde(default)]
    pub checksum: Option<Checksum>,
    /// Login for the site (credentials in the URL work too).
    #[serde(default)]
    pub credentials: Option<Credentials>,
    /// Page the link was found on, for rules and the file's origin mark.
    #[serde(default)]
    pub referrer: Option<String>,
    /// Named queue; rules or the main queue when `None`.
    #[serde(default)]
    pub queue: Option<String>,
    #[serde(default)]
    pub priority: Option<Priority>,
    /// Post-download Zynk send/share action; rules apply when `None`.
    #[serde(default)]
    pub zynk: Option<ZynkAction>,
    /// Who sent it, for the library's "where it came from"; `None` is Haul's own window.
    #[serde(default)]
    pub via: Option<Via>,
}

/// Where a download was added from, other than Haul's own window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Via {
    /// The browser extension.
    Browser,
    /// `haul add` or `haul get`.
    Cli,
    /// The aria2-compatible JSON-RPC.
    Rpc,
    /// A list imported from another download manager.
    Import,
}

/// What Haul knows about where a download came from. It stays on this machine: it's shown in
/// the library and never sent anywhere.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Origin {
    /// The page the link was found on.
    pub page: Option<String>,
    pub via: Option<Via>,
    /// The extractor that fetched it, with its version: "yt-dlp 2026.10.07".
    pub tool: Option<String>,
    /// SHA-256 of the finished file, lower-case hex.
    pub sha256: Option<String>,
}

/// What came of an [`AddRequest`] ([`crate::Client::add`], [`crate::RemoteClient::add`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Added {
    /// A new task (it may have failed at once, e.g. an unreadable torrent).
    New(TaskId),
    /// Nothing was added: the link is already in the list (still downloading, or done while
    /// duplicates are skipped), saving into `dir`, as `name` once that's known.
    Existing { id: TaskId, dir: PathBuf, name: Option<String> },
}

/// Everything a client shows, replaced as a whole on every change.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    /// In queue order.
    pub tasks: Vec<TaskView>,
    pub totals: Totals,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Totals {
    /// The batch behind the current Undo action, when several downloads were added together.
    pub undo_added_batch: Vec<TaskId>,
    pub down: Rate,
    pub up: Rate,
    pub active: u32,
    pub queued: u32,
    pub limit: Option<Rate>,
    pub paused_until: Option<Until>,
    /// Unix seconds.
    pub finish_by: Option<u64>,
    pub sleep_when_done: bool,
    /// The computer can't be put to sleep from here (a Flatpak not given logind), so "Sleep
    /// when done" is refused and not offered.
    pub sleep_unavailable: bool,
    /// Measured by the speed test for the current network.
    pub link_capacity: Option<Rate>,
    pub settings: HostSettings,
    /// Hosts with a saved login.
    pub logins: Vec<String>,
    /// Hosts Haul has learned about or the user has a profile for.
    pub hosts: Vec<HostInfo>,
    pub polite: PoliteState,
    /// Unix seconds of the next scheduled start armed to wake the computer.
    pub next_wake: Option<u64>,
    pub lan: LanView,
    /// Pages asked about with [`Command::ResolveMedia`], latest last.
    pub pages: Vec<crate::media::PageMedia>,
    /// Which yt-dlp is used, and Haul's own copy.
    #[serde(default)]
    pub ytdlp: crate::media::YtdlpStatus,
    /// Downloads the main queue runs at once right now: `max_active`, or what Auto chose.
    pub active_limit: u32,
    /// Whether baler is installed, for unpacking archives.
    pub baler: crate::BalerStatus,
    /// Playlists and channels videos were added from, and their checks for new videos.
    pub playlists: Vec<crate::WatchedPlaylist>,
    /// Unix seconds of the last browser contact during this session.
    pub browser_contact: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskView {
    pub id: TaskId,
    pub url: String,
    /// File name, once known; clients fall back to the URL.
    pub name: Option<String>,
    pub kind: Kind,
    pub state: State,
    pub size: Option<u64>,
    pub done: u64,
    pub rate: Rate,
    pub connections: u32,
    /// Byte ranges and who is filling them, for the segment map.
    pub lanes: Vec<Lane>,
    /// Unix seconds.
    pub added_at: u64,
    pub path: Option<PathBuf>,
    pub torrent: Option<TorrentStats>,
    /// e.g. "HTTP/1.1", "HTTP/2", "HTTP/3", once connected.
    #[serde(default)]
    pub protocol: Option<String>,
    /// Unix seconds; set when Done.
    #[serde(default)]
    pub finished_at: Option<u64>,
    /// `Some(true)` once the file matched its checksum; `Some(false)` if it didn't.
    #[serde(default)]
    pub verified: Option<bool>,
    /// Set while a failed download waits to try again (the state is `Queued`).
    #[serde(default)]
    pub retry: Option<Retry>,
    /// Unix seconds: while `Throttled`, when the server said to come back (`Retry-After`).
    #[serde(default)]
    pub wait_until: Option<u64>,
    /// Connections recently dropped for being far slower than the rest, oldest first.
    #[serde(default)]
    pub culls: Vec<Cull>,
    /// Endgame: lanes whose tail a second connection is fetching too; the first to finish wins.
    #[serde(default)]
    pub helpers: Vec<TailRace>,
    /// Named queue; `None` is the main queue.
    #[serde(default)]
    pub queue: Option<String>,
    #[serde(default)]
    pub priority: Priority,
    /// The task's own limit (from the user or a rule).
    #[serde(default)]
    pub speed_limit: Option<Rate>,
    /// Why it isn't faster, while it runs.
    #[serde(default)]
    pub diagnosis: Option<Diagnosis>,
    #[serde(default)]
    pub duplicate: Option<Duplicate>,
    /// Checks on the finished file.
    #[serde(default)]
    pub safety: Option<SafetyReport>,
    /// Post-download commands.
    #[serde(default)]
    pub hooks: Vec<HookRun>,
    /// Rules that applied.
    #[serde(default)]
    pub rules: Vec<String>,
    /// Local URL serving the file to players, after [`Command::Stream`] or [`Command::Play`].
    #[serde(default)]
    pub stream_url: Option<String>,
    /// Recording a live stream, while it runs.
    #[serde(default)]
    pub recording: Option<LiveRecording>,
    /// A finished archive: unpacking it with baler.
    #[serde(default)]
    pub unpack: Option<crate::UnpackView>,
    /// The playlist or channel it was added from.
    #[serde(default)]
    pub group: Option<TaskGroup>,
    /// A finished torrent whose seeding couldn't start, waiting to try again.
    #[serde(default)]
    pub seed_retry: Option<Retry>,
    /// Post-download Zynk action outcome, if a rule or request asked for one.
    #[serde(default)]
    pub zynk: Option<ZynkRun>,
    #[serde(default)]
    pub origin: Origin,
}

/// Downloads added together from one playlist or channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskGroup {
    pub id: u64,
    pub title: String,
}

/// A live stream being recorded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveRecording {
    /// Seconds of video so far.
    pub secs: u64,
    /// Seconds it stops after ([`crate::MediaSpec::record_secs`]); until stopped when `None`.
    pub limit: Option<u64>,
}

impl Default for TaskView {
    fn default() -> Self {
        Self {
            id: TaskId(0),
            url: String::new(),
            name: None,
            kind: Kind::Http,
            state: State::Queued,
            size: None,
            done: 0,
            rate: Rate(0),
            connections: 0,
            lanes: Vec::new(),
            added_at: 0,
            path: None,
            torrent: None,
            protocol: None,
            finished_at: None,
            verified: None,
            retry: None,
            wait_until: None,
            culls: Vec::new(),
            helpers: Vec::new(),
            queue: None,
            priority: Priority::default(),
            speed_limit: None,
            diagnosis: None,
            duplicate: None,
            safety: None,
            hooks: Vec::new(),
            rules: Vec::new(),
            stream_url: None,
            recording: None,
            unpack: None,
            group: None,
            seed_retry: None,
            zynk: None,
            origin: Origin::default(),
        }
    }
}

/// An automatic retry after a temporary failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retry {
    /// 1 for the first retry.
    pub attempt: u32,
    /// Unix seconds.
    pub at: u64,
    /// What went wrong last time.
    pub reason: crate::Msg,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Http,
    Torrent,
    /// HLS or DASH stream.
    Video,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    Queued,
    /// Asking the server about the file.
    Probing,
    Running,
    Paused,
    /// The server asked us to wait; carries its HTTP status.
    Throttled(u16),
    Done,
    /// Why, as a [`crate::Msg`] (see [`crate::Failure`]), or the error's own words.
    Failed(crate::Msg),
}

/// A connection dropped for being slow, e.g. "dropped conn #5: 0.4 MB/s vs median 6.1 MB/s".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cull {
    pub conn: u32,
    pub rate: Rate,
    /// Median speed of the other connections then.
    pub median: Rate,
    /// Unix seconds.
    pub at: u64,
}

/// A connection racing the owner of `lanes[lane]` for that lane's tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TailRace {
    pub lane: u32,
    pub conn: u32,
}

/// One segment: `[start, end)` with bytes up to `cursor` written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lane {
    pub start: u64,
    pub cursor: u64,
    pub end: u64,
    /// Connection filling it; stable for the connection's lifetime, picks its colour.
    pub conn: Option<u32>,
    /// What the connection filling it is delivering.
    #[serde(default)]
    pub rate: Rate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TorrentStats {
    pub up: Rate,
    pub uploaded: u64,
    pub seeds: u32,
    pub peers: u32,
    /// One bit per piece, LSB first.
    pub pieces: Vec<u8>,
    pub piece_count: u32,
    /// Finished and uploading to others.
    #[serde(default)]
    pub seeding: bool,
    #[serde(default)]
    pub files: Vec<TorrentFile>,
}

/// One file of a torrent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentFile {
    /// Relative to the torrent's folder.
    pub path: PathBuf,
    pub size: u64,
    pub done: u64,
}

impl State {
    /// Failed because the site wants a (different) login; clients can ask for one and send
    /// [`Command::Login`].
    pub fn needs_login(&self) -> bool {
        matches!(self, Self::Failed(why) if why.id == LOGIN_NEEDED || why.id == LOGIN_FAILED)
    }

    /// Failed because an SSH key needs its passphrase; clients can ask for it and send
    /// [`Command::Passphrase`].
    pub fn needs_passphrase(&self) -> bool {
        matches!(self, Self::Failed(why) if why.id == KEY_PASSPHRASE_NEEDED)
    }

    /// Failed with this message id.
    pub fn failed_with(&self, id: &str) -> bool {
        matches!(self, Self::Failed(why) if why.id == id)
    }
}

impl TaskView {
    /// Fraction done in `[0, 1]`, if the size is known.
    #[expect(clippy::cast_precision_loss, clippy::cast_possible_truncation, reason = "display only")]
    pub fn fraction(&self) -> Option<f32> {
        self.size.filter(|&s| s > 0).map(|s| (self.done as f64 / s as f64).min(1.0) as f32)
    }

    /// The file name, or until the server has named it, the last part of the link's path.
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or_else(|| link_name(&self.url))
    }
}

/// `a.iso` for `https://host/dir/a.iso?sig=1`; the whole link when its path names no file.
fn link_name(url: &str) -> &str {
    let Some((_, rest)) = url.split_once("://") else { return url };
    let path = rest.split(['?', '#']).next().unwrap_or(rest);
    match path.split_once('/') {
        Some((_, path)) => path.rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or(url),
        None => url,
    }
}

#[cfg(test)]
mod tests {
    use super::link_name;

    #[test]
    fn names_from_links() {
        assert_eq!(link_name("https://h.example/dir/a.iso?sig=1#x"), "a.iso");
        assert_eq!(link_name("http://h.example:8080/a.iso"), "a.iso");
        assert_eq!(link_name("https://h.example/dir/"), "https://h.example/dir/");
        assert_eq!(link_name("https://h.example"), "https://h.example");
        assert_eq!(link_name("magnet:?xt=urn:btih:abc"), "magnet:?xt=urn:btih:abc");
    }
}
