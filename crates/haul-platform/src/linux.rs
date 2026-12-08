use std::{
    collections::HashMap,
    fs, io,
    path::Path,
    sync::{Mutex, PoisonError},
    time::Duration,
};

use zbus::{
    blocking::Connection,
    zvariant::{OwnedFd, OwnedObjectPath, Value},
};

use crate::{Inhibitor, Metered, PowerSource, run, sandbox::Sandbox};

pub(crate) const LOGIND_NAME: &str = "org.freedesktop.login1";
const LOGIND: (&str, &str, &str) = (LOGIND_NAME, "/org/freedesktop/login1", "org.freedesktop.login1.Manager");
/// The desktop portal's `Inhibit` interface, on the session bus (no permission needed).
const PORTAL_INHIBIT: (&str, &str, &str) =
    ("org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop", "org.freedesktop.portal.Inhibit");
/// The portal's `Inhibit` flag for suspending. Not `Idle` (8): on GNOME that also keeps the
/// screen from blanking and locking, and Haul only needs the computer to stay awake.
/// gnome-session and KDE turn this flag into a logind `sleep` lock themselves.
const INHIBIT_SUSPEND: u32 = 4;
/// A portal that doesn't answer in this long isn't going to.
const PORTAL_TIMEOUT: Duration = Duration::from_secs(20);
const NETWORK_MANAGER: (&str, &str, &str) =
    ("org.freedesktop.NetworkManager", "/org/freedesktop/NetworkManager", "org.freedesktop.NetworkManager");

pub(crate) fn power_source() -> PowerSource {
    power_source_in(Path::new("/sys/class/power_supply"))
}

/// Reads `power_supply` devices: an online adapter means AC; otherwise the system battery's
/// status decides. A machine with no power supplies at all is a desktop on mains.
fn power_source_in(root: &Path) -> PowerSource {
    let Ok(entries) = fs::read_dir(root) else { return PowerSource::Unknown };
    let read = |dir: &Path, name: &str| fs::read_to_string(dir.join(name)).map(|s| s.trim().to_owned());
    let (mut adapters, mut online, mut batteries) = (0, false, Vec::new());
    for dir in entries.filter_map(Result::ok).map(|e| e.path()) {
        let Ok(kind) = read(&dir, "type") else { continue };
        match kind.as_str() {
            // Peripherals (mice, headsets) report batteries too; only the system's counts.
            "Battery" if read(&dir, "scope").is_ok_and(|s| s == "Device") => {}
            "Battery" => batteries.push(read(&dir, "status").unwrap_or_default()),
            "UPS" => {}
            _ => {
                adapters += 1;
                online |= read(&dir, "online").is_ok_and(|s| s == "1");
            }
        }
    }
    if online || (adapters == 0 && batteries.is_empty()) {
        return PowerSource::Ac;
    }
    if batteries.iter().any(|s| s == "Discharging") {
        PowerSource::Battery
    } else if adapters == 0
        && batteries.iter().any(|s| matches!(s.as_str(), "Charging" | "Full" | "Not charging"))
    {
        PowerSource::Ac
    } else if adapters > 0 && !batteries.is_empty() {
        PowerSource::Battery
    } else {
        PowerSource::Unknown
    }
}

/// The network manager's overall `Metered` state; unknown when it isn't running.
pub(crate) fn metered() -> Metered {
    let (dest, path, iface) = NETWORK_MANAGER;
    let value = Connection::system()
        .and_then(|bus| zbus::blocking::Proxy::new(&bus, dest, path, iface)?.get_property::<u32>("Metered"));
    match value {
        Ok(v) => metered_from(v),
        Err(e) => {
            tracing::debug!(error = %e, "could not read NetworkManager's metered state");
            Metered::Unknown
        }
    }
}

/// `NMMetered`: 1 yes, 2 no, 3 guessed yes, 4 guessed no.
fn metered_from(value: u32) -> Metered {
    match value {
        1 | 3 => Metered::Yes,
        2 | 4 => Metered::No,
        _ => Metered::Unknown,
    }
}

/// Whether logind may be asked: always outside a Flatpak; inside one only when the user gave
/// it the system bus name (no portal suspends the computer, and the manifests don't grant it).
pub(crate) fn logind_allowed(sandbox: Option<&Sandbox>) -> bool {
    sandbox.is_none_or(|s| s.talks_to_system(LOGIND_NAME))
}

/// Asks logind, falling back to `systemctl` (which may prompt through polkit).
pub(crate) fn sleep() -> io::Result<()> {
    if !logind_allowed(Sandbox::flatpak().as_ref()) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "this Flatpak may not put the computer to sleep; allow it with \
                 `flatpak override --user --system-talk-name={LOGIND_NAME} com.amazynk.Haul`"
            ),
        ));
    }
    let (dest, path, iface) = LOGIND;
    let logind = Connection::system().and_then(|bus| {
        zbus::blocking::Proxy::new(&bus, dest, path, iface)?.call_method("Suspend", &(false,)).map(drop)
    });
    match logind {
        Ok(()) => Ok(()),
        Err(e) => {
            tracing::debug!(error = %e, "logind refused to suspend; trying systemctl");
            run("systemctl", &["suspend"])
        }
    }
}

/// Inside a Flatpak, the `Inhibit` portal (logind too if the user allowed it and the portal
/// failed); elsewhere a logind lock.
pub(crate) fn keep_awake(reason: &str) -> io::Result<Inhibitor> {
    let sandbox = Sandbox::flatpak();
    if sandbox.is_none() {
        return logind_keep_awake(reason);
    }
    let portal = zbus::blocking::connection::Builder::session()
        .and_then(|b| b.method_timeout(PORTAL_TIMEOUT).build())
        .map_err(io::Error::other)
        .and_then(|bus| portal_keep_awake(bus, reason));
    match portal {
        Err(e) if logind_allowed(sandbox.as_ref()) => {
            tracing::debug!(error = %e, "the Inhibit portal refused; asking logind");
            logind_keep_awake(reason)
        }
        other => other,
    }
}

/// An inhibition the portal holds until its request is closed, or the connection that asked
/// goes away; so the connection is kept with it.
struct PortalInhibition {
    bus: Connection,
    handle: OwnedObjectPath,
}

impl Drop for PortalInhibition {
    fn drop(&mut self) {
        let closed = zbus::blocking::Proxy::new(
            &self.bus,
            PORTAL_INHIBIT.0,
            self.handle.clone(),
            "org.freedesktop.portal.Request",
        )
        .and_then(|request| request.call_method("Close", &()).map(drop));
        if let Err(e) = closed {
            tracing::debug!(error = %e, "couldn't close the portal's inhibition; it ends with the connection");
        }
    }
}

/// Asks the desktop portal on `bus` to keep the computer from suspending.
fn portal_keep_awake(bus: Connection, reason: &str) -> io::Result<Inhibitor> {
    let (dest, path, iface) = PORTAL_INHIBIT;
    let options = HashMap::from([("reason", Value::from(reason))]);
    let handle: OwnedObjectPath = zbus::blocking::Proxy::new(&bus, dest, path, iface)
        .and_then(|portal| portal.call("Inhibit", &("", INHIBIT_SUSPEND, options)))
        .map_err(io::Error::other)?;
    Ok(Inhibitor::new(PortalInhibition { bus, handle }))
}

/// A logind inhibitor lock: held while its file descriptor is open.
fn logind_keep_awake(reason: &str) -> io::Result<Inhibitor> {
    let (dest, path, iface) = LOGIND;
    let fd: OwnedFd = Connection::system()
        .and_then(|bus| {
            zbus::blocking::Proxy::new(&bus, dest, path, iface)?
                .call("Inhibit", &("sleep:idle", "Haul", reason, "block"))
        })
        .map_err(io::Error::other)?;
    Ok(Inhibitor::new(fd))
}

/// GNOME's idle monitor: milliseconds since the last input.
const MUTTER_IDLE: (&str, &str, &str) =
    ("org.gnome.Mutter.IdleMonitor", "/org/gnome/Mutter/IdleMonitor/Core", "org.gnome.Mutter.IdleMonitor");
/// KDE, Xfce, MATE and others. GNOME answers here too, but without the idle time, and KDE
/// only on X11.
const SCREENSAVER: (&str, &str, &str) =
    ("org.freedesktop.ScreenSaver", "/org/freedesktop/ScreenSaver", "org.freedesktop.ScreenSaver");

/// The session bus, kept between calls since idle time is asked for every few seconds.
static SESSION: Mutex<Option<Connection>> = Mutex::new(None);

/// Asks the desktop over the session bus: GNOME's idle monitor, else the screensaver
/// interface. `None` when neither answers (a bare window manager, or KDE on Wayland).
pub(crate) fn idle_time() -> Option<Duration> {
    let mut session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
    if session.is_none() {
        *session = Connection::session()
            .inspect_err(|e| tracing::debug!(error = %e, "no session bus for the idle time"))
            .ok();
    }
    let bus = session.as_ref()?;
    let ask = |(dest, path, iface): (&str, &str, &str), method: &str| {
        zbus::blocking::Proxy::new(bus, dest, path, iface)?.call_method(method, &())
    };
    let mutter = ask(MUTTER_IDLE, "GetIdletime").and_then(|reply| reply.body().deserialize::<u64>());
    let screensaver = || {
        let value = ask(SCREENSAVER, "GetSessionIdleTime")?.body().deserialize::<u32>()?;
        Ok::<_, zbus::Error>(screensaver_idle(
            value,
            &std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
        ))
    };
    match mutter.map(Duration::from_millis).or_else(|_| screensaver()) {
        Ok(idle) => Some(idle),
        Err(e) => {
            if matches!(e, zbus::Error::InputOutput(_)) {
                // The bus went away; reconnect next time.
                *session = None;
            }
            tracing::debug!(error = %e, "the desktop doesn't report the idle time");
            None
        }
    }
}

/// `GetSessionIdleTime` is in seconds by the specification, but KDE's answers in
/// milliseconds (`KIdleTime::idleTime`).
fn screensaver_idle(value: u32, desktop: &str) -> Duration {
    if desktop.split(':').any(|d| d.eq_ignore_ascii_case("KDE")) {
        Duration::from_millis(value.into())
    } else {
        Duration::from_secs(value.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn supply(root: &Path, name: &str, files: &[(&str, &str)]) {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        for (file, value) in files {
            fs::write(dir.join(file), format!("{value}\n")).unwrap();
        }
    }

    #[test]
    fn reads_power_supplies() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        assert_eq!(power_source_in(root), PowerSource::Ac, "no supplies: a desktop");
        supply(
            root,
            "hidpp_battery_0",
            &[("type", "Battery"), ("scope", "Device"), ("status", "Discharging")],
        );
        assert_eq!(power_source_in(root), PowerSource::Ac, "a mouse battery doesn't count");
        supply(root, "BAT0", &[("type", "Battery"), ("status", "Discharging")]);
        assert_eq!(power_source_in(root), PowerSource::Battery);
        supply(root, "AC", &[("type", "Mains"), ("online", "0")]);
        assert_eq!(power_source_in(root), PowerSource::Battery);
        supply(root, "AC", &[("type", "Mains"), ("online", "1")]);
        supply(root, "BAT0", &[("type", "Battery"), ("status", "Charging")]);
        assert_eq!(power_source_in(root), PowerSource::Ac);
        assert_eq!(power_source_in(&root.join("missing")), PowerSource::Unknown);
    }

    #[test]
    fn battery_alone_decides() {
        let root = tempfile::tempdir().unwrap();
        supply(root.path(), "BAT1", &[("type", "Battery"), ("status", "Full")]);
        assert_eq!(power_source_in(root.path()), PowerSource::Ac);
        supply(root.path(), "BAT1", &[("type", "Battery"), ("status", "Unknown")]);
        assert_eq!(power_source_in(root.path()), PowerSource::Unknown);
    }

    #[test]
    fn maps_network_manager_metered() {
        assert_eq!(metered_from(0), Metered::Unknown);
        assert_eq!(metered_from(1), Metered::Yes);
        assert_eq!(metered_from(4), Metered::No);
    }

    #[test]
    fn logind_only_where_allowed() {
        struct Home;
        impl crate::sandbox::Places for Home {
            fn home(&self) -> std::path::PathBuf {
                "/home/me".into()
            }
            fn user_dir(&self, _: &str) -> Option<std::path::PathBuf> {
                None
            }
        }
        assert!(logind_allowed(None), "outside a Flatpak");
        let info = "[Application]\nname=com.amazynk.Haul\n[System Bus Policy]\norg.freedesktop.UPower=talk\n";
        assert!(!logind_allowed(Some(&Sandbox::parse(info, &Home))), "the manifests don't grant it");
        let overridden = format!("{info}{LOGIND_NAME}=talk\n");
        assert!(logind_allowed(Some(&Sandbox::parse(&overridden, &Home))), "the user's override");
    }

    /// A private bus (never the session's) with no services to start.
    struct Bus {
        daemon: std::process::Child,
        address: String,
        _dir: tempfile::TempDir,
    }

    impl Bus {
        fn start() -> Option<Self> {
            use std::io::BufRead;
            let dir = tempfile::tempdir().unwrap();
            let config = dir.path().join("bus.conf");
            fs::write(
                &config,
                format!(
                    "<!DOCTYPE busconfig PUBLIC \"-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN\" \
                     \"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd\">\n\
                     <busconfig><type>session</type><listen>unix:path={}</listen><auth>EXTERNAL</auth>\
                     <policy context=\"default\"><allow send_destination=\"*\"/><allow receive_sender=\"*\"/><allow own=\"*\"/></policy>\
                     </busconfig>\n",
                    dir.path().join("bus").display()
                ),
            )
            .unwrap();
            let mut daemon = std::process::Command::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .args(["--nofork", "--print-address=1"])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .inspect_err(|e| eprintln!("skipped: no dbus-daemon ({e})"))
                .ok()?;
            let mut address = String::new();
            let stdout = daemon.stdout.take().unwrap();
            io::BufReader::new(stdout).read_line(&mut address).unwrap();
            Some(Self { daemon, address: address.trim().to_owned(), _dir: dir })
        }

        fn connect(&self) -> Connection {
            zbus::blocking::connection::Builder::address(self.address.as_str())
                .unwrap()
                .method_timeout(PORTAL_TIMEOUT)
                .build()
                .unwrap()
        }
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    type Calls = std::sync::Arc<Mutex<Vec<String>>>;

    struct FakeInhibit(Calls);

    #[zbus::interface(name = "org.freedesktop.portal.Inhibit")]
    impl FakeInhibit {
        #[expect(clippy::needless_pass_by_value, reason = "D-Bus arguments arrive owned")]
        fn inhibit(
            &self,
            window: &str,
            flags: u32,
            options: HashMap<String, zbus::zvariant::OwnedValue>,
        ) -> OwnedObjectPath {
            let reason =
                options.get("reason").and_then(|v| v.downcast_ref::<String>().ok()).unwrap_or_default();
            self.0.lock().unwrap().push(format!("inhibit window={window:?} flags={flags} reason={reason}"));
            OwnedObjectPath::try_from(REQUEST).unwrap()
        }
    }

    struct FakeRequest(Calls);

    #[zbus::interface(name = "org.freedesktop.portal.Request")]
    impl FakeRequest {
        fn close(&self) {
            self.0.lock().unwrap().push("close".into());
        }
    }

    const REQUEST: &str = "/org/freedesktop/portal/desktop/request/1_1/haul";

    #[test]
    fn the_portal_keeps_it_awake_until_dropped() {
        let Some(bus) = Bus::start() else { return };
        let calls = Calls::default();
        let _portal = zbus::blocking::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .name(PORTAL_INHIBIT.0)
            .unwrap()
            .serve_at(PORTAL_INHIBIT.1, FakeInhibit(calls.clone()))
            .unwrap()
            .serve_at(REQUEST, FakeRequest(calls.clone()))
            .unwrap()
            .build()
            .unwrap();

        let held = portal_keep_awake(bus.connect(), "downloading").unwrap();
        assert_eq!(*calls.lock().unwrap(), ["inhibit window=\"\" flags=4 reason=downloading"]);
        drop(held);
        assert_eq!(calls.lock().unwrap().last().map(String::as_str), Some("close"), "released on drop");
    }

    #[test]
    fn no_portal_is_an_error() {
        let Some(bus) = Bus::start() else { return };
        assert!(portal_keep_awake(bus.connect(), "downloading").is_err());
    }

    #[test]
    fn screensaver_idle_units_follow_the_desktop() {
        assert_eq!(screensaver_idle(5000, "KDE"), Duration::from_secs(5));
        assert_eq!(screensaver_idle(5, "XFCE"), Duration::from_secs(5));
        assert_eq!(screensaver_idle(5, "MATE"), Duration::from_secs(5));
        assert_eq!(screensaver_idle(5000, "ubuntu:KDE"), Duration::from_secs(5));
    }
}
