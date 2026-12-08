//! A bare `haul` where there's no window to open: the command line, saying how to get one.
//! Every run has its own home, so nothing reaches the real one, and none can open a window.

#![allow(clippy::unwrap_used)]

use std::{
    path::Path,
    process::{Command, Output, Stdio},
};

const HINT: &str = "Run `haul --gui` to open the window, or `haul --help` for all commands.\n";

/// `haul args` with no display, no terminal, and `dir` as its home and state.
fn haul(dir: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_haul"));
    command
        .args(args)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env("HAUL_HOME", dir.join("state"));
    for (var, sub) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_STATE_HOME", "xdg-state"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_RUNTIME_DIR", "runtime"),
    ] {
        let path = dir.join(sub);
        std::fs::create_dir_all(&path).unwrap();
        command.env(var, path);
    }
    command.stdin(Stdio::null()).output().unwrap()
}

fn says_not_running(out: &Output) {
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.starts_with("Haul isn't running.\n"), "{text}");
    assert!(text.contains("haul add <LINK>"), "{text}");
    assert!(text.ends_with(HINT), "{text}");
}

#[test]
fn cli_flag_without_the_app() {
    let dir = tempfile::tempdir().unwrap();
    says_not_running(&haul(dir.path(), &["--cli"]));
    // It only looked: no app was started.
    assert!(!haul(dir.path(), &["list"]).status.success());
}

/// Linux and the BSDs: no `DISPLAY` or `WAYLAND_DISPLAY` means the command line.
#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn without_a_display_the_command_line() {
    let dir = tempfile::tempdir().unwrap();
    says_not_running(&haul(dir.path(), &[]));
    assert!(!haul(dir.path(), &["list"]).status.success());
}

#[test]
fn gui_and_cli_dont_mix() {
    let dir = tempfile::tempdir().unwrap();
    let out = haul(dir.path(), &["--gui", "--cli"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot be used with"));
}
