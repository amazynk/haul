//! Windows ships two programs built from this crate:
//!
//! - `haul.exe`, the app (with the `gui` feature), a GUI-subsystem program, so the Start menu,
//!   a double-click, a magnet link or the browser extension start it without a console window;
//! - `haul.com`, the same command line built as a console program without the window
//!   (`--no-default-features`), which a terminal picks first (`PATHEXT` lists `.COM` before
//!   `.EXE`). It has the terminal's console, so commands print there; what needs the window
//!   (`haul --gui`, `haul --background`, starting the app for `haul add`) goes to `haul.exe`
//!   beside it.
//!
//! On other systems there is one program and none of this applies.

use std::path::{Path, PathBuf};

/// The windowed program's file name on Windows.
const WINDOWED: &str = "haul.exe";

/// `haul.exe` beside this program when this is the console build on Windows (`haul.com`, no
/// window compiled in) and it's there.
pub(crate) fn windowed_beside_me() -> Option<PathBuf> {
    if cfg!(feature = "gui") || !cfg!(windows) {
        return None;
    }
    std::env::current_exe().ok().and_then(|me| windowed_beside(&me))
}

/// The program that is the app, started for commands that need it running and registered to
/// start at login: `haul.exe` when this is `haul.com`, else `exe` (this program).
pub(crate) fn app_program(exe: &Path) -> PathBuf {
    windowed_beside_me().unwrap_or_else(|| exe.to_owned())
}

/// `haul.exe` in `me`'s folder, when it exists and isn't `me` itself.
fn windowed_beside(me: &Path) -> Option<PathBuf> {
    let windowed = me.with_file_name(WINDOWED);
    let is_me = me.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(WINDOWED));
    (!is_me && windowed.is_file()).then_some(windowed)
}

/// Starts `windowed` with `arg` on its own and returns at once: the app outlives the terminal.
#[cfg(not(feature = "gui"))]
pub(crate) fn hand_over(windowed: &Path, arg: &str) -> anyhow::Result<()> {
    use std::process::{Command, Stdio};

    use anyhow::Context as _;

    let mut command = Command::new(windowed);
    command.arg(arg).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    command.spawn().map(drop).with_context(|| format!("starting {}", windowed.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_windowed_program_beside_the_console_one() {
        let dir = tempfile::tempdir().unwrap();
        let console = dir.path().join("haul.com");
        assert_eq!(windowed_beside(&console), None, "nothing beside it yet");
        std::fs::write(dir.path().join(WINDOWED), b"").unwrap();
        assert_eq!(windowed_beside(&console), Some(dir.path().join(WINDOWED)));
        assert_eq!(windowed_beside(&dir.path().join("Haul.EXE")), None, "never itself");
    }

    /// Off Windows, and in the windowed build, the app is this program.
    #[cfg(any(feature = "gui", not(windows)))]
    #[test]
    fn elsewhere_the_app_is_this_program() {
        assert_eq!(app_program(Path::new("/usr/bin/haul")), Path::new("/usr/bin/haul"));
    }
}
