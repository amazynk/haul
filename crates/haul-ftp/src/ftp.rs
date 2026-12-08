use std::{
    fmt, io,
    net::IpAddr,
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::Duration,
};

use bytes::Bytes;
use haul_engine::{Body, Connection, Probe, Source, SourceError, Span, Validator};
use haul_types::{Credentials, Tunnel};
use rustls::pki_types::CertificateDer;
use suppaftp::{
    FtpError, FtpResult, Mode, Status,
    tokio::{AsyncRustlsConnector, AsyncRustlsStream, ImplAsyncFtpStream, TransferStream},
    tokio_rustls::TlsConnector,
    types::{FileType, Response},
};
use tokio::{io::AsyncReadExt as _, net::TcpStream};

use crate::{location::Location, tunnel};

type Ftp = ImplAsyncFtpStream<AsyncRustlsStream>;

const READ_SIZE: usize = 64 << 10;
/// How long finishing or aborting a transfer may take before the control connection is dropped.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct FtpConfig {
    /// Used when the URL carries no user name; anonymous otherwise.
    pub credentials: Option<Credentials>,
    /// DER certificates trusted in addition to the platform's roots (FTPS).
    pub extra_roots: Vec<Vec<u8>>,
    pub connect_timeout: Duration,
    /// Control and data connections go through this proxy.
    pub proxy: Option<Tunnel>,
}

impl Default for FtpConfig {
    fn default() -> Self {
        Self {
            credentials: None,
            extra_roots: Vec::new(),
            connect_timeout: Duration::from_secs(15),
            proxy: None,
        }
    }
}

/// What the probe learned about the server, shared with every connection.
#[derive(Debug, Default)]
struct Learned {
    epsv: OnceLock<bool>,
    size: OnceLock<Option<u64>>,
}

/// One remote file over FTP or explicit FTPS. Every connection is its own control connection.
pub struct FtpSource {
    loc: Location,
    /// Path as sent to the server: relative to the login directory unless the URL used `//`.
    path: String,
    login: Credentials,
    tls: Option<TlsConnector>,
    connect_timeout: Duration,
    learned: Arc<Learned>,
    proxy: Option<Arc<Tunnel>>,
}

impl fmt::Debug for FtpSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FtpSource")
            .field("url", &self.loc.public)
            .field("secure", &self.tls.is_some())
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for FtpConn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FtpConn")
            .field("path", &self.path)
            .field("secure", &self.secure)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for FtpBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FtpBody").field("remaining", &self.remaining).finish_non_exhaustive()
    }
}

impl FtpSource {
    pub fn new(url: &str, cfg: FtpConfig) -> Result<Self, SourceError> {
        let loc = Location::parse(url, &["ftp", "ftps"], 21)?;
        let tls = if loc.scheme == "ftps" {
            Some(TlsConnector::from(Arc::new(tls_config(&cfg.extra_roots)?)))
        } else {
            None
        };
        let login = loc
            .login
            .clone()
            .or(cfg.credentials)
            .unwrap_or_else(|| Credentials::new("anonymous", "anonymous@"));
        let path = loc.path.strip_prefix('/').unwrap_or(&loc.path).to_owned();
        Ok(Self {
            path,
            loc,
            login,
            tls,
            connect_timeout: cfg.connect_timeout,
            learned: Arc::default(),
            proxy: cfg.proxy.map(Arc::new),
        })
    }

    /// A logged-in control connection in binary mode.
    async fn open(&self) -> Result<Ftp, SourceError> {
        let setup = async {
            let tcp = tunnel::connect(self.proxy.as_deref(), &self.loc.host, self.loc.port).await?;
            tcp.set_nodelay(true)?;
            let peer = tcp.peer_addr()?.ip();
            let mut ftp = Ftp::connect_with_stream(tcp).await.map_err(ftp_error)?;
            if let Some(proxy) = &self.proxy {
                ftp = ftp.passive_stream_builder(data_via(Arc::clone(proxy), self.loc.host.clone()));
            }
            if let Some(tls) = &self.tls {
                ftp = ftp
                    .into_secure(AsyncRustlsConnector::from(tls.clone()), &self.loc.host)
                    .await
                    .map_err(ftp_error)?;
            }
            Ok::<_, SourceError>((ftp, peer))
        };
        let (mut ftp, peer) = tokio::time::timeout(self.connect_timeout, setup)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "FTP connect timed out"))??;
        ftp.login(self.login.user.as_str(), self.login.password.as_str()).await.map_err(ftp_error)?;
        ftp.transfer_type(FileType::Binary).await.map_err(ftp_error)?;
        self.set_mode(&mut ftp, peer);
        Ok(ftp)
    }

    fn set_mode(&self, ftp: &mut Ftp, peer: IpAddr) {
        if peer.is_ipv6() || self.learned.epsv.get().copied().unwrap_or(false) {
            ftp.set_mode(Mode::ExtendedPassive);
        } else if self.proxy.is_some() {
            // Data connections already go to the control host (see `data_via`).
            ftp.set_mode(Mode::Passive);
        } else {
            ftp.set_mode(Mode::Passive);
            // Servers behind NAT often advertise a private address; the control peer is reachable.
            ftp.set_passive_nat_workaround(true);
        }
    }

    fn conn(&self, ftp: Ftp) -> FtpConn {
        FtpConn {
            slot: Arc::new(Mutex::new(Some(ftp))),
            path: self.path.clone(),
            learned: Arc::clone(&self.learned),
            verified: false,
            secure: self.tls.is_some(),
        }
    }
}

type DataStream = std::pin::Pin<Box<dyn Future<Output = FtpResult<TcpStream>> + Send + Sync>>;

/// Opens passive data connections through the proxy, to the control connection's host: the
/// address in the server's reply is as seen from the server (or the proxy), not from here.
fn data_via(proxy: Arc<Tunnel>, host: String) -> impl Fn(std::net::SocketAddr) -> DataStream + Send + Sync {
    move |addr| {
        let (proxy, host) = (Arc::clone(&proxy), host.clone());
        Box::pin(async move {
            let tcp =
                tunnel::connect(Some(&proxy), &host, addr.port()).await.map_err(FtpError::ConnectionError)?;
            tcp.set_nodelay(true).map_err(FtpError::ConnectionError)?;
            Ok(tcp)
        })
    }
}

/// Platform roots plus any extras.
fn tls_config(extra_roots: &[Vec<u8>]) -> Result<rustls::ClientConfig, SourceError> {
    let tls_err = |e: rustls::Error| SourceError::Protocol(format!("TLS setup: {e}"));
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = if extra_roots.is_empty() {
        rustls_platform_verifier::Verifier::new(Arc::clone(&provider))
    } else {
        let roots = extra_roots.iter().cloned().map(CertificateDer::from);
        rustls_platform_verifier::Verifier::new_with_extra_roots(roots, Arc::clone(&provider))
    }
    .map_err(tls_err)?;
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(tls_err)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth())
}

impl Source for FtpSource {
    type Conn = FtpConn;

    async fn probe(&self) -> Result<(Probe, FtpConn), SourceError> {
        let mut ftp = self.open().await?;
        let features = ftp.feat().await.unwrap_or_default();
        let has = |name: &str| features.iter().any(|(k, _)| k.eq_ignore_ascii_case(name));
        let epsv = has("EPSV");
        let _ = self.learned.epsv.set(epsv);
        if epsv {
            ftp.set_mode(Mode::ExtendedPassive);
        }
        let ranges = has("REST") || ftp.custom_command("REST 0", &[Status::RequestFilePending]).await.is_ok();
        let size = match ftp.size(&self.path).await {
            Ok(size) => u64::try_from(size).ok(),
            Err(e) => match ftp_error(e) {
                e @ SourceError::Status(401) => return Err(e),
                _ => None,
            },
        };
        let _ = self.learned.size.set(size);
        let validator = mdtm(&mut ftp, &self.path).await;
        tracing::debug!(?size, ranges, epsv, ?validator, "FTP probe");
        let probe = Probe {
            url: self.loc.public.clone(),
            size,
            ranges,
            validator,
            filename: self.loc.filename.clone(),
        };
        Ok((probe, self.conn(ftp)))
    }

    async fn connect(&self) -> Result<FtpConn, SourceError> {
        Ok(self.conn(self.open().await?))
    }
}

async fn mdtm(ftp: &mut Ftp, path: &str) -> Option<Validator> {
    ftp.mdtm(path).await.ok().map(|t| Validator::LastModified(t.to_string()))
}

/// One FTP control connection; transfers run one at a time on fresh data connections.
pub struct FtpConn {
    /// The control connection while idle; a body holds it during a transfer and returns it
    /// only if the transfer ended cleanly.
    slot: Arc<Mutex<Option<Ftp>>>,
    path: String,
    learned: Arc<Learned>,
    /// The file's modification time was checked against the validator on this connection.
    verified: bool,
    secure: bool,
}

impl FtpConn {
    fn take(&self) -> Option<Ftp> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl Connection for FtpConn {
    type Body = FtpBody;

    async fn fetch(&mut self, span: Span, validator: Option<&Validator>) -> Result<FtpBody, SourceError> {
        let mut ftp = self.take().ok_or(SourceError::Closed)?;
        if let Some(expected) = validator
            && !self.verified
        {
            let current = mdtm(&mut ftp, &self.path).await;
            if current.as_ref().is_some_and(|c| c != expected) {
                return Err(SourceError::Changed);
            }
            self.verified = true;
        }
        let (start, limit) = match span {
            Span::Whole => (0, None),
            Span::Range(r) => (r.start(), Some(r.len())),
        };
        let offset =
            usize::try_from(start).map_err(|_| SourceError::Protocol("offset too large".to_owned()))?;
        let _ = ftp.resume_transfer(offset).await;
        let stream = match ftp.retr_as_stream(&self.path).await {
            Ok(stream) => stream,
            Err(e @ FtpError::UnexpectedResponse(_)) => {
                *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(ftp);
                return Err(ftp_error(e));
            }
            Err(e) => return Err(ftp_error(e)),
        };
        let size = self.learned.size.get().copied().flatten();
        let to_eof = match span {
            Span::Whole => true,
            Span::Range(r) => size == Some(r.end()),
        };
        Ok(FtpBody {
            ftp: Some(ftp),
            stream: Some(stream),
            remaining: limit,
            to_eof,
            slot: Arc::clone(&self.slot),
        })
    }

    fn protocol(&self) -> Option<&'static str> {
        Some(if self.secure { "FTPS" } else { "FTP" })
    }
}

/// The data connection of one `RETR`. Dropping it before the end closes the control connection too.
pub struct FtpBody {
    ftp: Option<Ftp>,
    stream: Option<TransferStream<AsyncRustlsStream>>,
    /// Bytes left in the requested range.
    remaining: Option<u64>,
    /// The transfer runs to the end of the file, so the server finishes it by itself.
    to_eof: bool,
    slot: Arc<Mutex<Option<Ftp>>>,
}

impl FtpBody {
    /// Ends the transfer and hands the control connection back if it's still in sync.
    async fn complete(&mut self, eof_seen: bool) -> Result<(), SourceError> {
        let (Some(mut ftp), Some(stream)) = (self.ftp.take(), self.stream.take()) else { return Ok(()) };
        let to_eof = self.to_eof;
        let done = async {
            if eof_seen || to_eof {
                stream.finish().await
            } else {
                // The server would send the rest of the file; stop it and resync the control channel.
                ftp.abort(stream).await?;
                resync(&mut ftp).await
            }
        };
        match tokio::time::timeout(CLEANUP_TIMEOUT, done).await {
            Ok(Ok(())) => {
                *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(ftp);
                Ok(())
            }
            // The server answered, so the control connection is still in step.
            Ok(Err(e @ FtpError::UnexpectedResponse(_))) => {
                *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(ftp);
                Err(ftp_error(e))
            }
            Ok(Err(e)) => {
                tracing::debug!(error = %e, "FTP transfer did not end cleanly");
                Err(ftp_error(e))
            }
            Err(_) => {
                tracing::debug!("FTP transfer cleanup timed out");
                Err(SourceError::Stalled)
            }
        }
    }
}

impl Body for FtpBody {
    async fn chunk(&mut self) -> Result<Option<Bytes>, SourceError> {
        let Some(stream) = self.stream.as_mut() else { return Ok(None) };
        let want = match self.remaining {
            Some(0) => {
                // Everything asked for has arrived; a failed cleanup only costs the connection.
                let _ = self.complete(false).await;
                return Ok(None);
            }
            Some(left) => usize::try_from(left).unwrap_or(usize::MAX).min(READ_SIZE),
            None => READ_SIZE,
        };
        let mut buf = vec![0; want];
        let n = match stream.read(&mut buf).await {
            Ok(n) => n,
            Err(e) => {
                self.stream = None;
                self.ftp = None;
                return Err(SourceError::Io(e));
            }
        };
        if n == 0 {
            if self.remaining.is_some() {
                self.stream = None;
                self.ftp = None;
                return Err(SourceError::Truncated);
            }
            // A whole-file transfer is only complete once the server confirms it.
            return match self.complete(true).await {
                Ok(()) => Ok(None),
                // Some servers only report a missing or unreadable file once the data channel closes.
                Err(e @ SourceError::Status(401 | 404)) => Err(e),
                Err(SourceError::Status(_) | SourceError::Protocol(_)) => Err(SourceError::Truncated),
                Err(e) => Err(e),
            };
        }
        buf.truncate(n);
        if let Some(left) = self.remaining.as_mut() {
            *left -= n as u64;
        }
        Ok(Some(Bytes::from(buf)))
    }
}

/// Servers differ in the order of their replies to `ABOR`; a `NOOP` skips any left over.
async fn resync(ftp: &mut Ftp) -> Result<(), FtpError> {
    match ftp.noop().await {
        Err(FtpError::UnexpectedResponse(r))
            if matches!(r.status, Status::TransferAborted | Status::ClosingDataConnection) =>
        {
            ftp.read_response(Status::CommandOk).await.map(|_| ())
        }
        other => other,
    }
}

fn ftp_error(e: FtpError) -> SourceError {
    match e {
        FtpError::ConnectionError(e) => SourceError::Io(e),
        FtpError::UnexpectedResponse(r) => reply_error(&r),
        FtpError::SecureError(m) => SourceError::Protocol(format!("FTPS: {m}")),
        other => SourceError::Protocol(format!("FTP: {other}")),
    }
}

fn reply_error(r: &Response) -> SourceError {
    let text = String::from_utf8_lossy(&r.body);
    let text = text.trim();
    match r.status.code() {
        // Not logged in / login incorrect / need account.
        530 | 430 | 332 | 532 => SourceError::Status(401),
        // File unavailable (not found, no access).
        550 | 551 | 553 => SourceError::Status(404),
        // Usually "too many connections": the engine caps the pool instead of failing.
        421 => SourceError::Throttled { status: 421, retry_after: None },
        _ => SourceError::Protocol(format!("FTP server replied: {text}")),
    }
}
