//! Opens a stream URL in a video player.

use std::{
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// Players that take a URL argument, tried in order before the desktop's default handler
/// (which for an `http` URL is usually the browser).
#[cfg(target_os = "linux")]
const KNOWN: &[&str] = &["mpv", "vlc", "celluloid", "totem", "haruna", "smplayer", "mplayer"];
#[cfg(target_os = "macos")]
const KNOWN: &[&str] = &["mpv", "iina", "vlc"];
#[cfg(windows)]
const KNOWN: &[&str] = &["mpv.exe", "vlc.exe"];
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
const KNOWN: &[&str] = &["mpv", "vlc"];

/// The program that will play `url`: `chosen` if given, else a known player on PATH.
pub fn find(chosen: Option<&Path>, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    find_in(chosen, path, &extra_dirs())
}

fn find_in(chosen: Option<&Path>, path: Option<&std::ffi::OsStr>, extra: &[PathBuf]) -> Option<PathBuf> {
    if let Some(chosen) = chosen {
        return Some(chosen.to_owned());
    }
    let dirs: Vec<PathBuf> = path.map_or_default(|p| std::env::split_paths(p).collect());
    KNOWN.iter().find_map(|name| dirs.iter().chain(extra).map(|d| d.join(name)).find(|p| p.is_file()))
}

#[cfg(windows)]
fn extra_dirs() -> Vec<PathBuf> {
    ["ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|p| PathBuf::from(p).join("VideoLAN").join("VLC"))
        .collect()
}

#[cfg(target_os = "macos")]
fn extra_dirs() -> Vec<PathBuf> {
    ["/Applications/VLC.app/Contents/MacOS", "/Applications/IINA.app/Contents/MacOS"]
        .into_iter()
        .map(PathBuf::from)
        .collect()
}

#[cfg(not(any(windows, target_os = "macos")))]
fn extra_dirs() -> Vec<PathBuf> {
    Vec::new()
}

/// Starts a player on `url` and leaves it running.
pub fn open(url: &str, chosen: Option<&Path>) -> io::Result<()> {
    let mut command = match find(chosen, std::env::var_os("PATH").as_deref()) {
        Some(player) => {
            let mut c = Command::new(player);
            c.arg(url);
            c
        }
        None => fallback(url),
    };
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = command.spawn()?;
    // Reaped in the background so it doesn't linger as a zombie.
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(target_os = "macos")]
fn fallback(url: &str) -> Command {
    let mut c = Command::new("open");
    c.args(["-a", "QuickTime Player", url]);
    c
}

#[cfg(windows)]
fn fallback(url: &str) -> Command {
    let mut c = Command::new("cmd");
    c.args(["/C", "start", "", "wmplayer", url]);
    c
}

#[cfg(not(any(windows, target_os = "macos")))]
fn fallback(url: &str) -> Command {
    let mut c = Command::new("xdg-open");
    c.arg(url);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chosen_player_wins_else_path() {
        let dir = tempfile::tempdir().unwrap();
        let chosen = Path::new("/opt/player");
        assert_eq!(find(Some(chosen), None).as_deref(), Some(chosen));
        let empty = std::ffi::OsString::from(dir.path());
        assert_eq!(find_in(None, Some(&empty), &[]), None);
        let name = KNOWN[1];
        std::fs::write(dir.path().join(name), b"").unwrap();
        assert_eq!(find_in(None, Some(&empty), &[]), Some(dir.path().join(name)));
        assert_eq!(find_in(None, None, &[dir.path().to_owned()]), Some(dir.path().join(name)));
    }
}
