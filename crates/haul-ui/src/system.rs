//! What the desktop app does beyond the engine, which Settings controls: starting at login and
//! updating itself. The binary provides it; the UI makes the blocking calls on a worker thread.

pub use haul_ui_markup::main::BrowserSetup;

/// Why this copy of Haul doesn't update itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoUpdates {
    /// The build has no release feed.
    NoFeed,
    /// Flatpak updates it.
    Flatpak,
    /// Not installed with Haul's installer: a distro package, a dev build.
    NotInstalled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStatus {
    Unavailable(NoUpdates),
    Idle,
    Checking,
    UpToDate,
    /// Found by a check that didn't download it.
    Available {
        version: String,
    },
    Downloading {
        version: String,
        percent: u8,
    },
    /// Downloaded; installed when Haul quits.
    Ready {
        version: String,
    },
    Failed(String),
}

pub trait System: Send + Sync {
    /// Checks or repairs the installed browser helper. Called off the UI thread.
    fn setup_browser(&self) -> Result<BrowserSetup, String> {
        Ok(BrowserSetup::Unavailable)
    }
    /// Whether Haul starts at login. Blocks briefly.
    fn autostart(&self) -> Result<bool, String>;
    /// Blocks; the system may ask the user first.
    fn set_autostart(&self, on: bool) -> Result<(), String>;
    /// Cheap; Settings polls it while open.
    fn update_status(&self) -> UpdateStatus;
    /// Whether the app checks and downloads updates by itself.
    fn set_automatic_updates(&self, on: bool);
    /// Checks the feed and, with `download`, fetches the update. Blocks.
    fn check_updates(&self, download: bool) -> UpdateStatus;
    /// Installs the downloaded update after the app quits, then starts it again.
    fn restart_after_quit(&self);
}

/// Running in a Flatpak sandbox, which can't set wake timers (no `systemd-run`, no RTC).
pub(crate) fn sandboxed() -> bool {
    cfg!(target_os = "linux") && std::path::Path::new("/.flatpak-info").exists()
}
