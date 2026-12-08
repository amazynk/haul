//! Zynk integration for Haul:
//!
//! 1. **Desktop app handoff** ([`hand_over`]): "Send with Zynk…" gives downloaded files or folders
//!    to Zynk's contact/device picker; "Share link with Zynk…" opens Zynk's web-share form.
//!    - macOS: `"Send with Zynk"` / `"Share Link with Zynk"` Services (works with sandboxed Zynk).
//!    - Windows: `\\.\pipe\ZynkShare` / `\\.\pipe\ZynkWebShare` pipes, `Zynk.exe --share`/`--web-share`,
//!      or Microsoft Store package `GlobalZoneLimited.Zynk`.
//!    - Linux: `zynk --share` / `zynk --web-share` with Wayland `XDG_ACTIVATION_TOKEN`.
//! 2. **CLI automation** ([`cli_send`], [`cli_web_share`]): unattended post-download sending or
//!    web-share creation via the `zynk` CLI/daemon (works on desktop and `haul --headless`).
//! 3. **Zynk web-share link resolution** ([`resolve_share_url`]): rewrites `https://zynk.it/s/<id>`
//!    links to direct download endpoints (`https://zynk.it/d/<id>`) so pasting any Zynk share link
//!    into Haul downloads the actual file(s) instead of the HTML page.

#![forbid(unsafe_code)]

#[cfg(not(target_os = "macos"))]
use std::time::{Duration, Instant};
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use url::Url;

/// What downloaded files/folders are handed to the Zynk desktop app for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Send to a contact or one of the user's devices, picked in Zynk.
    Send,
    /// Create a web share link in Zynk's web-share form.
    Share,
}

/// Why the Zynk desktop app cannot accept files right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    /// Zynk is not installed in any known location.
    NotFound,
    /// Windows before 10 version 2004, where Zynk cannot accept send handoffs.
    #[cfg(windows)]
    OldWindows,
}

/// Environment variable overriding the Zynk desktop app path (`Zynk.app`, `Zynk.exe`, or binary).
pub const APP_ENV: &str = "HAUL_ZYNK_APP";
/// Environment variable overriding the `zynk` CLI binary path.
pub const CLI_ENV: &str = "HAUL_ZYNK_CLI";

/// Platform download page for Zynk when it isn't installed yet.
#[cfg(target_os = "macos")]
pub const DOWNLOAD_URL: &str = "https://apps.apple.com/app/id1665078215";
#[cfg(windows)]
pub const DOWNLOAD_URL: &str = "https://apps.microsoft.com/store/detail/zynk/9PP9CNT87P3F";
#[cfg(not(any(target_os = "macos", windows)))]
pub const DOWNLOAD_URL: &str = "https://zynk.it/download/";

/// Zynk homepage.
pub const HOMEPAGE_URL: &str = "https://zynk.it/";

/// Rewrites a public Zynk web-share page link (`https://zynk.it/s/<id>` or `/s/<id>/g`) to its
/// direct download endpoint (`https://zynk.it/d/<id>`), preserving query parameters such as
/// `?i=0&p=...` and stripping fragments. Returns `None` for any non-Zynk-share URL.
pub fn resolve_share_url(raw: &str) -> Option<String> {
    let mut url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if host != "zynk.it" && host != "www.zynk.it" {
        return None;
    }
    let path = url.path().to_owned();
    let rest = path.strip_prefix("/s/")?;
    let trimmed = rest.trim_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    // Strip the optional gallery suffix (`/s/<id>/g` -> `/d/<id>`).
    let id_part = trimmed.strip_suffix("/g").unwrap_or(trimmed);
    if id_part.is_empty() || id_part.contains('/') {
        return None;
    }
    url.set_path(&format!("/d/{id_part}"));
    url.set_fragment(None);
    Some(url.into())
}

/// Checks whether the Zynk desktop app is available to receive files for `mode`.
pub fn available(mode: Mode) -> Result<(), Unavailable> {
    #[cfg(target_os = "macos")]
    {
        let _ = mode;
        let found = macos::app_path().is_some() || haul_native::macos_app_running(macos::BUNDLE_ID).is_some();
        found.then_some(()).ok_or(Unavailable::NotFound)
    }
    #[cfg(windows)]
    {
        if windows::app_exe().is_none() && windows::package_family().is_none() {
            return Err(Unavailable::NotFound);
        }
        if mode == Mode::Send && !windows::takes_sends() {
            return Err(Unavailable::OldWindows);
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = mode;
        linux::app_exe().map(|_| ()).ok_or(Unavailable::NotFound)
    }
}

/// Whether Zynk is already running (or starts immediately without a wait), so callers know whether
/// to show an "Opening Zynk…" notice while handing files over.
pub fn running() -> bool {
    #[cfg(target_os = "macos")]
    {
        haul_native::macos_app_running(macos::BUNDLE_ID) == Some(true)
    }
    #[cfg(windows)]
    {
        windows::takes_files_at_once()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        true
    }
}

/// Hands existing local files or folders to the Zynk desktop app for `mode`.
/// `activation` is a Wayland `XDG_ACTIVATION_TOKEN` (Linux only; ignored elsewhere).
/// Blocks while starting Zynk if needed — call off the UI thread.
pub fn hand_over(mode: Mode, paths: &[PathBuf], activation: Option<&str>) -> io::Result<()> {
    let resolved = haul_native::resolve_existing(paths)?;
    #[cfg(any(target_os = "macos", windows))]
    let _ = activation;
    #[cfg(target_os = "macos")]
    {
        macos::hand_over(mode, &resolved)
    }
    #[cfg(windows)]
    {
        windows::hand_over(mode, &resolved)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        linux::hand_over(mode, &resolved, activation)
    }
}

/// Locates the `zynk` CLI executable for unattended sending and web-share creation.
pub fn find_cli() -> Option<PathBuf> {
    if let Some(p) = env_path(CLI_ENV) {
        return p.is_file().then_some(p);
    }
    let exe_name = if cfg!(windows) { "zynk.exe" } else { "zynk" };
    if let Some(path) = std::env::var_os("PATH")
        && let Some(found) = std::env::split_paths(&path)
            .map(|d| d.join(exe_name))
            .find(|p| p.is_file() && !is_gui_bundle_binary(p))
    {
        return Some(found);
    }
    let mut candidates = Vec::new();
    if let Some(home) = std::env::home_dir() {
        candidates.push(home.join(".local/bin").join(exe_name));
        candidates.push(home.join(".cargo/bin").join(exe_name));
    }
    #[cfg(target_os = "macos")]
    {
        candidates.push(PathBuf::from("/opt/homebrew/bin/zynk"));
        candidates.push(PathBuf::from("/usr/local/bin/zynk"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Sends `path` (file or folder) to `target` (a Zynk contact or device name) via the `zynk` CLI.
/// Runs the executable directly without a shell.
pub fn cli_send(target: &str, path: &Path) -> io::Result<String> {
    let target = target.trim();
    if target.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Zynk recipient cannot be empty"));
    }
    let cli = find_cli()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Zynk CLI (`zynk`) was not found"))?;
    let abs = std::path::absolute(path)?;
    if !abs.exists() {
        return Err(io::Error::new(io::ErrorKind::NotFound, abs.display().to_string()));
    }
    let mut cmd = Command::new(&cli);
    haul_native::scrub_child_env(&mut cmd);
    let out = cmd.arg("send").arg(target).arg(&abs).stdin(Stdio::null()).output()?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let msg = if err.is_empty() { format!("zynk send exited with {}", out.status) } else { err };
        Err(io::Error::other(msg))
    }
}

/// Creates a Zynk web-share link for `path` via the `zynk` CLI, returning the created share URL
/// if Zynk printed one.
pub fn cli_web_share(path: &Path) -> io::Result<Option<String>> {
    let cli = find_cli()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Zynk CLI (`zynk`) was not found"))?;
    let abs = std::path::absolute(path)?;
    if !abs.exists() {
        return Err(io::Error::new(io::ErrorKind::NotFound, abs.display().to_string()));
    }
    let mut cmd = Command::new(&cli);
    haul_native::scrub_child_env(&mut cmd);
    let out = cmd.args(["web-share", "create"]).arg(&abs).stdin(Stdio::null()).output()?;
    if out.status.success() {
        let text = String::from_utf8_lossy(&out.stdout);
        Ok(extract_share_link(&text))
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let msg = if err.is_empty() { format!("zynk web-share exited with {}", out.status) } else { err };
        Err(io::Error::other(msg))
    }
}

/// Extracts the first `https://zynk.it/s/...` URL from Zynk CLI output.
pub fn extract_share_link(output: &str) -> Option<String> {
    for token in output.split_whitespace() {
        let cleaned =
            token.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | ',' | '.'));
        if let Ok(url) = Url::parse(cleaned)
            && matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some_and(|h| h.eq_ignore_ascii_case("zynk.it"))
            && url.path().starts_with("/s/")
        {
            return Some(url.into());
        }
    }
    None
}

fn is_gui_bundle_binary(path: &Path) -> bool {
    path.parent().is_some_and(|dir| dir.join("lib").join("libflutter_linux_gtk.so").is_file())
}

fn env_path(var: &str) -> Option<PathBuf> {
    let val: OsString = std::env::var_os(var)?;
    (!val.is_empty()).then(|| PathBuf::from(val))
}

#[cfg(not(target_os = "macos"))]
fn command_flag(mode: Mode) -> &'static str {
    match mode {
        Mode::Send => "--share",
        Mode::Share => "--web-share",
    }
}

#[cfg(not(target_os = "macos"))]
const EARLY_EXIT: Duration = Duration::from_millis(1500);

#[cfg(not(target_os = "macos"))]
fn launch(exe: &Path, mode: Mode, files: &[PathBuf], activation: Option<&str>) -> io::Result<()> {
    let mut command = Command::new(exe);
    haul_native::scrub_child_env(&mut command);
    command
        .arg(command_flag(mode))
        .args(files)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for var in ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"] {
        match activation {
            Some(token) => command.env(var, token),
            None => command.env_remove(var),
        };
    }
    let mut child = command.spawn()?;
    let start = Instant::now();
    while start.elapsed() < EARLY_EXIT {
        if let Some(status) = child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(io::Error::other(format!("Zynk ended as it started ({status})")))
            };
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::Builder::new().name("haul-zynk-reap".into()).spawn(move || {
        let _ = child.wait();
    })?;
    Ok(())
}

#[cfg(target_os = "macos")]
mod macos {
    use std::{
        io,
        path::PathBuf,
        process::{Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    use super::{APP_ENV, Mode, env_path};

    pub(super) const BUNDLE_ID: &str = "it.zynk";
    const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
    const SETTLE: Duration = Duration::from_secs(2);
    const POLL_INTERVAL: Duration = Duration::from_millis(50);
    const PBS: &str = "/System/Library/CoreServices/pbs";

    fn service(mode: Mode) -> &'static str {
        match mode {
            Mode::Send => "Send with Zynk",
            Mode::Share => "Share Link with Zynk",
        }
    }

    pub(super) fn hand_over(mode: Mode, files: &[PathBuf]) -> io::Result<()> {
        let running = haul_native::macos_app_running(BUNDLE_ID);
        if running.is_none() {
            let app =
                app_path().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Zynk is not installed"))?;
            let status = Command::new("/usr/bin/open").arg("-a").arg(&app).stdin(Stdio::null()).status()?;
            if !status.success() {
                return Err(io::Error::other("could not open Zynk"));
            }
        }
        if running != Some(true) {
            let start = Instant::now();
            while haul_native::macos_app_running(BUNDLE_ID) != Some(true) {
                if start.elapsed() > LAUNCH_TIMEOUT {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "Zynk did not start"));
                }
                thread::sleep(POLL_INTERVAL);
            }
            thread::sleep(SETTLE);
        }
        let name = service(mode);
        if haul_native::macos_perform_service(name, files).is_ok() {
            return Ok(());
        }
        let _ = Command::new(PBS).arg("-update").stdin(Stdio::null()).status();
        haul_native::macos_perform_service(name, files).map_err(|_| {
            io::Error::other(format!("this Zynk has no \u{201c}{name}\u{201d} service; update Zynk"))
        })
    }

    pub(super) fn app_path() -> Option<PathBuf> {
        if let Some(app) = env_path(APP_ENV) {
            return app.exists().then_some(app);
        }
        let home = std::env::home_dir().map(|h| h.join("Applications"));
        [Some(PathBuf::from("/Applications")), home]
            .into_iter()
            .flatten()
            .map(|dir| dir.join("Zynk.app"))
            .find(|app| app.exists())
            .or_else(|| haul_native::macos_app_for_bundle_id(BUNDLE_ID))
    }
}

#[cfg(windows)]
mod windows {
    use std::{
        fs::File,
        io::{self, Write},
        os::windows::ffi::OsStrExt,
        path::PathBuf,
        process::{Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    use super::{APP_ENV, Mode, env_path, launch};

    const PACKAGE_NAME: &str = "GlobalZoneLimited.Zynk";
    const PACKAGE_APP_ID: &str = "zynk";
    const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
    const WEB_SHARE_GRACE: Duration = Duration::from_secs(3);
    const POLL_INTERVAL: Duration = Duration::from_millis(100);
    const SEND_PIPE: &str = r"\\.\pipe\ZynkShare";
    const WEB_SHARE_PIPE: &str = r"\\.\pipe\ZynkWebShare";
    const PIPE_GAP: Duration = Duration::from_millis(250);

    pub(super) fn hand_over(mode: Mode, files: &[PathBuf]) -> io::Result<()> {
        haul_native::windows_allow_foreground_handoff();
        let name = match mode {
            Mode::Send => SEND_PIPE,
            Mode::Share => WEB_SHARE_PIPE,
        };
        let pipe = match open_pipe(name) {
            Ok(pipe) => pipe,
            Err(err)
                if mode == Mode::Share && err.kind() == io::ErrorKind::NotFound && pipe_there(SEND_PIPE) =>
            {
                thread::sleep(PIPE_GAP);
                match open_pipe(name) {
                    Ok(pipe) => pipe,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        return Err(io::Error::other("this Zynk cannot make web links; update Zynk"));
                    }
                    Err(_) => return launch_app(mode, files),
                }
            }
            Err(_) => return launch_app(mode, files),
        };
        write_paths(pipe, files)
    }

    fn write_paths(mut pipe: File, files: &[PathBuf]) -> io::Result<()> {
        pipe.write_all(&utf16_message(files))?;
        pipe.flush()
    }

    pub(super) fn takes_files_at_once() -> bool {
        app_exe().is_some() || pipe_there(SEND_PIPE) || pipe_there(WEB_SHARE_PIPE)
    }

    pub(super) fn takes_sends() -> bool {
        haul_native::windows_build().is_none_or(|build| build >= 19041)
    }

    fn open_pipe(name: &str) -> io::Result<File> {
        std::fs::OpenOptions::new().write(true).open(name)
    }

    fn pipe_there(name: &str) -> bool {
        !matches!(open_pipe(name), Err(err) if err.kind() == io::ErrorKind::NotFound)
    }

    fn launch_app(mode: Mode, files: &[PathBuf]) -> io::Result<()> {
        if let Some(exe) = app_exe() {
            return launch(&exe, mode, files, None);
        }
        let family = package_family()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Zynk is not installed"))?;
        Command::new("explorer.exe")
            .arg(format!(r"shell:AppsFolder\{family}!{PACKAGE_APP_ID}"))
            .stdin(Stdio::null())
            .status()?;
        write_paths(wait_for_pipe(mode)?, files)
    }

    fn wait_for_pipe(mode: Mode) -> io::Result<File> {
        let name = match mode {
            Mode::Send => SEND_PIPE,
            Mode::Share => WEB_SHARE_PIPE,
        };
        let start = Instant::now();
        let mut send_pipe_since = None;
        loop {
            if let Ok(pipe) = open_pipe(name) {
                return Ok(pipe);
            }
            if mode == Mode::Share && pipe_there(SEND_PIPE) {
                let since = *send_pipe_since.get_or_insert_with(Instant::now);
                if since.elapsed() > WEB_SHARE_GRACE {
                    return Err(io::Error::other("this Zynk cannot make web links; update Zynk"));
                }
            }
            if start.elapsed() > LAUNCH_TIMEOUT {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "Zynk did not start"));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    pub(super) fn package_family() -> Option<String> {
        let packages = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Packages");
        let prefix = format!("{PACKAGE_NAME}_");
        std::fs::read_dir(packages)
            .ok()?
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().into_string().ok())
            .find(|name| name.starts_with(&prefix))
    }

    fn utf16_message(files: &[PathBuf]) -> Vec<u8> {
        let mut message = Vec::new();
        for file in files {
            for unit in file.as_os_str().encode_wide().chain(std::iter::once(0u16)) {
                message.extend_from_slice(&unit.to_le_bytes());
            }
        }
        message
    }

    pub(super) fn app_exe() -> Option<PathBuf> {
        if let Some(exe) = env_path(APP_ENV) {
            return exe.is_file().then_some(exe);
        }
        let mut candidates = Vec::new();
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            candidates.push(PathBuf::from(local).join("Programs").join("Zynk"));
        }
        for var in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(dir) = std::env::var_os(var) {
                let dir = PathBuf::from(dir);
                candidates.push(dir.join("Global Zone Limited").join("Zynk"));
                candidates.push(dir.join("Zynk"));
            }
        }
        candidates.into_iter().map(|dir| dir.join("Zynk.exe")).find(|p| p.is_file())
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod linux {
    use std::{
        io,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
    };

    use super::{APP_ENV, Mode, env_path, is_gui_bundle_binary, launch};

    pub(super) fn hand_over(mode: Mode, files: &[PathBuf], activation: Option<&str>) -> io::Result<()> {
        let exe =
            app_exe().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Zynk is not installed"))?;
        launch(&exe, mode, files, activation)
    }

    pub(super) fn app_exe() -> Option<PathBuf> {
        if let Some(exe) = env_path(APP_ENV) {
            return exe.is_file().then_some(exe);
        }
        let on_path = std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join("zynk"))
                .find(|exe| exe.is_file() && is_gui_bundle_binary(exe))
        });
        if let Some(exe) = on_path {
            return Some(exe);
        }
        let home = std::env::home_dir();
        let in_folders = home.as_ref().and_then(|home| {
            [home.join("Applications"), home.join(".local/bin"), home.join("AppImages")]
                .iter()
                .find_map(|dir| app_image_in(dir))
        });
        in_folders.or_else(|| desktop_entry_exe(home.as_deref()))
    }

    fn app_image_in(dir: &Path) -> Option<PathBuf> {
        let mut matches: Vec<PathBuf> = std::fs::read_dir(dir)
            .ok()?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| is_app_image(p) && is_executable(p))
            .collect();
        matches.sort();
        matches.pop()
    }

    fn is_app_image(path: &Path) -> bool {
        path.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
            let lower = name.to_ascii_lowercase();
            lower.starts_with("zynk") && lower.ends_with(".appimage")
        })
    }

    fn is_executable(path: &Path) -> bool {
        path.metadata().is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
    }

    fn desktop_entry_exe(home: Option<&Path>) -> Option<PathBuf> {
        let data = env_path("XDG_DATA_HOME").or_else(|| Some(home?.join(".local/share")))?;
        let entry = std::fs::read_to_string(data.join("applications/it.zynk.desktop")).ok()?;
        let exec = entry
            .lines()
            .map(str::trim)
            .skip_while(|line| *line != "[Desktop Entry]")
            .skip(1)
            .take_while(|line| !line.starts_with('['))
            .find_map(|line| {
                let (k, v) = line.split_once('=')?;
                (k.trim_end() == "Exec").then(|| v.trim_start())
            })?;
        let exe = super::exec_program(exec)?;
        let in_mount =
            exe.components().any(|c| c.as_os_str().to_str().is_some_and(|s| s.starts_with(".mount_")));
        (is_executable(&exe) && !in_mount && (is_app_image(&exe) || is_gui_bundle_binary(&exe)))
            .then_some(exe)
    }
}

/// Extracts the executable path from a freedesktop `.desktop` `Exec=` value, handling Desktop
/// Entry escapes (`\s`, `\\`, etc.) and double-quoted paths containing spaces.
#[cfg(any(not(any(target_os = "macos", windows)), test))]
fn exec_program(exec: &str) -> Option<PathBuf> {
    let mut unescaped = String::with_capacity(exec.len());
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            unescaped.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => unescaped.push(' '),
            Some('n') => unescaped.push('\n'),
            Some('t') => unescaped.push('\t'),
            Some('r') => unescaped.push('\r'),
            Some('\\') | None => unescaped.push('\\'),
            Some(other) => unescaped.extend(['\\', other]),
        }
    }
    let trimmed = unescaped.trim_start();
    let mut program = String::new();
    if let Some(quoted) = trimmed.strip_prefix('"') {
        let mut chars = quoted.chars();
        loop {
            match chars.next()? {
                '"' => break,
                '\\' => match chars.next()? {
                    c @ ('"' | '`' | '$' | '\\') => program.push(c),
                    c => program.extend(['\\', c]),
                },
                c => program.push(c),
            }
        }
    } else {
        program.extend(trimmed.chars().take_while(|c| !c.is_whitespace()));
    }
    let program = program.replace("%%", "%");
    (!program.is_empty()).then(|| PathBuf::from(program))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_desktop_exec_paths_with_spaces() {
        assert_eq!(
            exec_program(r#""/home/user/My Apps/Zynk.AppImage" %U"#),
            Some(PathBuf::from("/home/user/My Apps/Zynk.AppImage"))
        );
        assert_eq!(
            exec_program(r"/home/user/My\sApps/Zynk.AppImage --share %F"),
            Some(PathBuf::from("/home/user/My"))
        );
        assert_eq!(
            exec_program(r#""/home/user/My\sApps/Zynk.AppImage" %U"#),
            Some(PathBuf::from("/home/user/My Apps/Zynk.AppImage"))
        );
        assert_eq!(exec_program(r#""/unterminated"#), None);
    }

    #[test]
    fn resolves_zynk_share_urls() {
        assert_eq!(
            resolve_share_url("https://zynk.it/s/Ab3dE7fG9hK2"),
            Some("https://zynk.it/d/Ab3dE7fG9hK2".into())
        );
        assert_eq!(
            resolve_share_url("https://www.zynk.it/s/Ab3dE7fG9hK2/g?i=0&p=docs%2Fmanual.pdf#preview"),
            Some("https://www.zynk.it/d/Ab3dE7fG9hK2?i=0&p=docs%2Fmanual.pdf".into())
        );
        assert_eq!(resolve_share_url("https://zynk.it/d/Ab3dE7fG9hK2"), None);
        assert_eq!(resolve_share_url("https://zynk.it/s/"), None);
        assert_eq!(resolve_share_url("https://example.com/s/Ab3dE7fG9hK2"), None);
    }

    #[test]
    fn extracts_share_link_from_cli_output() {
        assert_eq!(
            extract_share_link("Web share ready: https://zynk.it/s/Ab3dE7fG9hK2.\n"),
            Some("https://zynk.it/s/Ab3dE7fG9hK2".into())
        );
        assert_eq!(extract_share_link("nothing here"), None);
    }
}
