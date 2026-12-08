//! Self-update through velopack: a background check a few minutes after start and then daily,
//! downloading deltas when the feed has them; the update is applied when Haul quits. Off for
//! Flatpak, package-manager installs, dev builds and builds without a feed.

use std::{
    env, fmt,
    path::Path,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail};
use tokio::{runtime::Handle, sync::watch, task::JoinHandle};
use velopack::{
    UpdateCheck, UpdateManager, VelopackApp,
    sources::{FileSource, HttpSource, UpdateSource},
};

/// HTTPS directory of this distribution's published Velopack channel files.
const RELEASE_FEED: Option<&str> = option_env!("HAUL_RELEASE_FEED");
/// Local test override accepting an HTTP(S) directory or a filesystem path.
const FEED_ENV: &str = "HAUL_UPDATE_FEED";
/// Well clear of startup.
const FIRST_CHECK: Duration = Duration::from_mins(3);
const INTERVAL: Duration = Duration::from_hours(24);
/// How often the background task wakes to see whether a day has passed (sleep doesn't count
/// suspended time).
const TICK: Duration = Duration::from_hours(1);

/// Handles velopack's install, update and uninstall hooks (which exit the process). First thing
/// in `main`; does nothing unless velopack installed this copy.
pub(crate) fn startup() {
    if !velopack_layout() {
        return;
    }
    let app = VelopackApp::build().set_auto_apply_on_startup(false);
    #[cfg(windows)]
    let app = app
        .on_after_install_fast_callback(|_| hooks::installed())
        .on_after_update_fast_callback(|_| hooks::installed())
        .on_before_uninstall_fast_callback(|_| hooks::uninstalling());
    let mut app = app;
    app.run();
}

/// Whether this copy sits where velopack puts it: an `AppImage`, an `.app` bundle with velopack's
/// manifest, or `current\haul.exe` beside `Update.exe`.
fn velopack_layout() -> bool {
    let Ok(exe) = env::current_exe() else { return false };
    let dir = exe.parent();
    if cfg!(windows) {
        env::args().nth(1).is_some_and(|a| a.starts_with("--veloapp-"))
            || dir.and_then(Path::parent).is_some_and(|root| root.join("Update.exe").is_file())
    } else if cfg!(target_os = "macos") {
        dir.is_some_and(|d| d.join("sq.version").is_file())
    } else {
        env::var_os("APPIMAGE").is_some() && dir.is_some_and(|d| d.join("sq.version").is_file())
    }
}

/// Why this copy of Haul doesn't update itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unavailable {
    /// This build has no release feed (`HAUL_RELEASE_FEED` unset).
    NoFeed,
    /// Flatpak updates it.
    Flatpak,
    /// Not installed by Haul's installer: a distro package, Homebrew-less copy, dev build.
    NotInstalled,
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoFeed => "this build has no update feed",
            Self::Flatpak => "Flatpak keeps Haul up to date",
            Self::NotInstalled => {
                "Haul wasn't installed with its installer; update it the way you installed it"
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Status {
    Unavailable(Unavailable),
    Idle,
    Checking,
    UpToDate,
    /// Found by a check that doesn't download.
    Available {
        version: String,
    },
    Downloading {
        version: String,
        percent: u8,
    },
    /// Downloaded; applied when Haul quits (or restarts for it).
    Ready {
        version: String,
    },
    Failed(String),
}

/// The app's updater; clones share state.
#[derive(Clone)]
pub(crate) struct Updater(Arc<Inner>);

struct Inner {
    feed: Result<String, Unavailable>,
    manager: OnceLock<Result<UpdateManager, Unavailable>>,
    status: watch::Sender<Status>,
    automatic: AtomicBool,
    restart: AtomicBool,
    busy: Mutex<()>,
}

impl fmt::Debug for Updater {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Updater").field("status", &self.status()).finish_non_exhaustive()
    }
}

/// The process-wide updater, for the UI.
pub(crate) fn updater() -> &'static Updater {
    static UPDATER: OnceLock<Updater> = OnceLock::new();
    UPDATER.get_or_init(Updater::new)
}

impl Updater {
    fn new() -> Self {
        let feed = if haul_platform::autostart::in_flatpak() {
            Err(Unavailable::Flatpak)
        } else {
            env::var(FEED_ENV)
                .ok()
                .filter(|f| !f.is_empty())
                .or_else(|| RELEASE_FEED.filter(|url| url.starts_with("https://")).map(str::to_owned))
                .ok_or(Unavailable::NoFeed)
        };
        Self::with_feed(feed)
    }

    fn with_feed(feed: Result<String, Unavailable>) -> Self {
        let status = match feed {
            Ok(_) => Status::Idle,
            Err(why) => Status::Unavailable(why),
        };
        Self(Arc::new(Inner {
            feed,
            manager: OnceLock::new(),
            status: watch::Sender::new(status),
            automatic: AtomicBool::new(true),
            restart: AtomicBool::new(false),
            busy: Mutex::new(()),
        }))
    }

    /// The installed version (velopack's, when it manages this copy).
    pub(crate) fn version(&self) -> String {
        self.manager().map_or_else(
            |_| env!("CARGO_PKG_VERSION").to_owned(),
            UpdateManager::get_current_version_as_string,
        )
    }

    pub(crate) fn status(&self) -> Status {
        self.0.status.borrow().clone()
    }

    /// Follows status changes (for a Settings page or a "restart to update" badge).
    #[expect(dead_code, reason = "for the Settings page")]
    pub(crate) fn subscribe(&self) -> watch::Receiver<Status> {
        self.0.status.subscribe()
    }

    /// Whether the background task checks and downloads by itself (on by default).
    #[cfg(feature = "gui")]
    pub(crate) fn set_automatic(&self, on: bool) {
        self.0.automatic.store(on, Ordering::Relaxed);
    }

    pub(crate) fn automatic(&self) -> bool {
        self.0.automatic.load(Ordering::Relaxed)
    }

    /// After the app quits, apply the downloaded update and start Haul again. The caller then
    /// quits the app the normal way.
    #[cfg(feature = "gui")]
    pub(crate) fn restart_after_quit(&self) {
        self.0.restart.store(true, Ordering::Relaxed);
    }

    fn set(&self, status: Status) -> Status {
        self.0.status.send_replace(status.clone());
        status
    }

    fn manager(&self) -> Result<&UpdateManager, Unavailable> {
        self.0
            .manager
            .get_or_init(|| {
                let feed = self.0.feed.as_deref().map_err(|why| *why)?;
                if !velopack_layout() {
                    return Err(Unavailable::NotInstalled);
                }
                UpdateManager::new_boxed(source(feed), None, None).map_err(|e| {
                    tracing::debug!("not self-updating: {e}");
                    Unavailable::NotInstalled
                })
            })
            .as_ref()
            .map_err(|why| *why)
    }

    /// Checks the feed and, with `download`, fetches the update. Blocks; one at a time.
    pub(crate) fn check(&self, download: bool) -> Status {
        let _busy = self.0.busy.lock().unwrap_or_else(PoisonError::into_inner);
        let manager = match self.manager() {
            Ok(m) => m,
            Err(why) => return self.set(Status::Unavailable(why)),
        };
        if let Some(pending) = manager.get_update_pending_restart() {
            return self.set(Status::Ready { version: pending.Version });
        }
        self.set(Status::Checking);
        let status = self.check_with(manager, download).unwrap_or_else(|e| {
            tracing::warn!("update check failed: {e:#}");
            Status::Failed(format!("{e:#}"))
        });
        self.set(status)
    }

    fn check_with(&self, manager: &UpdateManager, download: bool) -> Result<Status> {
        let UpdateCheck::UpdateAvailable(info) = manager.check_for_updates()? else {
            return Ok(Status::UpToDate);
        };
        let version = info.TargetFullRelease.Version.clone();
        if !download {
            return Ok(Status::Available { version });
        }
        tracing::info!(%version, deltas = info.DeltasToTarget.len(), "downloading update");
        let (progress, percents) = mpsc::channel::<i16>();
        thread::scope(|scope| {
            scope.spawn(|| {
                for percent in percents {
                    let percent = u8::try_from(percent.clamp(0, 100)).unwrap_or(0);
                    self.set(Status::Downloading { version: version.clone(), percent });
                }
            });
            manager.download_updates(&info, Some(progress))
        })?;
        Ok(Status::Ready { version })
    }

    /// Checks shortly after start, then daily, while automatic updates are on.
    pub(crate) fn spawn_background(&self, handle: &Handle) -> Option<JoinHandle<()>> {
        if matches!(self.status(), Status::Unavailable(_)) {
            return None;
        }
        let updater = self.clone();
        Some(handle.spawn(async move {
            tokio::time::sleep(FIRST_CHECK).await;
            let mut last: Option<SystemTime> = None;
            loop {
                let due = last.is_none_or(|t| t.elapsed().unwrap_or(INTERVAL) >= INTERVAL);
                if due && updater.automatic() {
                    last = Some(SystemTime::now());
                    let worker = updater.clone();
                    let status = tokio::task::spawn_blocking(move || worker.check(true)).await;
                    if matches!(status, Ok(Status::Unavailable(_) | Status::Ready { .. })) {
                        return;
                    }
                }
                tokio::time::sleep(TICK).await;
            }
        }))
    }

    /// When the app quits: hands a downloaded update to velopack's updater, which waits for this
    /// process to exit, applies it and (if asked) starts Haul again.
    pub(crate) fn apply_on_exit(&self) {
        let Ok(manager) = self.manager() else { return };
        let Some(pending) = manager.get_update_pending_restart() else { return };
        let restart = self.0.restart.load(Ordering::Relaxed);
        tracing::info!(version = %pending.Version, restart, "applying update after exit");
        if let Err(e) = manager.wait_exit_then_apply_updates(&pending, true, restart, Vec::<String>::new()) {
            tracing::warn!("couldn't start the updater: {e}");
        }
    }
}

fn source(feed: &str) -> Box<dyn UpdateSource> {
    if feed.starts_with("https://") || feed.starts_with("http://") {
        Box::new(HttpSource::new(feed))
    } else {
        Box::new(FileSource::new(Path::new(feed)))
    }
}

/// `haul update [--check]`.
#[expect(clippy::print_stdout, reason = "the command's output")]
pub(crate) fn run_cli(check_only: bool) -> Result<()> {
    let updater = updater();
    match updater.check(!check_only) {
        Status::Unavailable(why) => println!("Haul doesn't update itself here: {why}."),
        Status::UpToDate => println!("Haul {} is up to date.", updater.version()),
        Status::Available { version } => println!("Haul {version} is available; `haul update` installs it."),
        Status::Ready { version } if app_running() => {
            println!("Haul {version} is downloaded and will be installed when Haul quits.");
        }
        Status::Ready { version } => {
            println!("Installing Haul {version}.");
            updater.apply_on_exit();
        }
        Status::Failed(e) => bail!("update failed: {e}"),
        Status::Idle | Status::Checking | Status::Downloading { .. } => {}
    }
    Ok(())
}

fn app_running() -> bool {
    let connect = async {
        let endpoint = haul_ipc::Endpoint::from_env()?;
        haul_ipc::RemoteClient::connect(&endpoint).await.context("connecting")
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .is_ok_and(|rt| rt.block_on(connect).is_ok())
}

/// Windows installer hooks: velopack runs `haul --veloapp-*` and gives each a few seconds.
#[cfg(windows)]
mod hooks {
    use std::env;

    use haul_native_host::{Browser, Locations};
    use haul_platform::{autostart::Autostart, paths::Paths, shell};

    pub(super) fn installed() {
        if Paths::isolated_home().is_some() {
            return;
        }
        let Ok(exe) = env::current_exe() else { return };
        if let Err(e) = shell::register_handlers(&exe) {
            tracing::warn!("couldn't register magnet and .torrent handlers: {e}");
        }
        let host = haul_native_host::host_beside(&exe);
        if host.is_file() {
            let _ = haul_native_host::ensure_installed(&host);
        }
    }

    pub(super) fn uninstalling() {
        if Paths::isolated_home().is_some() {
            return;
        }
        let _ = shell::unregister_handlers();
        if let Ok(start) = Autostart::current() {
            let _ = start.disable();
        }
        if let Ok(locations) = Locations::current() {
            let _ = haul_native_host::uninstall(&locations, &Browser::ALL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_feed_without_install_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let updater = Updater::with_feed(Ok(dir.path().to_string_lossy().into_owned()));
        assert_eq!(updater.status(), Status::Idle);
        assert_eq!(updater.check(true), Status::Unavailable(Unavailable::NotInstalled));
        updater.apply_on_exit();
    }

    #[test]
    fn no_feed_means_no_background_task() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let updater = Updater::with_feed(Err(Unavailable::NoFeed));
        assert!(updater.spawn_background(rt.handle()).is_none());
        assert_eq!(updater.check(false), Status::Unavailable(Unavailable::NoFeed));
    }
}
