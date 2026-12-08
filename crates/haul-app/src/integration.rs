//! The `AppImage`'s menu entry and magnet/`.torrent` handling (`haul desktop-integration`). Set up
//! when the `AppImage` first runs, refreshed if it moves; `off` removes it and keeps it off.

use std::thread;

use anyhow::{Result, bail};
use haul_platform::desktop::{Integration, running_appimage};

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum Action {
    On,
    Off,
    Status,
}

/// When running as an `AppImage`, installs or refreshes its desktop entry in the background.
/// Skipped for isolated (portable or `HAUL_HOME`) instances.
pub(crate) fn ensure() {
    if haul_platform::paths::Paths::isolated_home().is_some() {
        return;
    }
    let Some(image) = running_appimage() else { return };
    let _ = thread::Builder::new().name("haul-desktop".into()).spawn(move || {
        match Integration::current().and_then(|i| i.ensure(&image)) {
            Ok(true) => tracing::info!(image = %image.display(), "added Haul to the applications menu"),
            Ok(false) => {}
            Err(e) => tracing::warn!("couldn't add Haul to the applications menu: {e}"),
        }
    });
}

#[expect(clippy::print_stdout, reason = "the command's output")]
pub(crate) fn run(action: Action) -> Result<()> {
    let integration = Integration::current()?;
    let image = running_appimage();
    match action {
        Action::On if image.is_none() => bail!("only the AppImage needs this; packages set it up themselves"),
        Action::On => integration.set(true, image.as_deref())?,
        Action::Off => integration.set(false, None)?,
        Action::Status => {}
    }
    if image.is_some()
        && let Some(entry) = integration.packaged_entry()
    {
        println!("Desktop integration: provided by the installed package ({})", entry.display());
        return Ok(());
    }
    match integration.integrated() {
        Some(image) => println!("Desktop integration: on ({})", image.display()),
        None if integration.opted_out() => println!("Desktop integration: off"),
        None => println!("Desktop integration: not set up"),
    }
    Ok(())
}
