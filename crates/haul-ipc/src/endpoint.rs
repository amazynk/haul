use std::{
    fs::{File, TryLockError},
    io,
    path::{Path, PathBuf},
};

use crate::sys;

/// Where one Haul instance listens: a private per-user directory holding the socket (or naming
/// the pipe on Windows) and the single-instance lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    dir: PathBuf,
}

impl Endpoint {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// `ipc` in the portable or `$HAUL_HOME` directory, else the platform runtime directory
    /// (data directory if none).
    pub fn from_env() -> io::Result<Self> {
        if let Some(home) = haul_platform::paths::Paths::isolated_home() {
            return Ok(Self::new(home.join("ipc")));
        }
        // A Flatpak sandbox shares only its own runtime directory with the host. Snap needs no
        // special case: snapd already points XDG_RUNTIME_DIR at the snap's shared directory.
        if let (Some(app), Some(runtime)) =
            (std::env::var_os("FLATPAK_ID"), std::env::var_os("XDG_RUNTIME_DIR"))
        {
            return Ok(Self::flatpak(Path::new(&runtime), &app.to_string_lossy()));
        }
        let dirs = directories::ProjectDirs::from("", "", "Haul")
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home directory"))?;
        let base = dirs.runtime_dir().unwrap_or_else(|| dirs.data_dir());
        Ok(Self::new(base.join("ipc")))
    }

    /// Where a native host inside the snap `name` looks, given the user's runtime directory.
    pub fn snap(runtime: &Path, name: &str) -> Self {
        Self::new(runtime.join(format!("snap.{name}")).join("haul/ipc"))
    }

    /// Where a native host inside the Flatpak app `id` looks, given the user's runtime directory.
    pub fn flatpak(runtime: &Path, id: &str) -> Self {
        Self::new(runtime.join("app").join(id).join("haul/ipc"))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Stable for the directory; names things that can't live inside it.
    pub(crate) fn hash(&self) -> u64 {
        self.dir
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
    }

    /// Creates the directory, readable only by this user.
    pub(crate) fn prepare(&self) -> io::Result<()> {
        sys::create_private_dir(&self.dir)
    }

    /// Takes the single-instance lock, held until the file is dropped.
    pub(crate) fn lock(&self) -> io::Result<Option<File>> {
        let file =
            File::options().create(true).truncate(false).write(true).open(self.dir.join("haul.lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }
}
