//! HTTP/3 over QUIC.

use std::{
    collections::HashMap,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
};

use bytes::{Buf, Bytes};
use h3::error::StreamError;
use haul_engine::SourceError;
use http::{Request, Response};
use quinn::{Endpoint, TransportConfig, VarInt, congestion::BbrConfig, crypto::rustls::QuicClientConfig};

/// How long an `Alt-Svc` offer is remembered for later downloads from the same origin.
const ALT_SVC_TTL: Duration = Duration::from_secs(3600);

/// HTTP/3 ports origins offered recently, so a later download can race QUIC from its first
/// connection instead of learning it again from a TCP response.
static OFFERS: LazyLock<Mutex<HashMap<String, (u16, Instant)>>> = LazyLock::new(Mutex::default);

fn origin(url: &url::Url) -> Option<String> {
    if url.scheme() != "https" {
        return None;
    }
    Some(format!("{}:{}", url.host_str()?, url.port_or_known_default()?))
}

pub(crate) fn remember(url: &url::Url, port: u16) {
    if let Some(origin) = origin(url) {
        OFFERS.lock().unwrap_or_else(PoisonError::into_inner).insert(origin, (port, Instant::now()));
    }
}

pub(crate) fn remembered(url: &url::Url) -> Option<u16> {
    let mut offers = OFFERS.lock().unwrap_or_else(PoisonError::into_inner);
    offers.retain(|_, (_, at)| at.elapsed() < ALT_SVC_TTL);
    offers.get(&origin(url)?).map(|(port, _)| *port)
}

pub(crate) fn forget(url: &url::Url) {
    if let Some(origin) = origin(url) {
        OFFERS.lock().unwrap_or_else(PoisonError::into_inner).remove(&origin);
    }
}

pub(crate) type H3Send = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;
pub(crate) type H3Stream = h3::client::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>;

/// QUIC client shared by one source. Every connection keeps its own congestion state.
#[derive(Debug)]
pub(crate) struct Quic {
    config: quinn::ClientConfig,
    v4: OnceLock<Endpoint>,
    v6: OnceLock<Endpoint>,
}

impl Quic {
    pub(crate) fn new(mut tls: rustls::ClientConfig) -> Result<Self, SourceError> {
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let crypto = QuicClientConfig::try_from(tls).map_err(protocol)?;
        let mut config = quinn::ClientConfig::new(Arc::new(crypto));
        config.transport_config(Arc::new(transport()));
        Ok(Self { config, v4: OnceLock::new(), v6: OnceLock::new() })
    }

    pub(crate) async fn connect(&self, host: &str, port: u16) -> Result<H3Send, SourceError> {
        let addresses = tokio::net::lookup_host((host, port)).await?;
        let conn = haul_engine::connect_addrs(addresses, |addr| async move {
            self.endpoint(addr)?
                .connect_with(self.config.clone(), addr, host)
                .map_err(std::io::Error::other)?
                .await
                .map_err(std::io::Error::other)
        })
        .await?;
        let (mut driver, sender) =
            h3::client::new(h3_quinn::Connection::new(conn)).await.map_err(protocol)?;
        tokio::spawn(async move {
            let closed = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
            tracing::trace!(error = %closed, "h3 connection ended");
        });
        Ok(sender)
    }

    /// One UDP socket per address family, created on first use.
    fn endpoint(&self, addr: SocketAddr) -> std::io::Result<Endpoint> {
        let (slot, any) = if addr.is_ipv4() {
            (&self.v4, SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))
        } else {
            (&self.v6, SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)))
        };
        if let Some(endpoint) = slot.get() {
            return Ok(endpoint.clone());
        }
        let endpoint = Endpoint::client(any)?;
        Ok(slot.get_or_init(|| endpoint).clone())
    }
}

/// Tuned for bulk transfer: large flow-control windows and BBR.
fn transport() -> TransportConfig {
    let mut t = TransportConfig::default();
    t.stream_receive_window(VarInt::from_u32(16 << 20))
        .receive_window(VarInt::from_u32(32 << 20))
        .congestion_controller_factory(Arc::new(BbrConfig::default()))
        .keep_alive_interval(Some(Duration::from_secs(10)))
        .max_idle_timeout(Some(VarInt::from_u32(30_000).into()));
    t
}

pub(crate) async fn send(sender: &mut H3Send, req: Request<()>) -> Result<Response<H3Stream>, SourceError> {
    let mut stream = sender.send_request(req).await.map_err(stream_error)?;
    stream.finish().await.map_err(stream_error)?;
    let res = stream.recv_response().await.map_err(stream_error)?;
    Ok(res.map(|()| stream))
}

pub(crate) async fn chunk(stream: &mut H3Stream) -> Result<Option<Bytes>, SourceError> {
    while let Some(mut buf) = stream.recv_data().await.map_err(stream_error)? {
        if buf.has_remaining() {
            return Ok(Some(buf.copy_to_bytes(buf.remaining())));
        }
    }
    Ok(None)
}

/// The `h3` port from an `Alt-Svc` value, if offered on the same host.
pub(crate) fn alt_svc_port(value: &str) -> Option<u16> {
    value.split(',').find_map(|entry| {
        let (proto, rest) = entry.trim().split_once('=')?;
        let authority = rest.split(';').next()?.trim().trim_matches('"');
        (proto == "h3").then(|| authority.strip_prefix(':')?.parse().ok()).flatten()
    })
}

fn stream_error(e: StreamError) -> SourceError {
    match e {
        StreamError::ConnectionError { .. } | StreamError::RemoteClosing { .. } => SourceError::Closed,
        e => protocol(e),
    }
}

fn protocol(e: impl std::fmt::Display) -> SourceError {
    SourceError::Protocol(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_same_host_h3() {
        assert_eq!(alt_svc_port(r#"h3=":443"; ma=86400, h3-29=":443""#), Some(443));
        assert_eq!(alt_svc_port(r#"h2=":443", h3=":8443""#), Some(8443));
        assert_eq!(alt_svc_port(r#"h3="other.example:443""#), None);
        assert_eq!(alt_svc_port("clear"), None);
    }
}
