//! A host path that outlives this copy of Haul. An `AppImage`'s mount vanishes when it quits and
//! a Flatpak's `/app/bin` doesn't exist outside its sandbox, so browsers get a stand-in instead.

use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

use crate::{install::copy_host, spool};

/// Haul's Flatpak app ID.
pub const FLATPAK_APP: &str = "com.amazynk.Haul";

const HOST: &str = "haul-native-host";

/// How this copy of Haul is installed, as far as browsers starting the host care.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packaging {
    /// Installed where it stays: browsers run the host in place.
    Plain,
    /// Running from this `AppImage` file.
    AppImage(PathBuf),
    /// Inside the Flatpak with this app ID.
    Flatpak(String),
}

impl Packaging {
    /// Judged from the environment; `host` is the host beside the running app.
    pub fn current(host: &Path) -> Self {
        if !cfg!(target_os = "linux") {
            return Self::Plain;
        }
        if let Some(id) = env::var_os("FLATPAK_ID") {
            return Self::Flatpak(id.to_string_lossy().into_owned());
        }
        let mounted = env::var_os("APPDIR").is_some_and(|dir| host.starts_with(dir));
        match env::var_os("APPIMAGE").map(PathBuf::from) {
            Some(image) if mounted && image.is_file() => Self::AppImage(image),
            _ => Self::Plain,
        }
    }
}

/// The host browsers should start for the running app, set up if needed under the data
/// directory; returns it and the files written.
pub fn registered_host(host: &Path) -> io::Result<(PathBuf, Vec<PathBuf>)> {
    let packaging = Packaging::current(host);
    if packaging == Packaging::Plain {
        return Ok((host.to_owned(), Vec::new()));
    }
    stable_host(&packaging, host, &bin_dir()?, &spool::dir()?)
}

/// Removes what [`registered_host`] set up; returns the files removed.
pub fn remove_registered_host() -> io::Result<Vec<PathBuf>> {
    let bin = bin_dir()?;
    let mut removed = Vec::new();
    for name in [HOST, "haul"] {
        let path = bin.join(name);
        match fs::remove_file(&path) {
            Ok(()) => removed.push(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let _ = fs::remove_dir(&bin);
    Ok(removed)
}

/// `bin` in the data directory (`~/.local/share/haul/bin`, inside a Flatpak its own
/// `~/.var/app/<id>/data/haul/bin`, which is the same path outside).
fn bin_dir() -> io::Result<PathBuf> {
    Ok(haul_platform::paths::Paths::resolve()?.data.join("bin"))
}

/// Puts the stand-in for `host` in `bin`:
/// - `AppImage`: a copy of the host, beside a `haul` script that starts the `AppImage` (the host
///   starts `haul` beside itself when the app isn't running). Refreshed whenever the app runs.
/// - Flatpak: a wrapper runs the host inside the sandbox. After the host exits, the wrapper
///   starts Haul for a queued download or an in-memory retry signaled by `START_FLATPAK`.
pub fn stable_host(
    packaging: &Packaging,
    host: &Path,
    bin: &Path,
    spool: &Path,
) -> io::Result<(PathBuf, Vec<PathBuf>)> {
    let stand_in = bin.join(HOST);
    let mut written = Vec::new();
    match packaging {
        Packaging::Plain => return Ok((host.to_owned(), written)),
        Packaging::AppImage(image) => {
            if copy_host(host, &stand_in)? {
                written.push(stand_in.clone());
            }
            let launcher = bin.join("haul");
            let script = format!(
                "#!/bin/sh\n# Starts the Haul AppImage, for {HOST} beside this.\nexec {} \"$@\"\n",
                sh_quote(image)
            );
            if write_script(&launcher, &script)? {
                written.push(launcher);
            }
        }
        Packaging::Flatpak(id) => {
            let script = format!(
                "#!/bin/sh\n\
                 # Runs Haul's browser host inside its Flatpak, then starts Haul if the host left a\n\
                 # download waiting for it (Haul started inside would die with the host's sandbox).\n\
                 flatpak run --command={HOST} {id} \"$@\"\n\
                 status=$?\n\
                 if [ \"$status\" = {start} ]; then\n\
                 \x20   setsid flatpak run {id} --background </dev/null >/dev/null 2>&1 &\n\
                 \x20   exit 0\n\
                 fi\n\
                 for f in {spool}/*.json; do\n\
                 \x20   if [ -e \"$f\" ]; then\n\
                 \x20       setsid flatpak run {id} --background </dev/null >/dev/null 2>&1 &\n\
                 \x20       break\n\
                 \x20   fi\n\
                 done\n\
                 exit $status\n",
                start = crate::START_FLATPAK,
                id = sh_quote(Path::new(id)),
                spool = sh_quote(spool),
            );
            if write_script(&stand_in, &script)? {
                written.push(stand_in.clone());
            }
        }
    }
    Ok((stand_in, written))
}

/// Writes an executable script unless it already says `text`; returns whether it wrote.
fn write_script(path: &Path, text: &str) -> io::Result<bool> {
    if fs::read_to_string(path).is_ok_and(|old| old == text) {
        return Ok(false);
    }
    let dir = path.parent().ok_or_else(|| io::Error::other("script has no directory"))?;
    fs::create_dir_all(dir)?;
    let temp = dir.join(".script.new");
    fs::write(&temp, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o755))?;
    }
    fs::rename(&temp, path)?;
    Ok(true)
}

fn sh_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

#[cfg(all(test, unix))]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn plain_installs_use_the_host_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join(HOST);
        let (path, written) =
            stable_host(&Packaging::Plain, &host, &dir.path().join("bin"), dir.path()).unwrap();
        assert_eq!((path, written), (host, vec![]));
        assert!(!dir.path().join("bin").exists());
    }

    /// Beside the test binary, since these tests run scripts and `/tmp` may be `noexec`.
    fn exec_dir() -> io::Result<tempfile::TempDir> {
        let exe = env::current_exe()?;
        let dir = exe.parent().ok_or_else(|| io::Error::other("test binary has no folder"))?;
        tempfile::Builder::new().prefix(".haul-test").tempdir_in(dir)
    }

    #[test]
    fn appimage_host_is_copied_beside_a_launcher() {
        let dir = exec_dir().unwrap();
        let mount = dir.path().join("mount");
        fs::create_dir(&mount).unwrap();
        let host = mount.join(HOST);
        fs::write(&host, "#!/bin/sh\necho host v1\n").unwrap();
        let image = dir.path().join("it's Haul.AppImage");
        fs::write(&image, "#!/bin/sh\necho \"image $*\"\n").unwrap();
        make_executable(&image).unwrap();
        let bin = dir.path().join("share/haul/bin");
        let appimage = Packaging::AppImage(image.clone());

        let (path, written) = stable_host(&appimage, &host, &bin, dir.path()).unwrap();
        assert_eq!(path, bin.join(HOST));
        assert_eq!(written, [bin.join(HOST), bin.join("haul")]);
        assert_eq!(fs::read(&path).unwrap(), fs::read(&host).unwrap());
        let started = Command::new(bin.join("haul")).arg("--background").output().unwrap();
        assert_eq!(String::from_utf8(started.stdout).unwrap(), "image --background\n");

        assert_eq!(stable_host(&appimage, &host, &bin, dir.path()).unwrap().1, Vec::<PathBuf>::new());
        fs::write(&host, "#!/bin/sh\necho host v2\n").unwrap();
        assert_eq!(
            stable_host(&appimage, &host, &bin, dir.path()).unwrap().1,
            [bin.join(HOST)],
            "new version"
        );
    }

    #[test]
    fn flatpak_host_is_a_wrapper_that_starts_the_app_for_spooled_downloads() {
        let dir = exec_dir().unwrap();
        let bin = dir.path().join("data/haul/bin");
        let spool = dir.path().join("data/haul/spool");
        let flatpak = Packaging::Flatpak(FLATPAK_APP.into());
        let (wrapper, written) =
            stable_host(&flatpak, Path::new("/app/bin/haul-native-host"), &bin, &spool).unwrap();
        assert_eq!(written, std::slice::from_ref(&wrapper));

        // A fake `flatpak` that logs its arguments and plays the host, spooling on `add`.
        let fake = dir.path().join("fake");
        fs::create_dir(&fake).unwrap();
        let log = dir.path().join("log");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{log}'\n[ \"$5\" = private ] && exit {start}\n[ \"$5\" = add ] && mkdir -p '{spool}' && : > '{spool}/1.json'\nexit 0\n",
            start = crate::START_FLATPAK,
            log = log.display(),
            spool = spool.display()
        );
        fs::write(fake.join("flatpak"), script).unwrap();
        make_executable(&fake.join("flatpak")).unwrap();
        // The production wrapper runs on Linux. Exercise its detached launch on other Unix hosts too.
        fs::write(fake.join("setsid"), "#!/bin/sh\nexec \"$@\"\n").unwrap();
        make_executable(&fake.join("setsid")).unwrap();
        let path = format!("{}:{}", fake.display(), env::var("PATH").unwrap_or_default());
        let run = |arg: &str| {
            let status =
                Command::new(&wrapper).args(["chrome-extension://x/", arg]).env("PATH", &path).status();
            assert!(status.unwrap().success());
        };

        run("ping");
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "run --command=haul-native-host com.amazynk.Haul chrome-extension://x/ ping\n"
        );
        let started = format!("run {FLATPAK_APP} --background\n");
        for request in ["add", "private"] {
            fs::write(&log, "").unwrap();
            run(request);
            for _ in 0..50 {
                if fs::read_to_string(&log).unwrap().ends_with(&started) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(fs::read_to_string(&log).unwrap().ends_with(&started), "{request} did not start Haul");
            if request == "add" {
                fs::remove_file(spool.join("1.json")).unwrap();
            } else {
                assert_eq!(fs::read_dir(&spool).unwrap().count(), 0);
            }
        }
    }

    fn make_executable(path: &Path) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
    }
}
