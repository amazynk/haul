use std::{
    io,
    net::SocketAddr,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use haul_engine::{Body, Connection, Probe, Source, SourceError, Span, Validator};
use haul_types::Checksum;
use rustls::{ClientConfig, pki_types::ServerName};
use tokio::{io::AsyncReadExt, net::TcpStream};
use tokio_rustls::{TlsConnector, client::TlsStream};

use crate::{
    catalog::{Offer, ShareId},
    identity::Fingerprint,
    proto::{Refusal, Request, Response, receive, send},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const CHUNK: u64 = 256 << 10;

pub(crate) type Stream = TlsStream<TcpStream>;

/// Opens a TLS connection; returns the server's certificate fingerprint with it.
pub(crate) async fn connect(
    config: &Arc<ClientConfig>,
    addr: SocketAddr,
) -> io::Result<(Stream, Fingerprint)> {
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connecting to the peer timed out"))??;
    tcp.set_nodelay(true)?;
    let name = ServerName::try_from("haul-lan").map_err(io::Error::other)?;
    let stream = TlsConnector::from(Arc::clone(config)).connect(name, tcp).await?;
    let fingerprint = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(<[_]>::first)
        .map(|cert| Fingerprint::of(cert))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "peer sent no certificate"))?;
    Ok((stream, fingerprint))
}

/// A paired peer as a mirror of one file, for the engine's multi-source download. The engine
/// checks it against the other sources like any mirror.
pub struct PeerSource {
    addr: SocketAddr,
    config: Arc<ClientConfig>,
    offer: Offer,
    url: String,
}

impl std::fmt::Debug for PeerSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerSource")
            .field("addr", &self.addr)
            .field("offer", &self.offer)
            .finish_non_exhaustive()
    }
}

impl PeerSource {
    pub(crate) fn new(addr: SocketAddr, config: Arc<ClientConfig>, offer: Offer, url: String) -> Self {
        Self { addr, config, offer, url }
    }

    pub fn offer(&self) -> &Offer {
        &self.offer
    }

    async fn open(&self) -> Result<PeerConn, SourceError> {
        let (stream, _) = connect(&self.config, self.addr).await?;
        Ok(PeerConn {
            addr: self.addr,
            config: Arc::clone(&self.config),
            id: self.offer.id,
            size: self.offer.size,
            slot: Arc::new(Mutex::new(Some(stream))),
        })
    }
}

impl Source for PeerSource {
    type Conn = PeerConn;

    async fn probe(&self) -> Result<(Probe, PeerConn), SourceError> {
        let probe = Probe {
            url: self.url.clone(),
            size: Some(self.offer.size),
            ranges: true,
            validator: self.offer.validator.clone(),
            filename: self.offer.name.clone(),
        };
        Ok((probe, self.open().await?))
    }

    async fn connect(&self) -> Result<PeerConn, SourceError> {
        self.open().await
    }

    fn checksum(&self) -> Option<Checksum> {
        self.offer.checksum.clone()
    }
}

/// One TLS connection to the peer; a response must be read to the end before it's reused.
pub struct PeerConn {
    addr: SocketAddr,
    config: Arc<ClientConfig>,
    id: ShareId,
    size: u64,
    /// The idle connection, put back by the body once it has been read.
    slot: Arc<Mutex<Option<Stream>>>,
}

impl std::fmt::Debug for PeerConn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerConn").field("addr", &self.addr).field("id", &self.id).finish_non_exhaustive()
    }
}

impl Connection for PeerConn {
    type Body = PeerBody;

    async fn fetch(&mut self, span: Span, validator: Option<&Validator>) -> Result<PeerBody, SourceError> {
        let (start, end) = match span {
            Span::Whole => (0, self.size),
            Span::Range(range) => (range.start(), range.end()),
        };
        let idle = self.slot.lock().unwrap_or_else(PoisonError::into_inner).take();
        let mut stream = match idle {
            Some(stream) => stream,
            None => connect(&self.config, self.addr).await?.0,
        };
        let request = Request::Read { id: self.id, start, end, validator: validator.cloned() };
        send(&mut stream, &request).await?;
        let error = match receive::<Response>(&mut stream).await? {
            Some(Response::Data { len }) => {
                return Ok(PeerBody { stream: Some(stream), left: len, slot: Arc::clone(&self.slot) });
            }
            Some(Response::Error { error }) => error,
            Some(_) => return Err(SourceError::Protocol("unexpected reply from the peer".into())),
            None => return Err(SourceError::Closed),
        };
        match error {
            Refusal::Changed => Err(SourceError::Changed),
            // The peer doesn't have that part yet; it may later.
            Refusal::Unavailable => {
                *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(stream);
                Err(SourceError::Truncated)
            }
            Refusal::Gone => Err(SourceError::Status(404)),
            Refusal::NotPaired => Err(SourceError::Status(403)),
            other => Err(SourceError::Protocol(other.to_string())),
        }
    }

    fn protocol(&self) -> Option<&'static str> {
        Some("LAN")
    }
}

/// Ends early when the peer has only part of the range; the engine fetches the rest elsewhere.
pub struct PeerBody {
    stream: Option<Stream>,
    left: u64,
    slot: Arc<Mutex<Option<Stream>>>,
}

impl std::fmt::Debug for PeerBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerBody").field("left", &self.left).finish_non_exhaustive()
    }
}

impl Body for PeerBody {
    async fn chunk(&mut self) -> Result<Option<Bytes>, SourceError> {
        if self.left == 0 {
            if let Some(stream) = self.stream.take() {
                *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(stream);
            }
            return Ok(None);
        }
        let stream = self.stream.as_mut().ok_or(SourceError::Closed)?;
        let want = self.left.min(CHUNK);
        let mut buf = BytesMut::with_capacity(usize::try_from(want).unwrap_or(usize::MAX));
        let read = stream.take(want).read_buf(&mut buf).await?;
        if read == 0 {
            self.stream = None;
            return Err(SourceError::Truncated);
        }
        self.left -= read as u64;
        Ok(Some(buf.freeze()))
    }
}
