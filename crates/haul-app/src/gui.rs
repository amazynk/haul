use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::Result;
use haul_ipc::Client;
use haul_ui::{BrowserSetup, NoUpdates, UpdateStatus};

use crate::{
    autostart,
    update::{self, Status, Unavailable},
};

thread_local! {
    /// The UI thread's app, so a `Show` from a socket client can reach it.
    static APP: RefCell<Option<Rc<haul_ui::App>>> = const { RefCell::new(None) };
}

/// Set once the event loop runs; requests sent earlier would be lost.
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Runs the UI until Quit.
pub(crate) fn run(client: Client, show: bool) -> Result<()> {
    let app = Rc::new(haul_ui::App::new(client)?);
    app.set_system(Arc::new(Desktop));
    haul_ui::timing::step("windows built");
    if show && let Err(e) = app.show() {
        // The GPU can't draw the window: Haul starts again in software once this one has quit.
        if haul_ui::software_fallback_needed() {
            return Ok(());
        }
        return Err(e.into());
    }
    APP.with(|slot| slot.replace(Some(Rc::clone(&app))));
    let _ = slint::invoke_from_event_loop(|| RUNNING.store(true, Ordering::Release));
    let result = app.run();
    RUNNING.store(false, Ordering::Release);
    APP.with(RefCell::take);
    Ok(result?)
}

/// Raises the main window; callable from any thread. False until the UI is up.
pub(crate) fn show() -> bool {
    RUNNING.load(Ordering::Acquire)
        && slint::invoke_from_event_loop(|| {
            APP.with(|slot| {
                if let Some(app) = slot.borrow().as_ref() {
                    let _ = app.show();
                }
            });
        })
        .is_ok()
}

/// Quits the UI like the tray's Quit; callable from any thread. False until the UI is up.
pub(crate) fn quit() -> bool {
    RUNNING.load(Ordering::Acquire) && slint::quit_event_loop().is_ok()
}

/// Start at login and self-update, for Settings.
struct Desktop;

impl haul_ui::System for Desktop {
    fn setup_browser(&self) -> Result<BrowserSetup, String> {
        if haul_platform::paths::Paths::isolated_home().is_some() {
            return Ok(BrowserSetup::Isolated);
        }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let host = haul_native_host::host_beside(&exe);
        if !host.is_file() {
            return Ok(BrowserSetup::MissingHost);
        }
        haul_native_host::register_browsers(&host)
            .map(
                |registered| if registered.is_some() { BrowserSetup::Ready } else { BrowserSetup::NoBrowser },
            )
            .map_err(|e| e.to_string())
    }

    fn autostart(&self) -> Result<bool, String> {
        autostart::is_enabled().map_err(|e| format!("{e:#}"))
    }

    fn set_autostart(&self, on: bool) -> Result<(), String> {
        autostart::set(on).map_err(|e| format!("{e:#}"))
    }

    fn update_status(&self) -> UpdateStatus {
        to_ui(update::updater().status())
    }

    fn set_automatic_updates(&self, on: bool) {
        update::updater().set_automatic(on);
    }

    fn check_updates(&self, download: bool) -> UpdateStatus {
        to_ui(update::updater().check(download))
    }

    fn restart_after_quit(&self) {
        update::updater().restart_after_quit();
    }
}

fn to_ui(status: Status) -> UpdateStatus {
    match status {
        Status::Unavailable(why) => UpdateStatus::Unavailable(match why {
            Unavailable::NoFeed => NoUpdates::NoFeed,
            Unavailable::Flatpak => NoUpdates::Flatpak,
            Unavailable::NotInstalled => NoUpdates::NotInstalled,
        }),
        Status::Idle => UpdateStatus::Idle,
        Status::Checking => UpdateStatus::Checking,
        Status::UpToDate => UpdateStatus::UpToDate,
        Status::Available { version } => UpdateStatus::Available { version },
        Status::Downloading { version, percent } => UpdateStatus::Downloading { version, percent },
        Status::Ready { version } => UpdateStatus::Ready { version },
        Status::Failed(e) => UpdateStatus::Failed(e),
    }
}
