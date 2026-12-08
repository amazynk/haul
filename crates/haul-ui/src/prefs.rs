//! UI settings that outlive the process, as JSON in the config directory.
//!
//! A missing or unreadable file means defaults; writes are debounced and atomic.

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use slint::{Timer, TimerMode};

use crate::{MiniModeSettings, look::ThemeChoice};

const FILE: &str = "ui.json";
const DEBOUNCE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[expect(clippy::struct_excessive_bools, reason = "independent settings")]
pub(crate) struct UiPrefs {
    pub mini: MiniModeSettings,
    /// The library shows as a list rather than a grid.
    pub compact: bool,
    /// Interface zoom in ten-percent steps from actual size.
    pub zoom_step: i32,
    /// Main window size in desktop points, independent of interface zoom.
    pub window: Option<(u32, u32)>,
    pub workspace: Option<crate::main_window::workspace::Workspace>,
    /// Index of the Settings page shown last.
    pub settings_page: u32,
    /// The user has been told that closing the window keeps Haul in the tray.
    pub told_tray: bool,
    pub theme: ThemeChoice,
    /// A language code from Settings; `None` follows the system.
    pub language: Option<String>,
    /// The user turned automatic updates off.
    pub manual_updates: bool,
    /// The user turned desktop notifications off.
    pub quiet: bool,
    /// Offer download links copied to the clipboard.
    pub watch_clipboard: bool,
    /// File types offered from the clipboard, as typed; `None` is the default list.
    pub clipboard_types: Option<String>,
    /// Items finished before this unix time aren't new; 0 until the first start.
    pub seen_before: u64,
    /// Items finished later that were looked at anyway.
    pub seen: Vec<u64>,
}

/// The loaded settings plus where they go back to; `path` is `None` for in-memory only.
pub(crate) struct Prefs {
    path: Option<PathBuf>,
    value: RefCell<UiPrefs>,
    timer: Timer,
}

impl std::fmt::Debug for Prefs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prefs").field("path", &self.path).finish_non_exhaustive()
    }
}

impl Prefs {
    pub(crate) fn load(path: Option<PathBuf>) -> Rc<Self> {
        let value = path.as_deref().map_or_default(read);
        Rc::new(Self { path, value: RefCell::new(value), timer: Timer::default() })
    }

    pub(crate) fn get(&self) -> UiPrefs {
        self.value.borrow().clone()
    }

    /// Changes the settings and saves them shortly after, if anything changed.
    pub(crate) fn update(self: &Rc<Self>, f: impl FnOnce(&mut UiPrefs)) {
        let mut value = self.value.borrow_mut();
        let before = value.clone();
        f(&mut value);
        if *value == before || self.path.is_none() {
            return;
        }
        drop(value);
        let weak: Weak<Self> = Rc::downgrade(self);
        self.timer.start(TimerMode::SingleShot, DEBOUNCE, move || {
            if let Some(prefs) = weak.upgrade() {
                prefs.flush();
            }
        });
    }

    /// Writes now instead of waiting for the debounce.
    pub(crate) fn flush(&self) {
        self.timer.stop();
        let Some(path) = &self.path else { return };
        if let Err(e) = write(path, &self.value.borrow()) {
            tracing::warn!(path = %path.display(), error = %e, "could not save UI settings");
        }
    }
}

/// Isolated copies keep preferences beside the store. Installed copies use the platform config directory.
pub(crate) fn default_path() -> Option<PathBuf> {
    if let Some(home) = haul_platform::paths::Paths::isolated_home() {
        return Some(home.join(FILE));
    }
    directories::ProjectDirs::from("", "", "Haul").map(|d| d.config_dir().join(FILE))
}

fn read(path: &Path) -> UiPrefs {
    let Ok(text) = std::fs::read_to_string(path) else { return UiPrefs::default() };
    serde_json::from_str(&text).unwrap_or_else(|e| {
        tracing::warn!(path = %path.display(), error = %e, "ignoring unreadable UI settings");
        UiPrefs::default()
    })
}

fn write(path: &Path, value: &UiPrefs) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Floating, PauseUntil};

    #[test]
    fn round_trips_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(FILE);
        let prefs = Prefs::load(Some(path.clone()));
        assert_eq!(prefs.get(), UiPrefs::default());
        prefs.update(|p| {
            p.compact = true;
            p.window = Some((1200, 800));
            p.mini.floating = Floating::Pill;
            p.mini.until = vec![PauseUntil::AcPower];
            p.theme = ThemeChoice::Light;
            p.language = Some("de".into());
            p.manual_updates = true;
            p.quiet = true;
            p.watch_clipboard = true;
            p.clipboard_types = Some("iso zip".into());
        });
        prefs.flush();
        let again = Prefs::load(Some(path));
        assert_eq!(again.get(), prefs.get());
        assert!(again.get().compact);
    }

    #[test]
    fn corrupt_or_partial_files_fall_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(Prefs::load(Some(path.clone())).get(), UiPrefs::default());
        std::fs::write(&path, r#"{"compact": true, "mini": {"floating": "strip"}, "theme": "dark"}"#)
            .unwrap();
        let p = Prefs::load(Some(path)).get();
        assert!(p.compact);
        assert_eq!(p.theme, ThemeChoice::Dark);
        assert_eq!(p.language, None);
        assert_eq!(p.mini.floating, Floating::Strip);
        assert_eq!(p.mini.until, MiniModeSettings::default().until);
    }

    #[test]
    fn in_memory_never_writes() {
        let prefs = Prefs::load(None);
        prefs.update(|p| p.compact = true);
        prefs.flush();
        assert!(prefs.get().compact);
    }
}
