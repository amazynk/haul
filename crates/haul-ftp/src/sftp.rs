use std::{
    fmt, io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{StreamExt as _, stream::FuturesOrdered};
use haul_engine::{Body, Connection, Probe, Source, SourceError, Span, Validator};
use haul_types::{Credentials, Tunnel};
use russh::{
    client::{self, Handle},
    keys::{self, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate, known_hosts},
};
use russh_sftp::{
    client::{RawSftpSession, error::Error as SftpError},
    extensions::LIMITS,
    protocol::{Data, FileAttributes, OpenFlags, StatusCode},
};

use crate::{location::Location, tunnel};

/// Every server must accept reads this large.
const MIN_CHUNK: u32 = 32 << 10;
/// OpenSSH's limit; larger reads come back short.
const MAX_CHUNK: u32 = 255 << 10;
/// Bytes requested ahead of what the engine has read.
const READ_AHEAD: u32 = 4 << 20;

/// How to treat a server whose host key isn't in any `known_hosts` file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TrustPolicy {
    /// Refuse unknown hosts.
    #[default]
    Strict,
    /// Trust on first use, recording the key in this `known_hosts` file.
    AcceptNew(PathBuf),
}

#[derive(Debug, Clone)]
pub struct SftpConfig {
    /// Used when the URL carries no user name.
    pub credentials: Option<Credentials>,
    /// Private keys to offer, in order.
    pub key_files: Vec<PathBuf>,
    /// Unlocks encrypted keys; without it they're skipped, and if nothing else works the
    /// download fails with [`SourceError::Passphrase`].
    pub key_passphrase: Option<String>,
    /// OpenSSH `known_hosts` files to check the server's key against.
    pub known_hosts: Vec<PathBuf>,
    pub trust: TrustPolicy,
    pub connect_timeout: Duration,
    /// Connections go through this proxy.
    pub proxy: Option<Tunnel>,
}

impl Default for SftpConfig {
    fn default() -> Self {
        let ssh = std::env::home_dir().map(|h| h.join(".ssh"));
        let in_ssh = |names: &[&str]| -> Vec<PathBuf> {
            ssh.iter().flat_map(|dir| names.iter().map(|n| dir.join(n))).filter(|p| p.exists()).collect()
        };
        Self {
            credentials: None,
            key_files: in_ssh(&["id_ed25519", "id_ecdsa", "id_rsa"]),
            key_passphrase: None,
            known_hosts: ssh.iter().map(|dir| dir.join("known_hosts")).collect(),
            trust: TrustPolicy::Strict,
            connect_timeout: Duration::from_secs(15),
            proxy: None,
        }
    }
}

/// One remote file over SFTP. Every connection is its own SSH session and TCP stream.
#[derive(Debug)]
pub struct SftpSource {
    loc: Location,
    /// Path as sent to the server; relative paths start in the login directory.
    path: String,
    user: String,
    password: Option<String>,
    keys: Vec<Arc<PrivateKey>>,
    /// Encrypted keys that couldn't be unlocked.
    locked: usize,
    hosts: Arc<HostCheck>,
    ssh: Arc<client::Config>,
    connect_timeout: Duration,
    proxy: Option<Tunnel>,
}

impl SftpSource {
    pub fn new(url: &str, cfg: SftpConfig) -> Result<Self, SourceError> {
        let loc = Location::parse(url, &["sftp"], 22)?;
        let login = loc.login.clone().or(cfg.credentials);
        let user = login
            .as_ref()
            .map(|c| c.user.clone())
            .or_else(|| std::env::var("USER").ok())
            .or_else(|| std::env::var("USERNAME").ok())
            .unwrap_or_else(|| "anonymous".to_owned());
        let password = login.map(|c| c.password).filter(|p| !p.is_empty());
        let loaded: Vec<_> =
            cfg.key_files.iter().map(|p| load_key(p, cfg.key_passphrase.as_deref())).collect();
        let locked = loaded.iter().filter(|k| matches!(k, Key::Locked)).count();
        let keys =
            loaded.into_iter().filter_map(|k| if let Key::Ready(k) = k { Some(Arc::new(*k)) } else { None });
        let keys = keys.collect();
        // `sftp://host/~/file` is relative to the home directory, like OpenSSH's sftp.
        let path = loc.path.strip_prefix("/~/").unwrap_or(&loc.path).to_owned();
        let mut known = cfg.known_hosts;
        if let TrustPolicy::AcceptNew(file) = &cfg.trust {
            known.push(file.clone());
        }
        let hosts = Arc::new(HostCheck { host: loc.host.clone(), port: loc.port, known, trust: cfg.trust });
        let ssh = client::Config {
            window_size: 16 << 20,
            nodelay: true,
            inactivity_timeout: Some(Duration::from_secs(300)),
            ..client::Config::default()
        };
        Ok(Self {
            loc,
            path,
            user,
            password,
            keys,
            locked,
            hosts,
            ssh: Arc::new(ssh),
            connect_timeout: cfg.connect_timeout,
            proxy: cfg.proxy,
        })
    }

    async fn open(&self) -> Result<SftpConn, SourceError> {
        let setup = async {
            let tcp = tunnel::connect(self.proxy.as_ref(), &self.loc.host, self.loc.port).await?;
            tcp.set_nodelay(true)?;
            let client = Client { hosts: Arc::clone(&self.hosts) };
            let mut ssh = client::connect_stream(Arc::clone(&self.ssh), tcp, client)
                .await
                .map_err(SshError::into_source)?;
            self.authenticate(&mut ssh).await?;
            let channel = ssh.channel_open_session().await.map_err(ssh_error)?;
            channel.request_subsystem(true, "sftp").await.map_err(ssh_error)?;
            let cfg = russh_sftp::client::Config { request_timeout_secs: 60, ..Default::default() };
            let raw = RawSftpSession::new_with_config(channel.into_stream(), cfg);
            let version = raw.init().await.map_err(sftp_error)?;
            let mut chunk = MIN_CHUNK;
            if version.extensions.contains_key(LIMITS)
                && let Ok(limits) = raw.limits().await
                && limits.max_read_len > 0
            {
                chunk = u32::try_from(limits.max_read_len).unwrap_or(MAX_CHUNK).clamp(MIN_CHUNK, MAX_CHUNK);
            }
            tracing::debug!(chunk, version = version.version, "SFTP session open");
            Ok::<_, SourceError>(SftpConn {
                ssh,
                raw: Arc::new(raw),
                path: self.path.clone(),
                chunk,
                verified: false,
            })
        };
        tokio::time::timeout(self.connect_timeout, setup)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "SSH connect timed out"))?
    }

    /// Password first when one was given, then each key; any success will do.
    async fn authenticate(&self, ssh: &mut Handle<Client>) -> Result<(), SourceError> {
        if let Some(password) = &self.password
            && ssh.authenticate_password(&self.user, password).await.map_err(ssh_error)?.success()
        {
            return Ok(());
        }
        for key in &self.keys {
            let key = PrivateKeyWithHashAlg::new(Arc::clone(key), None);
            if ssh.authenticate_publickey(&self.user, key).await.map_err(ssh_error)?.success() {
                return Ok(());
            }
        }
        tracing::debug!(
            user = self.user,
            keys = self.keys.len(),
            locked = self.locked,
            "SSH authentication failed"
        );
        Err(if self.locked > 0 { SourceError::Passphrase } else { SourceError::Status(401) })
    }
}

enum Key {
    Ready(Box<PrivateKey>),
    /// Encrypted, and the passphrase (if any) didn't unlock it.
    Locked,
    Unusable,
}

fn load_key(path: &Path, passphrase: Option<&str>) -> Key {
    let skip =
        |e: &dyn std::fmt::Display| tracing::debug!(path = %path.display(), error = %e, "skipping SSH key");
    match keys::load_secret_key(path, None) {
        Ok(key) => Key::Ready(Box::new(key)),
        Err(keys::Error::KeyIsEncrypted) => match passphrase.map(|p| keys::load_secret_key(path, Some(p))) {
            Some(Ok(key)) => Key::Ready(Box::new(key)),
            Some(Err(e)) => {
                skip(&e);
                Key::Locked
            }
            None => Key::Locked,
        },
        Err(e) => {
            skip(&e);
            Key::Unusable
        }
    }
}

impl Source for SftpSource {
    type Conn = SftpConn;

    async fn probe(&self) -> Result<(Probe, SftpConn), SourceError> {
        let conn = self.open().await?;
        let attrs = conn.raw.stat(&self.path).await.map_err(|e| conn.error(e))?.attrs;
        if attrs.is_dir() {
            return Err(SourceError::Protocol(format!("{} is a directory", self.path)));
        }
        let probe = Probe {
            url: self.loc.public.clone(),
            size: attrs.size,
            ranges: true,
            validator: validator(&attrs),
            filename: self.loc.filename.clone(),
        };
        tracing::debug!(size = ?probe.size, validator = ?probe.validator, "SFTP probe");
        Ok((probe, conn))
    }

    async fn connect(&self) -> Result<SftpConn, SourceError> {
        self.open().await
    }
}

fn validator(attrs: &FileAttributes) -> Option<Validator> {
    attrs.mtime.map(|t| Validator::LastModified(t.to_string()))
}

/// Checks server keys against `known_hosts` files, shared by a source's connections.
#[derive(Debug)]
struct HostCheck {
    host: String,
    port: u16,
    known: Vec<PathBuf>,
    trust: TrustPolicy,
}

/// Serialises lookups and appends so parallel connections to a new host record it once.
static KNOWN_HOSTS_LOCK: Mutex<()> = Mutex::new(());

impl HostCheck {
    fn check(&self, key: &PublicKey) -> Result<(), SshError> {
        let _guard = KNOWN_HOSTS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let mut known = false;
        // Keys learned earlier count too, or every new connection would record the key again.
        let learned = match &self.trust {
            TrustPolicy::AcceptNew(file) if !self.known.contains(file) => Some(file),
            _ => None,
        };
        for file in self.known.iter().chain(learned) {
            match known_hosts::check_known_hosts_path(&self.host, self.port, key, file) {
                Ok(found) => known |= found,
                Err(keys::Error::KeyChanged { line }) => {
                    return Err(SshError::HostKey(format!(
                        "host key for {} changed (see {}:{line}); refusing to connect, it may be an attack",
                        self.host,
                        file.display()
                    )));
                }
                Err(e) => tracing::debug!(file = %file.display(), error = %e, "unreadable known_hosts"),
            }
        }
        if known {
            return Ok(());
        }
        let fingerprint = key.fingerprint(keys::HashAlg::Sha256);
        match &self.trust {
            TrustPolicy::Strict => {
                Err(SshError::HostKey(format!("{} is not a known host (key {fingerprint})", self.host)))
            }
            TrustPolicy::AcceptNew(file) => {
                tracing::info!(host = self.host, %fingerprint, "recording new SSH host key");
                known_hosts::learn_known_hosts_path(&self.host, self.port, key, file).map_err(|e| {
                    SshError::HostKey(format!("can't record host key in {}: {e}", file.display()))
                })
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum SshError {
    #[error(transparent)]
    Ssh(#[from] russh::Error),
    #[error("{0}")]
    HostKey(String),
}

impl SshError {
    fn into_source(self) -> SourceError {
        match self {
            Self::Ssh(e) => ssh_error(e),
            Self::HostKey(m) => SourceError::Protocol(m),
        }
    }
}

#[derive(Debug)]
struct Client {
    hosts: Arc<HostCheck>,
}

impl client::Handler for Client {
    type Error = SshError;

    #[expect(clippy::unused_async_trait_impl, reason = "the trait's signature")]
    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, SshError> {
        match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => self.hosts.check(key).map(|()| true),
            PublicKeyOrCertificate::Certificate(_) => {
                Err(SshError::HostKey("SSH host certificates aren't supported".to_owned()))
            }
        }
    }
}

/// One SSH session with an SFTP channel; each fetch opens a file handle.
pub struct SftpConn {
    /// Keeps the session alive.
    ssh: Handle<Client>,
    raw: Arc<RawSftpSession>,
    path: String,
    chunk: u32,
    /// The file's modification time was checked against the validator on this connection.
    verified: bool,
}

impl fmt::Debug for SftpConn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SftpConn")
            .field("path", &self.path)
            .field("chunk", &self.chunk)
            .finish_non_exhaustive()
    }
}

impl SftpConn {
    fn error(&self, e: SftpError) -> SourceError {
        if self.ssh.is_closed() { SourceError::Closed } else { sftp_error(e) }
    }
}

impl Connection for SftpConn {
    type Body = SftpBody;

    async fn fetch(&mut self, span: Span, validator: Option<&Validator>) -> Result<SftpBody, SourceError> {
        if self.ssh.is_closed() {
            return Err(SourceError::Closed);
        }
        if let Some(expected) = validator
            && !self.verified
        {
            let attrs = self.raw.stat(&self.path).await.map_err(|e| self.error(e))?.attrs;
            if self::validator(&attrs).is_some_and(|v| &v != expected) {
                return Err(SourceError::Changed);
            }
            self.verified = true;
        }
        let handle = self
            .raw
            .open(&self.path, OpenFlags::READ, FileAttributes::empty())
            .await
            .map_err(|e| self.error(e))?
            .handle;
        let (next, end) = match span {
            Span::Whole => (0, None),
            Span::Range(r) => (r.start(), Some(r.end())),
        };
        Ok(SftpBody {
            raw: Arc::clone(&self.raw),
            handle: Some(handle),
            next,
            end,
            chunk: self.chunk,
            depth: (READ_AHEAD / self.chunk).clamp(4, 64) as usize,
            reads: FuturesOrdered::new(),
            done: false,
        })
    }

    fn protocol(&self) -> Option<&'static str> {
        Some("SFTP")
    }
}

type Read = Pin<Box<dyn Future<Output = (u64, u32, Result<Data, SftpError>)> + Send>>;

/// Pipelined reads of one open file, never past the end of the requested range.
pub struct SftpBody {
    raw: Arc<RawSftpSession>,
    handle: Option<String>,
    /// Offset of the next read to request.
    next: u64,
    end: Option<u64>,
    chunk: u32,
    depth: usize,
    /// Outstanding reads, in offset order.
    reads: FuturesOrdered<Read>,
    done: bool,
}

impl fmt::Debug for SftpBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SftpBody")
            .field("next", &self.next)
            .field("end", &self.end)
            .field("in_flight", &self.reads.len())
            .finish_non_exhaustive()
    }
}

impl SftpBody {
    fn request_more(&mut self) {
        let Some(handle) = &self.handle else { return };
        while self.reads.len() < self.depth {
            let len = match self.end {
                Some(end) if self.next >= end => return,
                Some(end) => u32::try_from(end - self.next).unwrap_or(u32::MAX).min(self.chunk),
                None => self.chunk,
            };
            let (raw, handle, offset) = (Arc::clone(&self.raw), handle.clone(), self.next);
            self.reads.push_back(Box::pin(async move { (offset, len, raw.read(handle, offset, len).await) }));
            self.next += u64::from(len);
        }
    }
}

impl Body for SftpBody {
    async fn chunk(&mut self) -> Result<Option<Bytes>, SourceError> {
        if self.done {
            return Ok(None);
        }
        self.request_more();
        let Some((offset, len, result)) = self.reads.next().await else {
            self.done = true;
            return Ok(None);
        };
        match result {
            Ok(data) if !data.data.is_empty() => {
                let got = data.data.len() as u64;
                if got < u64::from(len) {
                    // A short read: the server caps read sizes. Re-request the rest at its size.
                    self.chunk = self.chunk.min(u32::try_from(got).unwrap_or(u32::MAX));
                    self.reads = FuturesOrdered::new();
                    self.next = offset + got;
                }
                Ok(Some(Bytes::from(data.data)))
            }
            Ok(_)
            | Err(SftpError::Status(russh_sftp::protocol::Status { status_code: StatusCode::Eof, .. })) => {
                self.done = true;
                if self.end.is_some_and(|end| offset < end) { Err(SourceError::Truncated) } else { Ok(None) }
            }
            Err(e) => {
                self.done = true;
                Err(sftp_error(e))
            }
        }
    }
}

impl Drop for SftpBody {
    fn drop(&mut self) {
        if let (Some(handle), Ok(rt)) = (self.handle.take(), tokio::runtime::Handle::try_current()) {
            let raw = Arc::clone(&self.raw);
            rt.spawn(async move {
                let _ = raw.close(handle).await;
            });
        }
    }
}

fn ssh_error(e: russh::Error) -> SourceError {
    match e {
        russh::Error::IO(e) => SourceError::Io(e),
        russh::Error::Disconnect | russh::Error::HUP | russh::Error::SendError | russh::Error::RecvError => {
            SourceError::Closed
        }
        russh::Error::ConnectionTimeout
        | russh::Error::KeepaliveTimeout
        | russh::Error::InactivityTimeout => SourceError::Stalled,
        other => SourceError::Protocol(format!("SSH: {other}")),
    }
}

fn sftp_error(e: SftpError) -> SourceError {
    match e {
        SftpError::Status(s) => match s.status_code {
            StatusCode::NoSuchFile => SourceError::Status(404),
            StatusCode::PermissionDenied => SourceError::Status(403),
            StatusCode::Eof => SourceError::Truncated,
            StatusCode::NoConnection | StatusCode::ConnectionLost => SourceError::Closed,
            _ => SourceError::Protocol(format!("SFTP: {}", s.error_message)),
        },
        SftpError::Timeout => SourceError::Stalled,
        SftpError::IO(m) => SourceError::Io(io::Error::other(m)),
        other => SourceError::Protocol(format!("SFTP: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use haul_engine::SendSource;

    use super::*;
    use crate::FtpSource;

    fn assert_send<S: SendSource>() {}

    #[test]
    fn sources_are_send() {
        assert_send::<SftpSource>();
        assert_send::<FtpSource>();
    }
}
