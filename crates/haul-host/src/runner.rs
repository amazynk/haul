use std::{io, sync::Arc};

use haul_engine::{Options, Outcome, Progress, SourceError, Target};
use haul_http::HttpConfig;
use haul_ipc::{HookOutcome, SafetyReport, Until, ZynkState};
use haul_platform::Inhibitor;
use haul_store::Store;
use haul_types::TaskId;
use http::{HeaderName, HeaderValue};
use tokio::sync::{mpsc, oneshot};

/// What downloads and background checks report back to the host.
#[derive(Debug)]
pub(crate) enum Event {
    /// A task's link is a Metalink listing these files; the task itself takes the first.
    Metalink(TaskId, Vec<String>),
    Progress(TaskId, Progress),
    Ended(TaskId, Ended),
    /// A "pause until" condition holds.
    UntilMet(Until),
    /// "Sleep when done": the grace period passed.
    SleepDue,
    /// A keep-awake lock, as requested.
    Inhibitor(io::Result<Inhibitor>),
    /// A torrent's latest state, downloading or seeding.
    Torrent(TaskId, Box<haul_torrent::Status>),
    /// A finished torrent stopped seeding; `true` if for good (ratio reached or paused by the
    /// user), `false` if only for now (quitting, removed).
    SeedEnded(TaskId, bool),
    /// Seeding couldn't start and is tried again then (`None`: it started).
    SeedRetry(TaskId, Option<haul_ipc::Retry>),
    /// Polite mode measured a round trip.
    Latency(std::time::Duration),
    /// Polite mode asked how long the user has been idle; `None` if the desktop won't say.
    Idle(Option<std::time::Duration>),
    /// A finished file was checked.
    Safety(TaskId, SafetyReport),
    /// A post-download command (by index) ended.
    Hook(TaskId, usize, HookOutcome),
    /// A post-download Zynk action ended.
    ZynkDone(TaskId, ZynkState),
    /// A finished file's SHA-256, as hex, or `None` if it couldn't be read.
    Hashed(TaskId, Option<String>),
    /// The OS wake job was set for this time (or cleared), or couldn't be.
    WakeArmed(Option<u64>, io::Result<()>),
    /// The LAN node started under this name, or couldn't.
    LanStarted(String, Result<Arc<haul_lan::Node>, String>),
    /// Pairing finished: the peer's name, or why not.
    LanPaired(Result<String, String>),
    /// A live recording has this many seconds of video.
    Recorded(TaskId, u64),
    /// What yt-dlp found on a page (or why it couldn't).
    Resolved(String, Result<haul_ipc::PageInfo, haul_ipc::Msg>),
    /// Installing or updating Haul's own yt-dlp got this far.
    YtdlpStep(haul_ipc::YtdlpJob),
    /// Installing or updating Haul's own yt-dlp ended.
    YtdlpDone(Result<(), String>),
    /// What `yt-dlp --version` said for a copy (modified then), if it ran.
    YtdlpVersion(std::path::PathBuf, Option<std::time::SystemTime>, Option<String>),
    /// baler ended for a task.
    Unpacked(TaskId, Box<crate::host::UnpackRun>),
    /// Unpacked archives went to the Trash, or didn't: `Ok(false)` when some were kept
    /// (missing or changed).
    Trashed(TaskId, Result<bool, String>),
    /// The Baler installer exited.
    BalerInstalled(Result<(), String>),
    /// Which interfaces answered for this installation of Baler.
    BalerChecked(Arc<haul_unpack::Install>, Option<haul_unpack::Install>),
    /// A watched playlist (by group) was listed again, or couldn't be.
    Checked(u64, Result<haul_media::ytdlp::Playlist, haul_ipc::Msg>),
}

#[derive(Debug)]
pub(crate) enum Ended {
    Done(Box<Outcome>),
    /// Stopped on request; progress is saved in the journal.
    Stopped,
    Failed(haul_ipc::Msg),
    /// Failed for now (network, server error); worth trying again, after `after` if the server
    /// said so.
    Retry {
        reason: haul_ipc::Msg,
        after: Option<std::time::Duration>,
    },
    /// A torrent has every piece; it carries on seeding.
    Torrent(Box<haul_torrent::Status>),
    /// A video stream was saved to `path`.
    Saved {
        path: std::path::PathBuf,
        bytes: u64,
    },
}

/// Everything one download needs.
#[derive(Debug)]
pub(crate) struct Spec {
    pub(crate) id: TaskId,
    pub(crate) url: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) target: Target,
    pub(crate) http: HttpConfig,
    pub(crate) options: Options,
    pub(crate) store: Arc<Store>,
    /// File name to use instead of the server's, until the file exists.
    pub(crate) name: Option<String>,
    pub(crate) mirrors: Vec<String>,
    pub(crate) checksum: Option<haul_types::Checksum>,
    pub(crate) credentials: Option<haul_types::Credentials>,
    pub(crate) vault: Arc<dyn haul_store::Vault>,
    pub(crate) sftp: haul_ftp::SftpConfig,
    /// `url` is a Metalink document; download its file at this index.
    pub(crate) metalink_file: Option<u32>,
    /// Asked for copies on paired LAN peers.
    pub(crate) lan: Option<Arc<haul_lan::Node>>,
}

/// A running download. Dropping it also stops the download.
#[derive(Debug)]
pub(crate) struct Job {
    stop: Option<oneshot::Sender<()>>,
}

impl Job {
    /// Runs `run` until it ends, reporting how; it should end soon after its receiver fires.
    pub(crate) fn spawn<F>(
        id: TaskId,
        events: mpsc::UnboundedSender<Event>,
        run: impl FnOnce(oneshot::Receiver<()>) -> F,
    ) -> Self
    where
        F: Future<Output = Ended> + Send + 'static,
    {
        let (stop, stopped) = oneshot::channel();
        let run = run(stopped);
        tokio::spawn(async move {
            let ended = run.await;
            let _ = events.send(Event::Ended(id, ended));
        });
        Self { stop: Some(stop) }
    }

    pub(crate) fn start(spec: Spec, events: mpsc::UnboundedSender<Event>) -> Self {
        let (stop, stopped) = oneshot::channel();
        tokio::spawn(async move {
            let id = spec.id;
            let ended = Box::pin(crate::fetch::run(spec, stopped, &events)).await;
            let _ = events.send(Event::Ended(id, ended));
        });
        Self { stop: Some(stop) }
    }

    pub(crate) fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }

    /// Asked to stop and winding down.
    pub(crate) fn stopping(&self) -> bool {
        self.stop.is_none()
    }
}

pub(crate) fn http_config(
    mut cfg: HttpConfig,
    headers: &[(String, String)],
) -> Result<HttpConfig, SourceError> {
    let bad = |e: &dyn std::fmt::Display| SourceError::Protocol(format!("bad header: {e}"));
    for (name, value) in headers {
        let name = HeaderName::try_from(name.trim()).map_err(|e| bad(&e))?;
        let value = HeaderValue::try_from(value.trim()).map_err(|e| bad(&e))?;
        cfg.headers.append(name, value);
    }
    Ok(cfg)
}
