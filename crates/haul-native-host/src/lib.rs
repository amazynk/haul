//! The bridge between the Haul browser extension and the app: Chrome/Firefox native
//! messaging on stdin/stdout, forwarded to the app over its local socket.

#![forbid(unsafe_code)]

pub mod framing;
mod install;
pub mod message;
mod packaged;
pub mod refresh;
#[cfg(windows)]
mod registry;
pub mod spool;

/// Signals the outer Flatpak wrapper to start Haul for an in-memory browser request.
pub const START_FLATPAK: u8 = 75;

pub use install::{Browser, Browsers, Locations, Sandbox, host_beside, install, manifest, uninstall};
pub use packaged::{FLATPAK_APP, Packaging, registered_host, remove_registered_host, stable_host};

/// Extension and host IDs, from `extension/ids.json`.
pub mod ids {
    include!(concat!(env!("OUT_DIR"), "/ids.rs"));
}

/// Refreshes the manifests for every installed browser, pointing them at a host that outlives
/// an `AppImage` or Flatpak; cheap when nothing changed.
pub fn ensure_installed(host: &std::path::Path) -> std::io::Result<Vec<std::path::PathBuf>> {
    Ok(register_browsers(host)?.unwrap_or_default())
}

/// As for [`ensure_installed`], with `None` when no supported browser profile was found.
pub fn register_browsers(host: &std::path::Path) -> std::io::Result<Option<Vec<std::path::PathBuf>>> {
    // Startup and the Browser settings button can reach the same manifest or sandbox host copy.
    static INSTALL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = INSTALL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let locations = Locations::current()?;
    let browsers = locations.detected();
    if browsers.is_empty() {
        return Ok(None);
    }
    let (host, mut changed) = registered_host(host)?;
    changed.extend(install(&locations, &browsers, &host)?);
    Ok(Some(changed))
}

/// Where the app should also listen so hosts inside sandboxed browsers reach it (Linux).
pub fn sandbox_endpoints() -> Vec<haul_ipc::Endpoint> {
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|_| cfg!(target_os = "linux")) else {
        return Vec::new();
    };
    let Ok(locations) = Locations::current() else { return Vec::new() };
    locations.sandboxes().into_iter().map(|s| s.endpoint(std::path::Path::new(&runtime))).collect()
}

/// Applies downloads the native host spooled while the app was starting; returns how many.
pub fn drain_spool(client: &mut haul_ipc::Client) -> usize {
    let Ok(dir) = spool::dir() else { return 0 };
    let mut applied = 0;
    for (path, bytes) in spool::pending(&dir) {
        // Applied before it's removed: a crash in between repeats it, which the host shrugs off.
        if let Ok(message::Request::Add(add)) = message::parse(&bytes) {
            let command = refresh::command(*add, &client.latest().tasks);
            if client.send(command).is_err() {
                break;
            }
            applied += 1;
        }
        let _ = spool::claim(&path);
    }
    if applied != 0 {
        let _ = client.send(haul_ipc::Command::BrowserContact);
    }
    applied
}
