//! Native OS desktop integration for Haul behind one safe, cross-platform API.
//!
//! - **macOS** (`macos.rs`): the menu bar and Dock menu the app describes ([`MenuBar`]), Dock
//!   reopen, `application:openURLs:` for `magnet:` links and `.torrent` files, the Dock badge and
//!   progress bar, quitting from the Dock or the system the way the app's Quit does, the "Download
//!   with Haul" service, window light/dark appearance, Finder reveal, and handing files to another
//!   app's service (Zynk).
//! - **Windows** (`windows.rs`): explicit `AppUserModelID`, taskbar progress (`ITaskbarList3`),
//!   dark/light window titlebar (`DwmSetWindowAttribute`), Explorer `/select,` reveal, and
//!   foreground handoff for Zynk.
//! - **Linux** (`linux.rs`): `org.freedesktop.FileManager1.ShowItems` for file reveal,
//!   `com.canonical.Unity.LauncherEntry` dock progress/count, and `AppImage` environment scrubbing.

#[cfg(all(unix, not(target_os = "macos")))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::{
    drag_files, install_link_drops, notifications, prepare_application, set_application_appearance,
    set_title_bar_color,
};
mod menu;
#[cfg(windows)]
mod windows;

use std::{
    fmt, io,
    path::{Path, PathBuf},
    process::Command,
};

pub use menu::{Edit, Menu, MenuBar, MenuCommand, MenuEntry, MenuRole, MenuState, Shortcut, Standard};
use raw_window_handle::RawWindowHandle;

/// Theme mode synchronized to native window chrome (titlebar, menus).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowAppearance {
    System,
    Dark,
    Light,
}

/// Progress state shown on the Windows taskbar, macOS Dock, or Linux launcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarState {
    None,
    Normal,
    Paused,
    Error,
    Indeterminate,
}

/// Aggregate download progress mirrored into the OS shell.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Progress {
    pub state: TaskbarState,
    /// Progress fraction in `0.0..=1.0`.
    pub fraction: f64,
    /// Number of currently active downloads (shown as a badge when > 0).
    pub active_count: u32,
}

impl Default for Progress {
    fn default() -> Self {
        Self { state: TaskbarState::None, fraction: 0.0, active_count: 0 }
    }
}

/// Callbacks wired into the macOS application delegate, menu bar and Services.
pub struct AppHandlers {
    /// URLs (e.g. `magnet:`) or local paths (e.g. `.torrent` files) opened by the OS.
    pub on_open_urls: Box<dyn Fn(Vec<String>)>,
    /// Dock icon clicked while no window is visible.
    pub on_reopen: Box<dyn Fn()>,
    /// A menu bar or Dock menu command chosen. Quit also comes from the Dock's Quit and from
    /// other apps asking Haul to quit.
    pub on_command: Box<dyn Fn(MenuCommand)>,
    /// Lets the library handle Edit commands while the user is working with files.
    pub on_library_edit: Box<dyn Fn(Edit) -> bool>,
    /// How a command's item looks now; asked as its menu opens.
    pub menu_state: Box<dyn Fn(MenuCommand) -> MenuState>,
    /// "Download with Haul" from another app's Services menu: the text or link chosen there.
    pub on_service: Box<dyn Fn(String)>,
    /// The system is logging out, restarting or shutting down: save what's quick to save, the
    /// process ends when this returns.
    pub on_terminate: Box<dyn Fn()>,
}

impl fmt::Debug for AppHandlers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppHandlers").finish_non_exhaustive()
    }
}

/// Reveals `path` in the system file manager, selecting the file itself where the OS supports it.
/// For directories, opens the directory directly.
pub fn reveal_in_folder(path: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        macos::reveal_in_folder(path)
    }
    #[cfg(windows)]
    {
        windows::reveal_in_folder(path)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        linux::reveal_in_folder(path)
    }
}

/// Windows: sets the process `AppUserModelID` so taskbar pinning, jump lists, and toast
/// notifications group under one identity. Call once at startup before showing any window.
pub fn set_app_user_model_id(id: &str) {
    #[cfg(windows)]
    windows::set_app_user_model_id(id);
    #[cfg(not(windows))]
    let _ = id;
}

/// Synchronizes native window chrome (macOS `NSWindow` appearance, Windows DWM dark titlebar)
/// with Haul's active appearance choice.
pub fn sync_window_appearance(handle: RawWindowHandle, appearance: WindowAppearance) {
    #[cfg(target_os = "macos")]
    macos::sync_window_appearance(handle, appearance);
    #[cfg(windows)]
    windows::sync_window_appearance(handle, appearance);
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = (handle, appearance);
}

/// Keeps a window of a background run (screenshots, automation) off the user's screen. Only
/// macOS needs it: elsewhere a window placed outside the desktop stays there.
pub fn conceal_window(handle: RawWindowHandle) {
    #[cfg(target_os = "macos")]
    macos::conceal_window(handle);
    #[cfg(not(target_os = "macos"))]
    let _ = handle;
}

/// Updates the OS taskbar/Dock/launcher progress bar and active download badge.
pub fn set_progress(handle: Option<RawWindowHandle>, progress: Progress) {
    #[cfg(target_os = "macos")]
    {
        let _ = handle;
        macos::set_progress(progress);
    }
    #[cfg(windows)]
    {
        if let Some(handle) = handle {
            windows::set_progress(handle, progress);
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = handle;
        linux::set_progress(progress);
    }
}

/// macOS: installs `menus` as the menu bar and Dock menu, and the application delegate's handlers
/// (open URLs, Dock reopen, quitting, the "Download with Haul" service). Call on the main thread
/// after the windowing loop is initialized; calling it again replaces the menus.
pub fn install_macos_desktop(menus: MenuBar, handlers: AppHandlers) {
    #[cfg(target_os = "macos")]
    macos::install_desktop(menus, handlers);
    #[cfg(not(target_os = "macos"))]
    let _ = (menus, handlers);
}

/// macOS: checks whether an app with `bundle_id` is running (`Some(true)` once finished launching,
/// `Some(false)` while starting, `None` when not running).
#[cfg(target_os = "macos")]
pub fn macos_app_running(bundle_id: &str) -> Option<bool> {
    macos::app_running(bundle_id)
}

/// macOS: asks Launch Services for the `.app` bundle path of `bundle_id`.
#[cfg(target_os = "macos")]
pub fn macos_app_for_bundle_id(bundle_id: &str) -> Option<PathBuf> {
    macos::app_for_bundle_id(bundle_id)
}

/// macOS: runs the named Service (`NSServices`) with `paths` (files or directories) on a
/// dedicated pasteboard so sandboxed receivers like Zynk gain read access.
#[cfg(target_os = "macos")]
pub fn macos_perform_service(service_name: &str, paths: &[PathBuf]) -> io::Result<()> {
    let resolved = resolve_existing(paths)?;
    macos::perform_service(service_name, &resolved)
}

/// Windows: grants the next launched/notified application permission to take foreground focus.
#[cfg(windows)]
pub fn windows_allow_foreground_handoff() {
    windows::allow_foreground_handoff();
}

/// Windows: returns the current OS build number (e.g. `19041` for Windows 10 2004), if readable.
#[cfg(windows)]
pub fn windows_build() -> Option<u32> {
    windows::windows_build()
}

/// Scrubs packaging environment variables (such as Linux `AppImage` `LD_LIBRARY_PATH`, `APPIMAGE`,
/// `APPDIR`) before spawning an external app like Zynk.
pub fn scrub_child_env(cmd: &mut Command) {
    #[cfg(all(unix, not(target_os = "macos")))]
    linux::scrub_child_env(cmd);
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    let _ = cmd;
}

/// Validates that `paths` is non-empty, resolves each to an absolute path, and confirms each exists
/// (files and directories are both accepted).
pub fn resolve_existing(paths: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    if paths.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "no paths given"));
    }
    paths
        .iter()
        .map(|p| {
            let abs = std::path::absolute(p)?;
            if abs.exists() {
                Ok(abs)
            } else {
                Err(io::Error::new(io::ErrorKind::NotFound, abs.display().to_string()))
            }
        })
        .collect()
}

/// Returns the containing directory of a file, or `path` itself if it is already a directory.
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn folder_of(path: &Path) -> &Path {
    if path.is_dir() { path } else { path.parent().unwrap_or(path) }
}

/// Converts a list of macOS URL tuples `(is_file_url, file_path, absolute_string)` into Haul
/// inputs (local file paths for `file://`, URL strings for `magnet:` / `http(s):` / etc.).
#[cfg(any(target_os = "macos", test))]
pub(crate) fn collect_open_inputs(
    items: impl IntoIterator<Item = (bool, Option<String>, Option<String>)>,
) -> Vec<String> {
    items
        .into_iter()
        .filter_map(
            |(is_file, path, abs)| {
                if is_file { path.filter(|p| !p.is_empty()) } else { abs.filter(|u| !u.is_empty()) }
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_files_and_magnet_links() {
        let out = collect_open_inputs([
            (true, Some("/tmp/ubuntu.torrent".into()), Some("file:///tmp/ubuntu.torrent".into())),
            (false, None, Some("magnet:?xt=urn:btih:abc".into())),
            (true, Some(String::new()), Some("file://".into())),
            (false, None, None),
        ]);
        assert_eq!(out, vec!["/tmp/ubuntu.torrent", "magnet:?xt=urn:btih:abc"]);
    }

    #[test]
    fn resolve_existing_accepts_files_and_dirs() {
        let dir = std::env::temp_dir();
        let resolved = resolve_existing(std::slice::from_ref(&dir)).unwrap();
        assert_eq!(resolved.len(), 1);
        assert!(resolved[0].is_absolute());
        assert!(resolve_existing(&[]).is_err());
    }
}
