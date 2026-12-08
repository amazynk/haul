//! One app per user: the first `haul` hosts the engine and serves the socket; later ones
//! hand over to it.

use std::{
    path::Path,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use haul_host::{HostConfig, TorrentConfig};
use haul_ipc::{BindError, Client, ConnectError, Endpoint, Listener, RemoteClient};
use haul_platform::paths::Paths;
use tokio::runtime::Handle;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Window,
    /// In the tray, no window until asked.
    Background,
    Headless,
}

pub(crate) fn run(mode: Mode, exe: &Path) -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    let endpoint = Endpoint::from_env()?;
    let Some(listener) = runtime.block_on(claim(&endpoint, mode))? else { return Ok(()) };
    step("claimed");
    #[cfg(feature = "gui")]
    let gpu = (mode != Mode::Headless).then(haul_ui::Gpu::prepare);

    let (client, server) = haul_ipc::channel();
    #[cfg(feature = "gui")]
    if mode != Mode::Headless {
        client.enable_reviews();
    }
    let handle = runtime.handle().clone();
    let host_runtime = handle.clone();
    let (started, ready) = mpsc::channel();
    // Open the database on the host thread while the main thread prepares the window system.
    // The server can accept requests during setup, and the window opens only after setup succeeds.
    let exe = exe.to_owned();
    let host = thread::Builder::new().name("haul-host".into()).spawn(move || match host_config() {
        Ok((store, config)) => {
            register_browsers(&exe);
            crate::integration::ensure();
            step("host started");
            let _ = started.send(Ok(()));
            host_runtime.block_on(haul_host::run(server, store, config));
        }
        Err(e) => {
            let _ = started.send(Err(e));
        }
    })?;
    let mirrors = {
        let _runtime = handle.enter();
        sandbox_listeners(&listener)
    };
    let serving = handle.spawn(haul_ipc::serve(listener, client.clone(), show_window));
    let mirrored: Vec<_> =
        mirrors.into_iter().map(|l| handle.spawn(haul_ipc::serve(l, client.clone(), show_window))).collect();
    let spool = handle.spawn(drain_spool(client.clone()));
    // Off until Settings enable it; follows the setting from then on.
    let rpc = handle.spawn(haul_rpc::run(client.clone()));
    let updates = crate::update::updater().spawn_background(&handle);

    #[cfg(feature = "gui")]
    let result = front(mode, client, &handle, &ready, gpu);
    #[cfg(not(feature = "gui"))]
    let result = front(mode, client, &handle, &ready);
    // Every client is gone now, so the host stops its downloads (saving progress) and returns.
    // The spool task holds a client for its late second look; it mustn't delay quitting.
    spool.abort();
    rpc.abort();
    serving.abort();
    mirrored.iter().for_each(tokio::task::JoinHandle::abort);
    tracing::debug!("waiting for the engine host");
    host.join().map_err(|_| anyhow::anyhow!("engine host panicked"))?;
    if let Some(updates) = updates {
        updates.abort();
    }
    crate::update::updater().apply_on_exit();
    result
}

fn host_config() -> Result<(Arc<haul_store::Store>, HostConfig)> {
    let store = Arc::new(haul_cli::open_store()?);
    let paths = Paths::resolve()?;
    let mut config = HostConfig::new(paths.downloads);
    config.torrents = Some(TorrentConfig::new(paths.data.join("torrents")));
    config.lan =
        haul_types::NEARBY_COMPUTERS.then(|| haul_lan::Config::new(computer_name(), paths.data.join("lan")));
    config.vault = Some(haul_store::os_vault(Arc::clone(&store)));
    config.tools = Some(paths.data.join("tools"));
    config.playlists = Some(paths.data.join("playlists"));
    Ok((store, config))
}

/// Becomes the instance, or hands over to the running one (raising its window if asked to).
async fn claim(endpoint: &Endpoint, mode: Mode) -> Result<Option<Listener>> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match RemoteClient::connect(endpoint).await {
            Ok(app) => {
                if mode == Mode::Window {
                    app.show().await?;
                } else {
                    eprintln!("Haul is already running.");
                }
                return Ok(None);
            }
            Err(ConnectError::NotRunning(_)) => {}
            Err(e) => return Err(e.into()),
        }
        match Listener::bind(endpoint) {
            Ok(listener) => return Ok(Some(listener)),
            // Another instance is starting up; connect to it once it listens.
            Err(BindError::AlreadyRunning) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => return Err(e).context("claiming the Haul socket"),
        }
    }
}

/// The UI on this (main) thread, or waiting for a signal when headless.
fn front(
    mode: Mode,
    client: Client,
    handle: &Handle,
    ready: &mpsc::Receiver<Result<()>>,
    #[cfg(feature = "gui")] gpu: Option<haul_ui::Gpu>,
) -> Result<()> {
    #[cfg(feature = "gui")]
    let backend = gpu.map(|gpu| {
        let result = haul_ui::init_with(gpu);
        step("gpu ready");
        result
    });
    ready.recv().context("starting the engine host")??;
    #[cfg(feature = "gui")]
    if let Some(backend) = backend {
        // Ctrl-C and SIGTERM quit like the tray's Quit, so progress is saved.
        let quitting = handle.spawn(async {
            shutdown_signal().await;
            tracing::debug!("signal: quitting the UI");
            while !crate::gui::quit() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        let ui = backend
            .map_err(anyhow::Error::from)
            .and_then(|()| crate::gui::run(client.clone(), mode == Mode::Window));
        quitting.abort();
        tracing::debug!("UI closed");
        match ui {
            Ok(()) => return Ok(()),
            // Started by a client on a machine without a display: keep serving it.
            Err(e) if mode == Mode::Background => tracing::warn!("no UI, running headless: {e:#}"),
            Err(e) => return Err(e),
        }
    }
    let _ = mode;
    handle.block_on(shutdown_signal());
    drop(client);
    Ok(())
}

fn step(name: &str) {
    #[cfg(feature = "gui")]
    haul_ui::timing::step(name);
    #[cfg(not(feature = "gui"))]
    let _ = name;
}

async fn shutdown_signal() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// Runs on the runtime; a client may ask before the UI is up, so keep trying for a while.
fn show_window() {
    #[cfg(feature = "gui")]
    if !crate::gui::show() {
        tokio::spawn(async {
            for _ in 0..100 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if crate::gui::show() {
                    break;
                }
            }
        });
    }
}

/// Keeps the browser extension pointed at this install. Skipped for isolated (portable or
/// `HAUL_HOME`) instances, which shouldn't take over the user's browsers.
fn register_browsers(exe: &Path) {
    if Paths::isolated_home().is_some() {
        return;
    }
    let host = haul_native_host::host_beside(exe);
    if !host.is_file() {
        return;
    }
    let _ = thread::Builder::new().name("haul-browsers".into()).spawn(move || {
        match haul_native_host::ensure_installed(&host) {
            Ok(changed) if !changed.is_empty() => tracing::info!("registered with browsers: {changed:?}"),
            Ok(_) => {}
            Err(e) => tracing::warn!("couldn't register with browsers: {e}"),
        }
    });
}

/// Sandboxed browsers (snap, Flatpak) run their copy of the native host where our socket isn't
/// visible; listen inside each of them too. Skipped for isolated (portable or `HAUL_HOME`)
/// instances.
fn sandbox_listeners(listener: &Listener) -> Vec<Listener> {
    if Paths::isolated_home().is_some() {
        return Vec::new();
    }
    haul_native_host::sandbox_endpoints()
        .iter()
        .filter_map(|endpoint| match listener.mirror(endpoint) {
            Ok(mirror) => Some(mirror),
            Err(e) => {
                tracing::warn!(dir = %endpoint.dir().display(), "couldn't listen for a sandboxed browser: {e}");
                None
            }
        })
        .collect()
}

/// Downloads the browser handed over while we were starting. Once the host has published its
/// tasks (to tell refreshes from adds), and again a little later for any that arrived late.
async fn drain_spool(mut client: Client) {
    let _ = tokio::time::timeout(Duration::from_secs(5), client.changed()).await;
    for wait in [Duration::ZERO, Duration::from_secs(10)] {
        tokio::time::sleep(wait).await;
        let applied = haul_native_host::drain_spool(&mut client);
        if applied > 0 {
            tracing::info!(applied, "picked up downloads from the browser");
        }
    }
}

/// What other Haul instances on the network see this one as by default.
fn computer_name() -> String {
    let from_env = ["HOSTNAME", "COMPUTERNAME"].into_iter().find_map(|v| std::env::var(v).ok());
    let from_file = || std::fs::read_to_string("/etc/hostname").ok();
    from_env
        .or_else(from_file)
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "Haul".into())
}
