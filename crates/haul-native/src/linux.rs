//! Linux desktop integration (100% safe Rust): `org.freedesktop.FileManager1.ShowItems` for
//! selecting files in the file manager, `com.canonical.Unity.LauncherEntry` for KDE/GNOME dock
//! progress & count badges (off the UI thread), and `AppImage` environment scrubbing.

use std::{
    collections::HashMap,
    io,
    path::Path,
    process::Command,
    sync::{OnceLock, mpsc},
    thread,
};

use url::Url;
use zbus::{blocking::Connection, zvariant::Value};

use crate::{Progress, TaskbarState, folder_of};

const LAUNCHER_URI: &str = "application://com.amazynk.Haul.desktop";
const LAUNCHER_PATH: &str = "/app/haul/Haul/launcher";
const LAUNCHER_IFACE: &str = "com.canonical.Unity.LauncherEntry";

static PROGRESS_TX: OnceLock<Option<mpsc::Sender<Progress>>> = OnceLock::new();

pub(crate) fn reveal_in_folder(path: &Path) -> io::Result<()> {
    let owned = path.to_path_buf();
    thread::Builder::new().name("haul-reveal".into()).spawn(move || {
        if !owned.is_dir()
            && let Ok(abs) = std::path::absolute(&owned)
            && let Ok(uri) = Url::from_file_path(&abs)
            && let Ok(bus) = Connection::session()
            && zbus::blocking::Proxy::new(
                &bus,
                "org.freedesktop.FileManager1",
                "/org/freedesktop/FileManager1",
                "org.freedesktop.FileManager1",
            )
            .and_then(|proxy| proxy.call_method("ShowItems", &(vec![uri.as_str()], "")))
            .is_ok()
        {
            return;
        }
        let _ = open::that_detached(folder_of(&owned));
    })?;
    Ok(())
}

pub(crate) fn set_progress(progress: Progress) {
    let sender = PROGRESS_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Progress>();
        thread::Builder::new()
            .name("haul-launcher-progress".into())
            .spawn(move || run_progress_worker(&rx))
            .ok()?;
        Some(tx)
    });
    if let Some(tx) = sender {
        let _ = tx.send(progress);
    }
}

fn run_progress_worker(rx: &mpsc::Receiver<Progress>) {
    let mut bus: Option<Connection> = None;
    while let Ok(mut latest) = rx.recv() {
        // Coalesce bursts to the latest progress snapshot.
        while let Ok(newer) = rx.try_recv() {
            latest = newer;
        }
        if bus.is_none() {
            bus = Connection::session().ok();
        }
        let Some(conn) = bus.as_ref() else { continue };
        let mut props: HashMap<&str, Value<'_>> = HashMap::new();
        let show_progress = matches!(
            latest.state,
            TaskbarState::Normal | TaskbarState::Paused | TaskbarState::Error | TaskbarState::Indeterminate
        );
        props.insert("progress-visible", Value::from(show_progress));
        props.insert("progress", Value::from(latest.fraction.clamp(0.0, 1.0)));
        props.insert("count-visible", Value::from(latest.active_count > 0));
        props.insert("count", Value::from(i64::from(latest.active_count)));
        let _ =
            conn.emit_signal(None::<&str>, LAUNCHER_PATH, LAUNCHER_IFACE, "Update", &(LAUNCHER_URI, props));
    }
}

/// Removes `AppImage` runtime variables so spawned desktop apps (such as Zynk) don't inherit
/// Haul's bundled libraries or mount paths.
pub(crate) fn scrub_child_env(cmd: &mut Command) {
    if std::env::var_os("APPIMAGE").is_some() || std::env::var_os("APPDIR").is_some() {
        for var in ["APPIMAGE", "APPDIR", "ARGV0", "OWD", "LD_LIBRARY_PATH", "QT_PLUGIN_PATH"] {
            cmd.env_remove(var);
        }
    }
}
