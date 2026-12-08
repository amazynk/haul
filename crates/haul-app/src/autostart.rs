//! Starting Haul in the tray at login (`haul autostart on|off|status`, and the Settings switch).

use std::{
    env,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use haul_platform::autostart::Autostart;

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum Action {
    On,
    Off,
    Status,
}

/// Whether Haul starts at login. Blocks briefly.
pub(crate) fn is_enabled() -> Result<bool> {
    Ok(Autostart::current()?.is_enabled()?)
}

/// Turns starting at login on or off. Blocks; under Flatpak the portal may ask the user first.
pub(crate) fn set(enabled: bool) -> Result<()> {
    // `haul.exe` when this is `haul.com`: a console program at login would open a terminal.
    let exe = launch_path(&crate::console::app_program(&env::current_exe()?));
    Autostart::current()?.set(enabled, &exe).context("changing the login item")
}

/// The path to start at login: the `AppImage` file rather than its temporary mount.
fn launch_path(exe: &Path) -> PathBuf {
    env::var_os("APPIMAGE").map(PathBuf::from).filter(|p| p.is_file()).unwrap_or_else(|| exe.to_owned())
}

#[expect(clippy::print_stdout, reason = "the command's output")]
pub(crate) fn run(action: Action) -> Result<()> {
    match action {
        Action::On => set(true)?,
        Action::Off => set(false)?,
        Action::Status => {}
    }
    let state = if is_enabled()? { "on" } else { "off" };
    println!("Start at login: {state}");
    Ok(())
}
