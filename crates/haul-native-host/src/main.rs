//! `haul-native-host`: started by the browser for the Haul extension. Answers native messages on
//! stdin/stdout and forwards downloads to the app, starting it in the background if needed.

#![forbid(unsafe_code)]

use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::{Duration, Instant},
};

use haul_ipc::{Command, ConnectError, Endpoint, RemoteClient, RequestError, connect_or_start};
use haul_native_host::{
    FLATPAK_APP,
    framing::{self, FrameError},
    message::{self, Add, Request},
    refresh, spool,
};
use serde_json::{Value, json};
use tokio::runtime::Runtime;

/// Time to reclaim a spooled add for immediate delivery before acknowledging it as queued.
const QUICK: Duration = Duration::from_secs(3);
/// Leaves time to reply within the extension's five-second handoff deadline.
const START_TIMEOUT: Duration = Duration::from_secs(4);

fn main() -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("haul-native-host: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut app = None;
    loop {
        let reply = match framing::read(&mut stdin) {
            Ok(None) => break,
            Ok(Some(bytes)) => handle(&bytes, &runtime, &mut app),
            Err(e @ FrameError::Oversize(_)) => message::error(&e.to_string()),
            Err(e) => {
                eprintln!("haul-native-host: {e}");
                return ExitCode::FAILURE;
            }
        };
        if reply_to(&mut stdout, &reply).is_err() {
            break;
        }
        if reply.get("retry").is_some_and(|retry| retry == true) {
            return ExitCode::from(haul_native_host::START_FLATPAK);
        }
    }
    ExitCode::SUCCESS
}

fn reply_to(out: &mut impl Write, reply: &Value) -> Result<(), FrameError> {
    framing::write(out, reply.to_string().as_bytes())
}

fn handle(bytes: &[u8], runtime: &Runtime, app: &mut Option<RemoteClient>) -> Value {
    let result = match message::parse(bytes) {
        Ok(Request::Ping) => {
            runtime.block_on(browser_ping());
            return message::pong();
        }
        Ok(Request::Add(add)) => runtime.block_on(deliver(app, *add, bytes)),
        Ok(Request::Review { links, wait_for_app }) => runtime.block_on(async {
            match reach(bytes, wait_for_app).await? {
                Reached::App(client) => {
                    let _ = client.send(Command::BrowserContact);
                    client.review(links).await.map_err(|e| e.to_string())?;
                    Ok(Delivered::Now)
                }
                Reached::StartFlatpak => Ok(Delivered::Starting),
                Reached::Spooled => Err("Could not open the link review.".into()),
            }
        }),
        Err(e) => Err(e),
    };
    match result {
        Ok(Delivered::Now) => message::ok(),
        Ok(Delivered::Queued) => json!({ "ok": true, "queued": true }),
        Ok(Delivered::Starting) => json!({ "ok": false, "retry": true, "error": "Haul is starting" }),
        Err(e) => message::error(&e),
    }
}

/// Confirm the browser reached this session without starting Haul or delaying the popup on a stalled socket.
async fn browser_ping() {
    let Ok(endpoint) = Endpoint::from_env() else { return };
    let _ = tokio::time::timeout(Duration::from_millis(500), async {
        if let Ok(client) = RemoteClient::connect(&endpoint).await {
            let _ = client.call(Command::BrowserContact).await;
        }
    })
    .await;
}

enum Delivered {
    Now,
    /// Spooled for the app, which is starting.
    Queued,
    Starting,
}

enum Reached {
    App(RemoteClient),
    Spooled,
    StartFlatpak,
}

/// Hands `add` to the app, reconnecting once if it restarted since the last message.
async fn deliver(app: &mut Option<RemoteClient>, add: Add, raw: &[u8]) -> Result<Delivered, String> {
    for _ in 0..2 {
        let client = match app {
            Some(client) => client,
            None => match reach(raw, add.wait_for_app).await? {
                Reached::App(client) => {
                    // Snapshots tell whether this re-click should refresh a failed task.
                    client.subscribe().await.map_err(|e| e.to_string())?;
                    app.insert(client)
                }
                Reached::Spooled => return Ok(Delivered::Queued),
                Reached::StartFlatpak => return Ok(Delivered::Starting),
            },
        };
        let command: Command = refresh::command(add.clone(), &client.latest().tasks);
        // Queue the contact on the same connection. The download acknowledgement covers both writes.
        let _ = client.send(Command::BrowserContact);
        match client.call(command).await {
            Ok(()) => return Ok(Delivered::Now),
            Err(RequestError::Closed(_)) => *app = None,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("Haul closed the connection".into())
}

/// Reaches a running app or starts one when the packaging permits it. Cookie-free adds may
/// wait on disk. Adds carrying cookies stay in memory, including across the Flatpak retry.
async fn reach(raw: &[u8], wait_for_app: bool) -> Result<Reached, String> {
    let endpoint = Endpoint::from_env().map_err(|e| e.to_string())?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        match RemoteClient::connect(&endpoint).await {
            Ok(client) => return Ok(Reached::App(client)),
            Err(ConnectError::NotRunning(_)) if !wait_for_app => break,
            Err(ConnectError::NotRunning(_)) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    let message = message::for_spool(raw).map_err(|e| e.to_string())?;
    if std::env::var_os("FLATPAK_ID").is_some_and(|id| id == FLATPAK_APP) {
        // The outer wrapper starts Haul after this sandbox exits. It sees a spool file for
        // a cookie-free add or START_FLATPAK when the extension must retry from memory.
        let Some(message) = message else { return Ok(Reached::StartFlatpak) };
        let dir = spool::dir().map_err(|e| e.to_string())?;
        spool::put(&dir, &message).map_err(|e| format!("couldn't hand the download to Haul: {e}"))?;
        return Ok(Reached::Spooled);
    }
    if sandboxed() {
        return Err("Haul isn't running. Start Haul: this browser is sandboxed and can't start it.".into());
    }
    let program = haul_binary().map_err(|e| e.to_string())?;
    let spooled = message.and_then(|bytes| spool::dir().and_then(|dir| spool::put(&dir, &bytes)).ok());
    let Some(spooled) = spooled else {
        let client = connect_or_start(&endpoint, &program, START_TIMEOUT).await.map_err(|e| e.to_string())?;
        return Ok(Reached::App(client));
    };
    let give_back = |why: String| match spool::claim(&spooled) {
        Ok(true) => Err(why),
        // The app took it after all.
        _ => Ok(Reached::Spooled),
    };
    let mut child = match haul_ipc::start(&program) {
        Ok(child) => child,
        Err(e) => return give_back(format!("couldn't start Haul: {e}")),
    };
    let deadline = Instant::now() + QUICK;
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        match RemoteClient::connect(&endpoint).await {
            Ok(client) => {
                return match spool::claim(&spooled) {
                    Ok(true) => Ok(Reached::App(client)),
                    _ => Ok(Reached::Spooled),
                };
            }
            Err(ConnectError::NotRunning(_)) => {}
            Err(e) => return give_back(e.to_string()),
        }
        // Exiting successfully means another instance is starting; it will read the spool.
        if let Ok(Some(status)) = child.try_wait()
            && !status.success()
        {
            return give_back(format!("Haul exited with {status}"));
        }
        if Instant::now() >= deadline {
            return Ok(Reached::Spooled);
        }
    }
}

/// Inside a browser's snap or Flatpak, where the app can't be started.
fn sandboxed() -> bool {
    std::env::var_os("SNAP_NAME").is_some() || std::env::var_os("FLATPAK_ID").is_some()
}

/// `haul`, installed next to us.
fn haul_binary() -> io::Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name(format!("haul{}", std::env::consts::EXE_SUFFIX)))
}
