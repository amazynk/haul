//! Where Haul keeps its data. Resolved once at startup; nothing else looks up OS directories.

use std::{
    io,
    path::{Path, PathBuf},
};

/// A file with this name beside the executable makes the install portable.
pub const PORTABLE_MARKER: &str = "portable";

/// Whether a saved download is still at its recorded path. A multi-file torrent can be a folder.
pub fn saved_output_exists(path: &Path, allow_folder: bool) -> io::Result<bool> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.is_file() || (allow_folder && meta.is_dir())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// Config, state database, torrents and the IPC socket.
    pub data: PathBuf,
    /// Default download folder.
    pub downloads: PathBuf,
    /// How the paths were chosen.
    pub mode: Mode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The OS's per-user directories.
    Installed,
    /// `$HAUL_HOME`: an isolated instance (tests, a second profile).
    Home,
    /// A portable copy keeps its data and downloads beside its marker.
    Portable,
}

impl Paths {
    /// Portable mode first, then `$HAUL_HOME`, then the OS directories.
    pub fn resolve() -> io::Result<Self> {
        let exe = std::env::current_exe().ok();
        Self::resolve_from(exe.as_deref(), std::env::var_os("HAUL_HOME").map(PathBuf::from))
    }

    /// [`Self::resolve`] for a given executable and `$HAUL_HOME`.
    pub fn resolve_from(exe: Option<&Path>, home: Option<PathBuf>) -> io::Result<Self> {
        if let Some(dir) = exe.and_then(portable_dir) {
            return Ok(Self {
                data: dir.join("data"),
                downloads: dir.join("downloads"),
                mode: Mode::Portable,
            });
        }
        // Never the working directory: in a Flatpak that's a tmpfs, gone on exit.
        let downloads = || {
            directories::UserDirs::new()
                .and_then(|u| u.download_dir().map(Path::to_owned))
                .or_else(|| directories::BaseDirs::new().map(|b| b.home_dir().join("Downloads")))
                .unwrap_or_else(std::env::temp_dir)
                .join("Haul")
        };
        if let Some(home) = home {
            return Ok(Self { downloads: downloads(), data: home, mode: Mode::Home });
        }
        let dirs = directories::ProjectDirs::from("", "", "Haul")
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home directory"))?;
        Ok(Self { data: dirs.data_dir().to_owned(), downloads: downloads(), mode: Mode::Installed })
    }

    /// Where an instance confined to its own directory keeps everything, if this one is:
    /// portable, or `$HAUL_HOME`. Such instances don't take over browsers or file types.
    pub fn isolated_home() -> Option<PathBuf> {
        std::env::current_exe()
            .ok()
            .and_then(|exe| portable_dir(&exe).map(|root| root.join("data")))
            .or_else(|| std::env::var_os("HAUL_HOME").map(PathBuf::from))
    }

    pub fn isolated(&self) -> bool {
        self.mode != Mode::Installed
    }
}

/// The traditional marker sits beside Haul. Velopack keeps its marker above
/// `current/haul.exe` so a portable update can replace `current` and retain the user's files.
fn portable_dir(exe: &Path) -> Option<&Path> {
    let dir = exe.parent()?;
    if dir.join(PORTABLE_MARKER).is_file() {
        return Some(dir);
    }
    let root = dir.parent()?;
    (dir.file_name()?.eq_ignore_ascii_case("current") && root.join(".portable").is_file()).then_some(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_marker_wins() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("haul");
        let home = dir.path().join("home");
        let isolated = Paths::resolve_from(Some(&exe), Some(home.clone())).unwrap();
        assert_eq!((isolated.data, isolated.mode), (home.clone(), Mode::Home));
        std::fs::write(dir.path().join(PORTABLE_MARKER), "").unwrap();
        let portable = Paths::resolve_from(Some(&exe), Some(home)).unwrap();
        assert_eq!(portable.data, dir.path().join("data"));
        assert_eq!(portable.downloads, dir.path().join("downloads"));
        assert!(portable.isolated());
    }

    #[test]
    fn installed_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let Ok(paths) = Paths::resolve_from(Some(&dir.path().join("haul")), None) else { return };
        assert_eq!(paths.mode, Mode::Installed);
        assert!(!paths.isolated());
    }

    #[test]
    fn velopack_portable_data_survives_replacing_current() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let current = root.join("current");
        std::fs::create_dir(&current).unwrap();
        let exe = current.join("haul.exe");
        let other = root.join("other-profile");
        let paths = || Paths::resolve_from(Some(&exe), Some(other.clone())).unwrap();
        assert_eq!(paths().mode, Mode::Home);
        std::fs::write(root.join(".portable"), "").unwrap();
        assert_eq!(
            paths(),
            Paths { data: root.join("data"), downloads: root.join("downloads"), mode: Mode::Portable }
        );
        std::fs::create_dir(paths().data).unwrap();
        std::fs::write(paths().data.join("saved"), b"keep").unwrap();
        std::fs::rename(&current, root.join("old")).unwrap();
        std::fs::create_dir(&current).unwrap();
        assert_eq!(std::fs::read(paths().data.join("saved")).unwrap(), b"keep");
    }
}
