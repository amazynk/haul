//! Starting Haul in the tray when the user logs in.

use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

/// The flag the login entry passes, so Haul starts in the tray without a window.
pub const BACKGROUND_ARG: &str = "--background";
const APP_ID: &str = "com.amazynk.Haul";

/// Where this install records that it starts at login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Autostart {
    /// An XDG autostart entry (Linux).
    Desktop(PathBuf),
    /// Asked of the Flatpak Background portal, which keeps the entry outside the sandbox; the
    /// marker file remembers what was granted.
    Portal { marker: PathBuf },
    /// The `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` value (Windows).
    Registry,
    /// A launchd agent (macOS).
    LaunchAgent(PathBuf),
}

impl Autostart {
    /// The mechanism for this OS and packaging.
    pub fn current() -> io::Result<Self> {
        if cfg!(windows) {
            return Ok(Self::Registry);
        }
        let home =
            env::var_os("HOME").map(PathBuf::from).ok_or_else(|| io::Error::other("HOME is not set"))?;
        if cfg!(target_os = "macos") {
            return Ok(Self::LaunchAgent(home.join("Library/LaunchAgents").join(format!("{APP_ID}.plist"))));
        }
        let config = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        if in_flatpak() {
            return Ok(Self::Portal { marker: config.join("haul-autostart") });
        }
        Ok(Self::Desktop(config.join("autostart").join(format!("{APP_ID}.desktop"))))
    }

    pub fn is_enabled(&self) -> io::Result<bool> {
        match self {
            Self::Desktop(path) => match fs::read_to_string(path) {
                Ok(text) => Ok(desktop_enabled(&text)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e),
            },
            Self::Portal { marker } | Self::LaunchAgent(marker) => Ok(marker.is_file()),
            Self::Registry => registry::is_enabled(),
        }
    }

    /// Starts `exe --background` at login. `exe` must be a path that outlives updates (the
    /// `AppImage` itself, not its mount).
    pub fn enable(&self, exe: &Path) -> io::Result<()> {
        match self {
            Self::Desktop(path) => write(path, &desktop_entry(exe)),
            Self::Portal { marker } => {
                portal::request(true)?;
                write(marker, "")
            }
            Self::Registry => registry::enable(exe),
            Self::LaunchAgent(path) => write(path, &launch_agent(exe)),
        }
    }

    pub fn disable(&self) -> io::Result<()> {
        match self {
            Self::Desktop(path) | Self::LaunchAgent(path) => remove(path),
            Self::Portal { marker } => {
                portal::request(false)?;
                remove(marker)
            }
            Self::Registry => registry::disable(),
        }
    }

    pub fn set(&self, enabled: bool, exe: &Path) -> io::Result<()> {
        if enabled { self.enable(exe) } else { self.disable() }
    }
}

/// Inside a Flatpak sandbox, where the host's autostart folder and updates are off limits.
pub fn in_flatpak() -> bool {
    cfg!(target_os = "linux") && (env::var_os("FLATPAK_ID").is_some() || Path::new("/.flatpak-info").exists())
}

fn write(path: &Path, contents: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, contents)
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn desktop_enabled(text: &str) -> bool {
    !text.lines().map(str::trim).any(|l| {
        l.eq_ignore_ascii_case("Hidden=true") || l.eq_ignore_ascii_case("X-GNOME-Autostart-enabled=false")
    })
}

fn desktop_entry(exe: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Haul\nComment=Start Haul in the tray\n\
         Exec={} {BACKGROUND_ARG}\nIcon={APP_ID}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
        desktop_quote(&exe.to_string_lossy())
    )
}

/// Quotes an `Exec` argument per the Desktop Entry spec.
pub(crate) fn desktop_quote(arg: &str) -> String {
    let mut out = String::from("\"");
    for c in arg.chars() {
        match c {
            '"' | '`' | '$' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '%' => out.push_str("%%"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

fn launch_agent(exe: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{APP_ID}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{}</string>
		<string>{BACKGROUND_ARG}</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>ProcessType</key>
	<string>Interactive</string>
</dict>
</plist>
"#,
        xml_escape(&exe.to_string_lossy())
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

#[cfg(windows)]
mod registry {
    use std::{io, path::Path};

    use winreg::{RegKey, enums::HKEY_CURRENT_USER};

    use super::BACKGROUND_ARG;

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE: &str = "Haul";

    pub(super) fn is_enabled() -> io::Result<bool> {
        let run = RegKey::predef(HKEY_CURRENT_USER).open_subkey(RUN)?;
        Ok(run.get_value::<String, _>(VALUE).is_ok())
    }

    pub(super) fn enable(exe: &Path) -> io::Result<()> {
        let (run, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN)?;
        run.set_value(VALUE, &format!("\"{}\" {BACKGROUND_ARG}", exe.display()))
    }

    pub(super) fn disable() -> io::Result<()> {
        let run =
            RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN, winreg::enums::KEY_SET_VALUE)?;
        match run.delete_value(VALUE) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

#[cfg(not(windows))]
mod registry {
    use std::{io, path::Path};

    pub(super) fn is_enabled() -> io::Result<bool> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn enable(_exe: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn disable() -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(target_os = "linux")]
mod portal {
    use std::{collections::HashMap, io, sync::mpsc, thread, time::Duration};

    use zbus::{
        blocking::{Connection, Proxy},
        zvariant::{OwnedObjectPath, OwnedValue, Value},
    };

    use super::BACKGROUND_ARG;

    const DEST: &str = "org.freedesktop.portal.Desktop";
    const PATH: &str = "/org/freedesktop/portal/desktop";

    /// Asks the Background portal to add or remove the login entry and waits for its answer
    /// (the user may be shown a dialog).
    pub(super) fn request(autostart: bool) -> io::Result<()> {
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("haul-portal".into())
            .spawn(move || tx.send(ask(autostart).map_err(io::Error::other)))?;
        let granted = rx
            .recv_timeout(Duration::from_secs(120))
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the Background portal didn't answer"))??;
        if granted == autostart {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "starting at login was not allowed"))
        }
    }

    fn ask(autostart: bool) -> zbus::Result<bool> {
        let bus = Connection::session()?;
        let token = format!("haul_autostart_{}", std::process::id());
        let sender =
            bus.unique_name().map_or_else(String::new, |n| n.trim_start_matches(':').replace('.', "_"));
        let handle = format!("{PATH}/request/{sender}/{token}");
        // Subscribe before asking, so a quick answer isn't missed.
        let request = Proxy::new(&bus, DEST, handle.as_str(), "org.freedesktop.portal.Request")?;
        let mut answers = request.receive_signal("Response")?;
        let options: HashMap<&str, Value<'_>> = HashMap::from([
            ("handle_token", Value::from(token.as_str())),
            ("reason", Value::from("Start Haul in the tray when you log in")),
            ("autostart", Value::from(autostart)),
            ("commandline", Value::from(vec!["haul", BACKGROUND_ARG])),
        ]);
        let background = Proxy::new(&bus, DEST, PATH, "org.freedesktop.portal.Background")?;
        let _: OwnedObjectPath = background.call("RequestBackground", &("", options))?;
        let answer =
            answers.next().ok_or_else(|| zbus::Error::Failure("no answer from the portal".into()))?;
        let (code, results): (u32, HashMap<String, OwnedValue>) = answer.body().deserialize()?;
        if code != 0 {
            return Ok(!autostart);
        }
        Ok(results.get("autostart").and_then(|v| bool::try_from(v).ok()).unwrap_or(false))
    }
}

#[cfg(not(target_os = "linux"))]
mod portal {
    use std::io;

    pub(super) fn request(_autostart: bool) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_entry_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let start = Autostart::Desktop(dir.path().join("autostart/com.amazynk.Haul.desktop"));
        assert!(!start.is_enabled().unwrap());
        start.enable(Path::new("/opt/My Apps/Haul-1.0.AppImage")).unwrap();
        assert!(start.is_enabled().unwrap());
        let Autostart::Desktop(path) = &start else { unreachable!() };
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains("Exec=\"/opt/My Apps/Haul-1.0.AppImage\" --background\n"), "{text}");
        start.disable().unwrap();
        assert!(!start.is_enabled().unwrap());
        start.disable().unwrap();
    }

    #[test]
    fn user_disabled_entry_counts_as_off() {
        assert!(desktop_enabled("[Desktop Entry]\nExec=haul\n"));
        assert!(!desktop_enabled("[Desktop Entry]\nHidden=true\n"));
        assert!(!desktop_enabled("[Desktop Entry]\nX-GNOME-Autostart-enabled=false\n"));
    }

    #[test]
    fn exec_quoting() {
        assert_eq!(desktop_quote(r#"/a "b"/$c\d%e"#), r#""/a \"b\"/\$c\\d%%e""#);
    }

    #[test]
    fn launch_agent_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let start = Autostart::LaunchAgent(dir.path().join("LaunchAgents/com.amazynk.Haul.plist"));
        start.enable(Path::new("/Applications/Haul & Co.app/Contents/MacOS/haul")).unwrap();
        assert!(start.is_enabled().unwrap());
        let Autostart::LaunchAgent(path) = &start else { unreachable!() };
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains("<string>/Applications/Haul &amp; Co.app/Contents/MacOS/haul</string>"));
        assert!(text.contains("<key>RunAtLoad</key>\n\t<true/>"));
        start.disable().unwrap();
        assert!(!start.is_enabled().unwrap());
    }
}
