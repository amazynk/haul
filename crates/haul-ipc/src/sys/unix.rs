use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use tokio::net::{UnixListener, UnixStream};

use crate::Endpoint;

pub(crate) type ServerStream = UnixStream;
pub(crate) type ClientStream = UnixStream;

pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    // Fails unless we own it, so nobody else can swap the socket.
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

const MAX_SOCKET_PATH: usize = 100;

/// Keep the established socket location in the per-user runtime directory for deep paths.
fn socket_path(endpoint: &Endpoint) -> PathBuf {
    let path = endpoint.dir().join("haul.sock");
    if path.as_os_str().len() <= MAX_SOCKET_PATH {
        return path;
    }
    let base = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) => PathBuf::from(dir),
        // Per-user on macOS.
        None if cfg!(target_os = "macos") => std::env::temp_dir(),
        None => return path,
    };
    base.join(format!("haul-{:016x}", endpoint.hash())).join("haul.sock")
}

/// A Linux headless session may have no per-user runtime directory. Address the socket through
/// an open parent directory in that case. The caller keeps the descriptor alive through connect
/// or bind, and the socket file and its permissions stay in the instance's private directory.
fn socket_address(path: &Path) -> io::Result<(PathBuf, Option<fs::File>)> {
    if path.as_os_str().len() <= MAX_SOCKET_PATH {
        return Ok((path.to_owned(), None));
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;

        let dir = fs::File::open(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        let short = PathBuf::from(format!("/proc/self/fd/{}/haul.sock", dir.as_raw_fd()));
        Ok((short, Some(dir)))
    }
    #[cfg(not(target_os = "linux"))]
    Err(io::Error::other(format!("{} is too long for a socket", path.display())))
}

#[derive(Debug)]
pub(crate) struct RawListener {
    inner: UnixListener,
    path: PathBuf,
    uid: u32,
}

impl RawListener {
    /// The caller holds the instance lock, so a socket file left behind is stale.
    pub(crate) fn bind(endpoint: &Endpoint) -> io::Result<Self> {
        let path = socket_path(endpoint);
        if let Some(dir) = path.parent() {
            create_private_dir(dir)?;
        }
        match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let (address, _dir) = socket_address(&path)?;
        let inner = UnixListener::bind(address)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let uid = fs::metadata(endpoint.dir())?.uid();
        Ok(Self { inner, path, uid })
    }

    /// Next connection from this user; others are dropped.
    pub(crate) async fn accept(&mut self) -> io::Result<ServerStream> {
        loop {
            let (stream, _) = self.inner.accept().await?;
            if stream.peer_cred().is_ok_and(|cred| cred.uid() == self.uid) {
                return Ok(stream);
            }
        }
    }
}

impl Drop for RawListener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(crate) async fn connect(endpoint: &Endpoint) -> io::Result<ClientStream> {
    let (address, _dir) = socket_address(&socket_path(endpoint))?;
    UnixStream::connect(address).await
}
