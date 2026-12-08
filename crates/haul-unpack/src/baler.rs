//! Discovers Baler and its installer, builds commands and reads their output.
//!
//! baler has no machine-readable output: it exits 0 or 1, prints `archive -> folder  [...]` on
//! success and `baler: ...` errors on stderr, with a hint line when a password is missing or
//! wrong. Its progress bar is only drawn on a terminal, so an unpack shows no percentage.

use std::{
    ffi::{OsStr, OsString},
    fmt,
    path::{Path, PathBuf},
};

/// Flatpak app id of baler's packaging.
pub const FLATPAK_ID: &str = "com.amazynk.Baler";
const LEGACY_FLATPAK_ID: &str = "org.baler.Baler";
/// Baler's package ID in Stockroom and the legacy Suite installer.
pub const SUITE_ID: &str = "baler";

/// How to start a program: the executable and the arguments that come first (`flatpak run …`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

impl Program {
    fn direct(program: PathBuf) -> Self {
        Self { program, args: Vec::new() }
    }

    /// `flatpak-spawn --host <command>`: run on the computer, outside Haul's own Flatpak.
    fn host(spawn: PathBuf, command: &str) -> Self {
        Self { program: spawn, args: ["--host", command].map(Into::into).into() }
    }

    fn flatpak(flatpak: PathBuf, id: &str, command: &str) -> Self {
        let args = [format!("--command={command}"), id.to_owned()];
        Self { program: flatpak, args: std::iter::once("run".into()).chain(args.map(Into::into)).collect() }
    }

    fn with_gui(mut self) -> Self {
        self.args.push("--gui".into());
        self
    }
}

/// Where a baler was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Named in Haul's configuration.
    Configured,
    /// On `PATH`.
    Path,
    /// Installed by Stockroom or Suite.
    Suite,
    /// The Flatpak; it sees only the folders its sandbox allows.
    Flatpak,
    /// An app bundle or installer location (macOS `baler.app`, Windows installer folder).
    App,
    /// On the computer outside Haul's Flatpak, started with `flatpak-spawn --host`; only when
    /// Haul was given the permission (`--talk-name=org.freedesktop.Flatpak`, off by default).
    /// Whether it's there is only known by running it ([`host_check`]).
    Host,
}

/// An installed baler: its command line tool and its window, either of which may be missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Install {
    pub cli: Option<Program>,
    pub gui: Option<Program>,
    pub source: Source,
}

/// The places looked at, so tests can point them at a temporary folder.
#[derive(Debug, Clone, Default)]
pub struct Places {
    /// `PATH`.
    pub path: Option<OsString>,
    pub home: Option<PathBuf>,
    /// `~/.local/share` (or `$XDG_DATA_HOME`), `~/Library/Application Support`, `%LOCALAPPDATA%`.
    pub data: Option<PathBuf>,
    /// The root the system-wide locations hang off (`/` normally).
    pub root: PathBuf,
    /// The OS whose locations apply.
    pub os: Os,
    /// `flatpak-spawn`, when Haul runs as a Flatpak allowed to start programs on the computer.
    pub host_spawn: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Os {
    #[default]
    Linux,
    Macos,
    Windows,
}

impl Os {
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::Macos
        } else {
            Self::Linux
        }
    }

    fn exe(self, name: &str) -> String {
        if self == Self::Windows { format!("{name}.exe") } else { name.to_owned() }
    }
}

impl Places {
    /// This user's real locations.
    pub fn system() -> Self {
        let home = std::env::home_dir();
        let os = Os::current();
        let data = match os {
            Os::Windows => std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
            Os::Macos => home.as_ref().map(|h| h.join("Library/Application Support")),
            Os::Linux => std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| home.as_ref().map(|h| h.join(".local/share"))),
        };
        let root = if os == Os::Windows {
            let drive = std::env::var_os("SystemDrive").unwrap_or_else(|| "C:".into());
            PathBuf::from(format!("{}\\", drive.to_string_lossy()))
        } else {
            PathBuf::from("/")
        };
        let path = std::env::var_os("PATH");
        let host_spawn = (os == Os::Linux && may_spawn_on_host())
            .then(|| {
                let dirs = path.as_deref().map(std::env::split_paths).into_iter().flatten();
                dirs.map(|d| d.join("flatpak-spawn")).find(|p| p.is_file())
            })
            .flatten();
        Self { path, home, data, root, os, host_spawn }
    }

    fn on_path(&self, name: &str) -> Option<PathBuf> {
        let exe = self.os.exe(name);
        std::env::split_paths(self.path.as_deref()?).map(|d| d.join(&exe)).find(|p| p.is_file())
    }

    /// Folders Stockroom (or the earlier Suite installer) keeps its apps in, newest layout first.
    fn suite_app(&self, id: &str) -> Option<PathBuf> {
        let data = self.data.as_ref()?;
        let candidates: Vec<PathBuf> = match self.os {
            Os::Linux => vec![
                data.join("stockroom/apps").join(id).join("current"),
                data.join("suite/apps").join(id).join("current"),
            ],
            Os::Macos => vec![
                data.join("Stockroom/apps").join(id).join("current"),
                data.join("Suite/apps").join(id).join("current"),
            ],
            // `current.txt` names the version folder on its first line.
            Os::Windows => ["Programs/Stockroom", "Programs/Suite"]
                .into_iter()
                .filter_map(|base| {
                    let app = data.join(base).join(id);
                    let pointer = std::fs::read_to_string(app.join("current.txt")).ok()?;
                    let version = pointer.lines().next()?.trim();
                    if version.is_empty() || version.contains(['/', '\\']) || version.contains("..") {
                        return None;
                    }
                    Some(app.join(version))
                })
                .collect(),
        };
        candidates.into_iter().find(|dir| dir.is_dir())
    }

    fn within(&self, dir: &Path, name: &str) -> Option<PathBuf> {
        let exe = self.os.exe(name);
        [dir.join(&exe), dir.join("bin").join(&exe)].into_iter().find(|p| p.is_file())
    }

    /// Stockroom (or the earlier Suite installer), if it's here.
    pub fn suite(&self) -> Option<PathBuf> {
        if let Some(p) = self.on_path("stockroom").or_else(|| self.on_path("suite")) {
            return Some(p);
        }
        let mut candidates = Vec::new();
        match self.os {
            Os::Linux => {
                if let Some(h) = &self.home {
                    candidates.push(h.join(".local/bin/stockroom"));
                    candidates.push(h.join(".local/bin/suite"));
                }
            }
            Os::Macos => {
                if let Some(h) = &self.home {
                    candidates.push(h.join("Applications/Stockroom.app/Contents/MacOS/stockroom"));
                    candidates.push(h.join("Applications/Suite.app/Contents/MacOS/suite"));
                }
                candidates.push(self.root.join("Applications/Stockroom.app/Contents/MacOS/stockroom"));
                candidates.push(self.root.join("Applications/Suite.app/Contents/MacOS/suite"));
            }
            Os::Windows => {
                if let Some(d) = &self.data {
                    candidates.push(d.join("Programs/Stockroom/stockroom.exe"));
                    candidates.push(d.join("Programs/Suite/suite.exe"));
                }
            }
        }
        candidates.into_iter().find(|p| p.is_file())
    }

    fn flatpak(&self) -> Option<(PathBuf, &'static str)> {
        if self.os != Os::Linux {
            return None;
        }
        let roots =
            [self.data.as_ref().map(|d| d.join("flatpak/app")), Some(self.root.join("var/lib/flatpak/app"))];
        let id = [FLATPAK_ID, LEGACY_FLATPAK_ID]
            .into_iter()
            .find(|id| roots.iter().flatten().any(|root| root.join(id).is_dir()))?;
        Some((self.on_path("flatpak")?, id))
    }
}

/// The first baler found: configured, then `PATH`, the installer-managed copy, the app bundle or installer
/// folder, then the Flatpak. A configured path that isn't a file means none.
pub fn find(places: &Places, configured: Option<&Path>) -> Option<Install> {
    let pair = |mut cli: Option<PathBuf>, gui: Option<PathBuf>, source| {
        let mut gui = gui.map(Program::direct);
        // The Windows desktop installer ships the console as baler.com and the window as baler.exe.
        if places.os == Os::Windows
            && let Some(path) = &cli
            && path.file_stem().is_some_and(|n| n.eq_ignore_ascii_case("baler"))
        {
            let (console, window) = (path.with_extension("com"), path.with_extension("exe"));
            if console.is_file() && window.is_file() {
                cli = Some(console);
                gui.get_or_insert_with(|| Program::direct(window).with_gui());
            }
        }
        let cli = cli.map(Program::direct);
        if gui.is_none() && places.os == Os::Macos && source == Source::App {
            gui = cli.clone().map(Program::with_gui);
        }
        (cli.is_some() || gui.is_some()).then_some(Install { cli, gui, source })
    };
    if let Some(path) = configured {
        let gui = path.with_file_name(places.os.exe("baler-gui"));
        return path
            .is_file()
            .then(|| pair(Some(path.to_owned()), gui.is_file().then_some(gui), Source::Configured))
            .flatten();
    }
    let from_dir =
        |dir: &Path, source| pair(places.within(dir, "baler"), places.within(dir, "baler-gui"), source);
    let path = pair(places.on_path("baler"), places.on_path("baler-gui"), Source::Path);
    let suite = || places.suite_app(SUITE_ID).and_then(|d| from_dir(&d, Source::Suite));
    let app = || {
        let dirs: Vec<PathBuf> = match places.os {
            Os::Macos => {
                [places.home.as_ref().map(|h| h.join("Applications")), Some(places.root.join("Applications"))]
                    .into_iter()
                    .flatten()
                    .flat_map(|a| ["Baler.app", "baler.app"].map(|name| a.join(name).join("Contents/MacOS")))
                    .collect()
            }
            Os::Windows => places.data.iter().map(|d| d.join("Programs/baler")).collect(),
            Os::Linux => Vec::new(),
        };
        dirs.iter().find_map(|d| from_dir(d, Source::App))
    };
    let flatpak = || {
        places.flatpak().map(|(f, id)| {
            let cli = Program::flatpak(f.clone(), id, "baler");
            let gui =
                if id == FLATPAK_ID { cli.clone().with_gui() } else { Program::flatpak(f, id, "baler-gui") };
            Install { cli: Some(cli), gui: Some(gui), source: Source::Flatpak }
        })
    };
    let host = || {
        places.host_spawn.clone().map(|spawn| Install {
            cli: Some(Program::host(spawn.clone(), "baler")),
            gui: Some(Program::host(spawn, "baler-gui")),
            source: Source::Host,
        })
    };
    path.or_else(suite).or_else(app).or_else(flatpak).or_else(host)
}

/// Haul runs as a Flatpak that may talk to `org.freedesktop.Flatpak` on the session bus, which
/// `flatpak-spawn --host` needs (`/.flatpak-info`'s `[Session Bus Policy]`).
fn may_spawn_on_host() -> bool {
    std::fs::read_to_string("/.flatpak-info").is_ok_and(|info| allows_host_spawn(&info))
}

fn allows_host_spawn(info: &str) -> bool {
    let mut section = "";
    info.lines().map(str::trim).any(|line| {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name;
            return false;
        }
        section == "Session Bus Policy"
            && line.split_once('=').is_some_and(|(name, policy)| {
                name.trim() == "org.freedesktop.Flatpak" && matches!(policy.trim(), "talk" | "own")
            })
    })
}

/// `flatpak-spawn --host baler --version`: whether a baler is on the computer, for a
/// [`Source::Host`] install. `None` for any other.
pub fn host_check(install: &Install) -> Option<Invocation> {
    let cli = install.cli.as_ref().filter(|_| install.source == Source::Host)?;
    Some(Invocation::of(cli).arg("--version"))
}

impl Install {
    /// A CLI on its own may include the desktop app. A host installation also needs to be reachable.
    pub fn needs_check(&self) -> bool {
        self.source == Source::Host || (self.cli.is_some() && self.gui.is_none())
    }

    /// Checks the advertised interface without opening a window. Older releases use a separate
    /// helper, while CLI-only builds reject the GUI option.
    pub async fn checked(&self, runner: &dyn crate::Runner) -> Option<Self> {
        if let Some(check) = host_check(self)
            && !runner.run(check).await.is_ok_and(|r| r.success)
        {
            return None;
        }
        let mut found = self.clone();
        if let Some(cli) = &self.cli {
            let gui = cli.clone().with_gui();
            if runner.run(Invocation::of(&gui).arg("--help")).await.is_ok_and(|r| r.success) {
                found.gui = Some(gui);
            } else if self.source == Source::Host
                && let Some(legacy) = &self.gui
                && !runner.run(Invocation::of(legacy).arg("--help")).await.is_ok_and(|r| r.success)
            {
                found.gui = None;
            }
        }
        Some(found)
    }
}

/// A password, kept out of logs and command lines.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    pub fn reveal(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(…)")
    }
}

/// One run of a program: arguments, plus environment variables (values may be secret).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(String, Secret)>,
}

impl Invocation {
    fn of(program: &Program) -> Self {
        Self { program: program.program.clone(), args: program.args.clone(), env: Vec::new() }
    }

    fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_owned());
        self
    }
}

/// What to unpack and how.
#[derive(Debug, Clone)]
pub struct Unpack {
    /// The archive, or the first volume of a split set.
    pub archive: PathBuf,
    /// Also unpack archives inside it.
    pub nested: bool,
    pub password: Option<Secret>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandError {
    /// This baler has no command line tool (only its window).
    NoCli,
    /// The Flatpak can't be given a password without putting it on the command line, where
    /// other programs could read it.
    PasswordViaFlatpak,
    /// Nor can a baler started outside Haul's Flatpak: `flatpak-spawn` only passes variables on
    /// its command line.
    PasswordViaHost,
}

impl Install {
    /// `baler x --here [-r] -- ARCHIVE`, the password in `BALER_PASSWORD`. Unpacks next to the
    /// archive: one top-level item lands beside it, several go into a new folder named after it,
    /// and nothing is ever overwritten.
    pub fn unpack(&self, job: &Unpack) -> Result<Invocation, CommandError> {
        let cli = self.cli.as_ref().ok_or(CommandError::NoCli)?;
        if job.password.is_some() && self.source == Source::Flatpak {
            return Err(CommandError::PasswordViaFlatpak);
        }
        if job.password.is_some() && self.source == Source::Host {
            return Err(CommandError::PasswordViaHost);
        }
        let mut run = Invocation::of(cli).arg("x").arg("--here");
        if job.nested {
            run = run.arg("-r");
        }
        run = run.arg("--").arg(&job.archive);
        if let Some(p) = &job.password {
            run.env.push(("BALER_PASSWORD".to_owned(), p.clone()));
        }
        Ok(run)
    }

    /// Opens `archive` in baler's window, if there is one.
    pub fn open(&self, archive: &Path) -> Option<Invocation> {
        self.gui.as_ref().map(|gui| Invocation::of(gui).arg(archive))
    }
}

/// Opens the detected installer's window for Baler.
pub fn suite_install(suite: &Path) -> Invocation {
    Invocation {
        program: suite.to_owned(),
        args: ["install", SUITE_ID, "--ui"].map(Into::into).into(),
        env: Vec::new(),
    }
}

/// How an unpack went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Unpacked, into this file or folder when baler said.
    Done(Option<PathBuf>),
    /// Encrypted, and no password was given.
    PasswordNeeded,
    /// The password given didn't open it (or the data is damaged).
    WrongPassword,
    /// Unpacked except for entries with unsafe names, which were skipped.
    Partly(Option<PathBuf>),
    /// Failed, and why.
    Failed(Problem),
}

/// Why baler couldn't unpack an archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    DiskFull,
    NotArchive,
    Damaged,
    /// It would unpack to more than baler's size limit.
    TooBig,
    /// A kind of archive baler can't unpack yet.
    Unsupported,
    PartMissing,
    NoPermission,
    /// baler said nothing.
    NoReason,
    /// baler's own words.
    Other(String),
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::DiskFull => "The disk is full.",
            Self::NotArchive => "Baler doesn't recognise this file as an archive.",
            Self::Damaged => "The archive is damaged.",
            Self::TooBig => "It would unpack to more than the size limit allows.",
            Self::Unsupported => "Baler can't unpack this kind of archive yet.",
            Self::PartMissing => "A part of the split archive is missing.",
            Self::NoPermission => "Haul isn't allowed to write next to the archive.",
            Self::NoReason => "Baler stopped without saying why.",
            Self::Other(error) => return write!(f, "Baler couldn't unpack it: {error}"),
        })
    }
}

/// Reads baler's exit code and stderr.
pub fn outcome(success: bool, stderr: &str, archive: &Path) -> Outcome {
    let into = stderr.lines().find_map(|l| into_folder(l, archive));
    let has = |s: &str| stderr.contains(s);
    if success {
        return Outcome::Done(into);
    }
    if has("give it with --password") || has("a password is needed") {
        return Outcome::PasswordNeeded;
    }
    if has("check the password given") || has("wrong password") {
        return Outcome::WrongPassword;
    }
    if has("unsafe name") || has("unsafe names") {
        return Outcome::Partly(into);
    }
    let last = stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with("baler:") && !l.starts_with("baler: use ") && !l.starts_with("baler: check "))
        .map(|l| l.trim_start_matches("baler:").trim().to_owned());
    Outcome::Failed(plain_words(last.as_deref().unwrap_or("")))
}

/// The last thing a program said on stderr, for an error message.
pub fn last_line(stderr: &str) -> String {
    stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("it stopped without saying why")
        .to_owned()
}

/// `archive -> folder  [zip]  3 files, …`: the folder.
fn into_folder(line: &str, archive: &Path) -> Option<PathBuf> {
    let rest = line.strip_prefix(archive.to_str()?)?.strip_prefix(" -> ")?;
    let end = rest.rfind("  [").unwrap_or(rest.len());
    Some(PathBuf::from(&rest[..end]))
}

/// What baler's error means.
fn plain_words(error: &str) -> Problem {
    let lower = error.to_ascii_lowercase();
    if lower.contains("no space left") {
        Problem::DiskFull
    } else if lower.contains("unrecognised archive format") {
        Problem::NotArchive
    } else if lower.contains("corrupt") || lower.contains("crc") || lower.contains("checksum") {
        Problem::Damaged
    } else if lower.contains("byte limit") {
        Problem::TooBig
    } else if lower.contains("not supported yet") {
        Problem::Unsupported
    } else if lower.contains("missing") || lower.contains("volume") {
        Problem::PartMissing
    } else if lower.contains("permission denied") {
        Problem::NoPermission
    } else if error.is_empty() {
        Problem::NoReason
    } else {
        Problem::Other(error.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"").unwrap();
    }

    fn places(root: &Path, os: Os) -> Places {
        Places {
            path: Some(root.join("bin").into_os_string()),
            home: Some(root.join("home")),
            data: Some(root.join("data")),
            root: root.join("sys"),
            os,
            host_spawn: None,
        }
    }

    #[test]
    fn nothing_installed() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(find(&places(dir.path(), Os::Linux), None), None);
        assert_eq!(places(dir.path(), Os::Linux).suite(), None);
        assert_eq!(find(&places(dir.path(), Os::Linux), Some(&dir.path().join("nope"))), None);
    }

    #[test]
    fn path_comes_before_the_suite() {
        let dir = tempfile::tempdir().unwrap();
        let p = places(dir.path(), Os::Linux);
        touch(&dir.path().join("data/suite/apps/baler/current/baler"));
        touch(&dir.path().join("data/suite/apps/baler/current/baler-gui"));
        let found = find(&p, None).unwrap();
        assert_eq!(found.source, Source::Suite);
        assert!(found.gui.is_some());
        touch(&dir.path().join("bin/baler"));
        let found = find(&p, None).unwrap();
        assert_eq!((found.source, found.gui), (Source::Path, None));
        assert_eq!(found.cli.unwrap().program, dir.path().join("bin/baler"));
    }

    #[test]
    fn suite_on_windows_follows_its_pointer() {
        let dir = tempfile::tempdir().unwrap();
        let p = places(dir.path(), Os::Windows);
        let app = dir.path().join("data/Programs/Suite/baler");
        touch(&app.join("1.2.0/baler.exe"));
        std::fs::write(app.join("current.txt"), "1.2.0\nbaler-gui.exe\n").unwrap();
        assert_eq!(find(&p, None).unwrap().cli.unwrap().program, app.join("1.2.0/baler.exe"));
        std::fs::write(app.join("current.txt"), "../evil\n").unwrap();
        assert_eq!(find(&p, None), None);
        touch(&dir.path().join("data/Programs/Suite/suite.exe"));
        assert!(p.suite().is_some());
    }

    #[test]
    fn mac_bundle_and_flatpak() {
        let dir = tempfile::tempdir().unwrap();
        let mac_exe = dir.path().join("sys/Applications/Baler.app/Contents/MacOS/baler");
        touch(&mac_exe);
        let mac = find(&places(dir.path(), Os::Macos), None).unwrap();
        assert_eq!(mac.source, Source::App);
        let open = mac.open(Path::new("/d/a.zip")).unwrap();
        assert_eq!(open.program, mac_exe);
        assert_eq!(open.args, ["--gui", "/d/a.zip"].map(OsString::from));
        let p = places(dir.path(), Os::Linux);
        let apps = dir.path().join("data/flatpak/app");
        std::fs::create_dir_all(apps.join(LEGACY_FLATPAK_ID)).unwrap();
        assert_eq!(find(&p, None), None, "no flatpak command");
        touch(&dir.path().join("bin/flatpak"));
        let legacy = find(&p, None).unwrap().open(Path::new("/d/a.zip")).unwrap();
        assert_eq!(
            legacy.args,
            ["run", "--command=baler-gui", LEGACY_FLATPAK_ID, "/d/a.zip"].map(OsString::from)
        );
        std::fs::create_dir_all(apps.join(FLATPAK_ID)).unwrap();
        let found = find(&p, None).unwrap();
        assert_eq!(found.source, Source::Flatpak);
        assert_eq!(
            found.open(Path::new("/d/a.zip")).unwrap().args,
            ["run", "--command=baler", FLATPAK_ID, "--gui", "/d/a.zip"].map(OsString::from)
        );
        let job = Unpack { archive: "/d/a.zip".into(), nested: false, password: None };
        let run = found.unpack(&job).unwrap();
        assert_eq!(
            run.args,
            ["run", "--command=baler", FLATPAK_ID, "x", "--here", "--", "/d/a.zip"].map(OsString::from)
        );
        let locked = Unpack { password: Some(Secret::new("pw")), ..job };
        assert_eq!(found.unpack(&locked), Err(CommandError::PasswordViaFlatpak));
    }

    #[test]
    fn windows_desktop_package_uses_its_console_and_window_executables() {
        let dir = tempfile::tempdir().unwrap();
        let p = places(dir.path(), Os::Windows);
        let app = dir.path().join("data/Programs/baler");
        let (console, window) = (app.join("baler.com"), app.join("baler.exe"));
        touch(&console);
        touch(&window);
        for configured in [None, Some(console.as_path()), Some(window.as_path())] {
            let found = find(&p, configured).unwrap();
            assert_eq!(found.cli.as_ref().unwrap().program, console);
            let open = found.open(Path::new("test.zip")).unwrap();
            assert_eq!(open.program, window);
            assert_eq!(open.args, ["--gui", "test.zip"].map(OsString::from));
        }
    }

    #[test]
    fn command_line_keeps_the_password_out() {
        let install =
            Install { cli: Some(Program::direct("/b/baler".into())), gui: None, source: Source::Path };
        let job =
            Unpack { archive: "/d/-x.7z.001".into(), nested: true, password: Some(Secret::new("hunter2")) };
        let run = install.unpack(&job).unwrap();
        assert_eq!(run.args, ["x", "--here", "-r", "--", "/d/-x.7z.001"].map(OsString::from));
        assert_eq!(run.env[0].0, "BALER_PASSWORD");
        assert!(!format!("{run:?}").contains("hunter2"));
        assert_eq!(install.open(Path::new("/d/a.zip")), None);
        let run = suite_install(Path::new("/s/suite"));
        assert_eq!(run.args, ["install", "baler", "--ui"].map(OsString::from));
    }

    #[test]
    fn reads_what_baler_said() {
        let a = Path::new("/d/x.zip");
        assert_eq!(
            outcome(true, "/d/x.zip -> /d/x  [zip]  3 files, 0 dirs, 0 links, 10 B in 0.01s (1 KiB/s)\n", a),
            Outcome::Done(Some("/d/x".into()))
        );
        assert_eq!(outcome(true, "", a), Outcome::Done(None));
        let needs = "baler: extracting `/d/x.zip`: x.zip is encrypted; a password is needed\nbaler: give it with --password (or set BALER_PASSWORD)\n";
        assert_eq!(outcome(false, needs, a), Outcome::PasswordNeeded);
        let wrong = "baler: extracting `/d/x.zip`: wrong password for a.txt\nbaler: check the password given with --password or BALER_PASSWORD\n";
        assert_eq!(outcome(false, wrong, a), Outcome::WrongPassword);
        let unsafe_ =
            "/d/x.zip -> /d/x  [zip]  1 files\nbaler: skipped 1 entry with an unsafe name or link\n";
        assert_eq!(outcome(false, unsafe_, a), Outcome::Partly(Some("/d/x".into())));
        let full = "baler: extracting `/d/x.zip`: No space left on device (os error 28)\n";
        assert_eq!(outcome(false, full, a), Outcome::Failed(Problem::DiskFull));
        let other = "baler: extracting `/d/x.zip`: something odd\n";
        assert_eq!(
            outcome(false, other, a),
            Outcome::Failed(Problem::Other("extracting `/d/x.zip`: something odd".into()))
        );
        assert_eq!(outcome(false, "", a), Outcome::Failed(Problem::NoReason));
        assert_eq!(Problem::NoReason.to_string(), "Baler stopped without saying why.");
    }

    /// Inside a Flatpak allowed to start programs on the computer, baler there is used through
    /// `flatpak-spawn --host`, after everything Haul can see itself; it can't take a password.
    #[test]
    fn baler_on_the_computer_from_a_flatpak() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = places(dir.path(), Os::Linux);
        assert_eq!(find(&p, None), None);
        let spawn = dir.path().join("bin/flatpak-spawn");
        touch(&spawn);
        p.host_spawn = Some(spawn.clone());
        let found = find(&p, None).unwrap();
        assert_eq!(found.source, Source::Host);
        let check = host_check(&found).unwrap();
        assert_eq!(
            (check.program.as_path(), check.args.as_slice()),
            (spawn.as_path(), ["--host", "baler", "--version"].map(OsString::from).as_slice())
        );
        let job = Unpack { archive: "/d/a.zip".into(), nested: false, password: None };
        assert_eq!(
            found.unpack(&job).unwrap().args,
            ["--host", "baler", "x", "--here", "--", "/d/a.zip"].map(OsString::from)
        );
        assert_eq!(
            found.open(Path::new("/d/a.zip")).unwrap().args,
            ["--host", "baler-gui", "/d/a.zip"].map(OsString::from)
        );
        let locked = Unpack { password: Some(Secret::new("pw")), ..job };
        assert_eq!(found.unpack(&locked), Err(CommandError::PasswordViaHost));
        // One Haul can see itself comes first.
        touch(&dir.path().join("bin/baler"));
        assert_eq!(find(&p, None).unwrap().source, Source::Path);
    }

    #[test]
    fn host_spawn_needs_the_flatpak_permission() {
        let granted = "[Application]\nname=com.amazynk.Haul\n\n[Session Bus Policy]\norg.kde.StatusNotifierWatcher=talk\norg.freedesktop.Flatpak=talk\n";
        assert!(allows_host_spawn(granted));
        let other = "[Application]\nname=com.amazynk.Haul\n[Session Bus Policy]\norg.freedesktop.Notifications=talk\n";
        assert!(!allows_host_spawn(other));
        let elsewhere = "[Context]\norg.freedesktop.Flatpak=talk\n";
        assert!(!allows_host_spawn(elsewhere));
    }

    #[test]
    fn stockroom_is_found_before_legacy_suite() {
        let dir = tempfile::tempdir().unwrap();
        let p = places(dir.path(), Os::Macos);
        let legacy = dir.path().join("sys/Applications/Suite.app/Contents/MacOS/suite");
        touch(&legacy);
        assert_eq!(p.suite(), Some(legacy));
        let stockroom = dir.path().join("sys/Applications/Stockroom.app/Contents/MacOS/stockroom");
        touch(&stockroom);
        assert_eq!(p.suite(), Some(stockroom));

        let baler_in_stockroom = dir.path().join("data/Stockroom/apps/baler/current/baler");
        touch(&baler_in_stockroom);
        let found = find(&p, None).unwrap();
        assert_eq!(found.source, Source::Suite);
        assert_eq!(found.cli.unwrap().program, baler_in_stockroom);
    }
}
