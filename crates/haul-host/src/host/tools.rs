//! Which yt-dlp Haul uses (the configured one, else Haul's own copy, else one on PATH), and
//! Haul's own copy: installed, updated and removed on request, and updated at most daily, in
//! the background, when it's about to be used. Configured and PATH copies are never updated.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use haul_http::Proxy;
use haul_ipc::{YtdlpCopy, YtdlpJob, YtdlpSource, YtdlpStatus};
use haul_media::managed::{self, Origin, Step};
use tokio::task::AbortHandle;

use super::Host;
use crate::{runner::Event, until::unix_now};

/// Haul's own copy is checked for updates at most this often.
const CHECK_EVERY: u64 = 24 * 60 * 60;
/// Beside the copy: when it was last checked for updates (Unix seconds).
const STAMP: &str = "yt-dlp.checked";
/// Copies installed or removed outside Haul are noticed this often.
const RESCAN_EVERY: Duration = Duration::from_secs(10);

#[derive(Debug, Default)]
pub(crate) struct Ytdlp {
    status: YtdlpStatus,
    /// `--version` answers by path, with the file's modification time when asked.
    versions: HashMap<PathBuf, (Option<SystemTime>, Option<String>)>,
    /// `--version` still running for these.
    asking: HashSet<PathBuf>,
    job: Option<AbortHandle>,
    scanned: Option<Instant>,
}

impl Ytdlp {
    pub(crate) fn status(&self) -> &YtdlpStatus {
        &self.status
    }
}

impl Host {
    /// The yt-dlp to run now, if any. Haul's own copy is checked for updates in the background
    /// (at most daily) while this one is used.
    pub(super) fn ytdlp_for_use(&mut self) -> Option<PathBuf> {
        self.rescan_ytdlp();
        let active = self.ytdlp.status.active.clone()?;
        if active.source == YtdlpSource::Managed {
            self.update_ytdlp_if_due();
        }
        Some(active.path)
    }

    /// Looks again at which copies exist; true if clients should hear.
    pub(super) fn rescan_ytdlp(&mut self) -> bool {
        self.ytdlp.scanned = Some(Instant::now());
        let tools = self.config.tools.clone();
        let tools = tools.as_deref();
        let active = managed::choose(self.config.ytdlp.as_deref(), tools).map(|(path, origin)| {
            let source = match origin {
                Origin::Configured => YtdlpSource::Configured,
                Origin::Managed => YtdlpSource::Managed,
                Origin::System => YtdlpSource::System,
            };
            self.ytdlp_copy(path, source)
        });
        let managed = match &active {
            Some(copy) if copy.source == YtdlpSource::Managed => Some(copy.clone()),
            _ => tools
                .map(managed::path)
                .filter(|p| p.is_file())
                .map(|p| self.ytdlp_copy(p, YtdlpSource::Managed)),
        };
        let before = (self.ytdlp.status.active.take(), self.ytdlp.status.managed.take());
        self.ytdlp.status.active = active;
        self.ytdlp.status.managed = managed;
        before != (self.ytdlp.status.active.clone(), self.ytdlp.status.managed.clone())
    }

    /// Periodic look at the copies; true if clients should hear.
    pub(super) fn upkeep_ytdlp(&mut self) -> bool {
        if self.ytdlp.scanned.is_some_and(|t| t.elapsed() < RESCAN_EVERY) {
            return false;
        }
        self.rescan_ytdlp()
    }

    /// A copy with its version, if known; asks for it in the background otherwise.
    fn ytdlp_copy(&mut self, path: PathBuf, source: YtdlpSource) -> YtdlpCopy {
        let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        let version = match self.ytdlp.versions.get(&path) {
            Some((when, version)) if *when == modified => version.clone(),
            _ => {
                if self.ytdlp.asking.insert(path.clone()) {
                    let (events, path) = (self.events.clone(), path.clone());
                    tokio::spawn(async move {
                        let version = managed::version(&path).await;
                        let _ = events.send(Event::YtdlpVersion(path, modified, version));
                    });
                }
                None
            }
        };
        YtdlpCopy { path, version, source }
    }

    /// Downloads Haul's own copy, or updates it if it's there.
    pub(super) fn install_ytdlp(&mut self) {
        if self.ytdlp.status.job.is_some() {
            return;
        }
        let Some(tools) = self.config.tools.clone() else {
            self.ytdlp.status.error = Some(haul_ipc::Msg::new("ytdlp-no-tools-dir"));
            return;
        };
        let own = managed::path(&tools);
        let installed = own.is_file();
        let http = self.http_config();
        let proxy = proxy_arg(&http.proxy);
        let releases = self.config.ytdlp_releases.clone();
        let events = self.events.clone();
        stamp(&tools);
        self.ytdlp.status.error = None;
        self.ytdlp.status.job =
            Some(if installed { YtdlpJob::Updating } else { YtdlpJob::Downloading { done: 0, total: None } });
        let job = tokio::spawn(async move {
            let result = async {
                if installed {
                    match managed::update(&own, proxy.as_deref()).await {
                        Ok(()) => return Ok(()),
                        // Broken or unable to update itself: a fresh copy, then.
                        Err(e) => tracing::warn!(error = %e, "yt-dlp -U failed; downloading it again"),
                    }
                }
                let steps = events.clone();
                let step = move |step| {
                    let job = match step {
                        Step::Downloading { done, total } => YtdlpJob::Downloading { done, total },
                        Step::Verifying => YtdlpJob::Verifying,
                    };
                    let _ = steps.send(Event::YtdlpStep(job));
                };
                let (path, version) = Box::pin(managed::install(&releases, &tools, http, step)).await?;
                tracing::info!(path = %path.display(), version, "installed yt-dlp");
                Ok(())
            }
            .await;
            let _ = events.send(Event::YtdlpDone(result.map_err(|e: haul_media::Error| e.to_string())));
        });
        self.ytdlp.job = Some(job.abort_handle());
    }

    /// Updates Haul's own copy in the background if it wasn't checked within a day.
    fn update_ytdlp_if_due(&mut self) {
        let Some(tools) = self.config.tools.clone() else { return };
        if self.ytdlp.status.job.is_some() || unix_now().saturating_sub(stamped(&tools)) < CHECK_EVERY {
            return;
        }
        stamp(&tools);
        let own = managed::path(&tools);
        let proxy = proxy_arg(&self.http_config().proxy);
        let events = self.events.clone();
        self.ytdlp.status.job = Some(YtdlpJob::Updating);
        let job = tokio::spawn(async move {
            let result = managed::update(&own, proxy.as_deref()).await.map_err(|e| e.to_string());
            let _ = events.send(Event::YtdlpDone(result));
        });
        self.ytdlp.job = Some(job.abort_handle());
    }

    /// Deletes Haul's own copy, stopping an install or update first.
    pub(super) fn remove_ytdlp(&mut self) {
        if let Some(job) = self.ytdlp.job.take() {
            job.abort();
        }
        self.ytdlp.status.job = None;
        self.ytdlp.status.error = None;
        if let Some(tools) = &self.config.tools {
            if let Err(e) = managed::remove(tools) {
                self.ytdlp.status.error = Some(haul_ipc::Msg::new("ytdlp-delete-failed").with("error", e));
            }
            let _ = std::fs::remove_file(tools.join(STAMP));
            self.ytdlp.versions.remove(&managed::path(tools));
        }
        self.rescan_ytdlp();
    }

    /// Install or update progress.
    pub(super) fn ytdlp_step(&mut self, job: YtdlpJob) -> bool {
        if self.ytdlp.job.is_none() {
            // Removed meanwhile.
            return false;
        }
        self.ytdlp.status.job = Some(job);
        true
    }

    pub(super) fn ytdlp_done(&mut self, result: Result<(), String>) {
        if self.ytdlp.job.take().is_none() {
            return;
        }
        if let Err(e) = &result {
            tracing::warn!(error = %e, "could not install or update yt-dlp");
        }
        self.ytdlp.status.job = None;
        self.ytdlp.status.error = result.err().map(|e| install_msg(&e));
        if let Some(tools) = &self.config.tools {
            self.ytdlp.versions.remove(&managed::path(tools));
        }
        self.rescan_ytdlp();
    }

    pub(super) fn ytdlp_version(
        &mut self,
        path: PathBuf,
        modified: Option<SystemTime>,
        version: Option<String>,
    ) {
        self.ytdlp.asking.remove(&path);
        self.ytdlp.versions.insert(path, (modified, version));
        self.rescan_ytdlp();
    }
}

/// Why getting or updating yt-dlp failed: a known kind, or the error in "didn't work: …".
fn install_msg(error: &str) -> haul_ipc::Msg {
    let m = haul_ipc::Msg::from_ytdlp(error);
    match m.id.as_str() {
        "ytdlp-no-build" | "ytdlp-checksum" | "ytdlp-wont-run" => m,
        _ => haul_ipc::Msg::new("ytdlp-install-failed").with("error", error),
    }
}

/// The proxy for `yt-dlp -U`, when Haul's is a plain URL; otherwise yt-dlp's own choice
/// (which follows the `*_PROXY` variables).
fn proxy_arg(proxy: &Proxy) -> Option<String> {
    match proxy {
        Proxy::Url(url) => Some(url.clone()),
        Proxy::None | Proxy::System | Proxy::Pac(_) => None,
    }
}

/// When Haul's own copy was last checked for updates.
fn stamped(tools: &Path) -> u64 {
    std::fs::read_to_string(tools.join(STAMP)).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}

fn stamp(tools: &Path) {
    let _ = std::fs::create_dir_all(tools);
    if let Err(e) = std::fs::write(tools.join(STAMP), unix_now().to_string()) {
        tracing::debug!(error = %e, "could not note the yt-dlp update check");
    }
}
