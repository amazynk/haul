use std::path::Path;

use anyhow::{Result, bail};
use haul_native_host::{Browser, Browsers, Locations, host_beside};

#[derive(Debug, clap::Subcommand)]
pub(crate) enum Action {
    /// Write the manifests that let the extension start `haul-native-host`.
    Install(Choice),
    /// Remove them.
    Uninstall(Choice),
}

#[derive(Debug, clap::Args)]
pub(crate) struct Choice {
    /// `all` (every browser found), chrome, chromium, brave, edge, vivaldi or firefox.
    #[arg(long, default_value = "all")]
    browser: Browsers,
}

#[expect(clippy::print_stdout, reason = "the command's output")]
pub(crate) fn run(action: Action, exe: &Path) -> Result<()> {
    let locations = Locations::current()?;
    let browsers = |choice: Choice| {
        if choice.browser.0 == Browser::ALL { locations.detected() } else { choice.browser.0 }
    };
    match action {
        Action::Install(choice) => {
            let host = host_beside(exe);
            if !host.is_file() {
                bail!("{} not found; it must sit next to haul", host.display());
            }
            let browsers = browsers(choice);
            if browsers.is_empty() {
                bail!("no supported browser found; name one with --browser");
            }
            let (host, mut written) = haul_native_host::registered_host(&host)?;
            written.extend(haul_native_host::install(&locations, &browsers, &host)?);
            for path in written {
                println!("wrote {}", path.display());
            }
            let names: Vec<_> = browsers.iter().map(ToString::to_string).collect();
            println!("registered for {}", names.join(", "));
        }
        Action::Uninstall(choice) => {
            let mut removed = haul_native_host::uninstall(&locations, &choice.browser.0)?;
            if choice.browser.0 == Browser::ALL {
                removed.extend(haul_native_host::remove_registered_host()?);
            }
            for path in removed {
                println!("removed {}", path.display());
            }
        }
    }
    Ok(())
}
