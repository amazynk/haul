use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock},
    time::{Duration, Instant, SystemTime},
};

use bytes::Bytes;
use haul_engine::{Body, Connection, Probe, Source, SourceError, Span, Validator};
use haul_types::{ByteRange, Checksum, Credentials};
use http::{HeaderMap, HeaderValue, Request, Response, StatusCode, Uri, header};
use http_body_util::{BodyExt, Empty};
use hyper::{
    body::Incoming,
    client::conn::{http1, http2},
};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::connect::{
        HttpConnector,
        proxy::{SocksV5, Tunnel},
    },
    rt::{TokioExecutor, TokioTimer},
};
use rustls::pki_types::CertificateDer;
use tower_service::Service as _;
use url::{Position, Url};

use crate::{
    auth::Auth,
    disposition, headers,
    proxy::{Proxies, Proxy, Route},
    quic::{self, H3Send, H3Stream, Quic},
};

/// When to use HTTP/3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Http3 {
    Off,
    /// When the server advertises it via `Alt-Svc` and it turns out at least about as fast as
    /// TCP; otherwise, or if QUIC fails, TCP.
    #[default]
    Auto,
    /// Always, for `https` URLs; fails rather than falling back.
    Only,
}

#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub user_agent: String,
    /// Extra request headers scoped to the original URL's origin.
    pub headers: HeaderMap,
    /// Negotiate HTTP/2 when the server offers it.
    pub http2: bool,
    pub http3: Http3,
    /// DER certificates trusted in addition to the platform's roots.
    pub extra_roots: Vec<Vec<u8>>,
    /// For the whole connection setup: TCP, TLS, proxy and HTTP handshakes.
    pub connect_timeout: Duration,
    /// For a response to start, and for each read of a document fetched whole.
    pub response_timeout: Duration,
    /// A QUIC handshake slower than this falls back to TCP (in `Auto`).
    pub quic_timeout: Duration,
    pub max_redirects: u8,
    /// Login for Basic or Digest auth; credentials in the URL take precedence.
    pub credentials: Option<Credentials>,
    pub proxy: Proxy,
    /// Host (or parent domain) and the proxy to use for it instead.
    pub host_proxies: Vec<(String, Proxy)>,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            user_agent: concat!("Haul/", env!("CARGO_PKG_VERSION")).to_owned(),
            headers: HeaderMap::new(),
            http2: true,
            http3: Http3::Auto,
            extra_roots: Vec::new(),
            connect_timeout: Duration::from_secs(15),
            response_timeout: Duration::from_secs(30),
            quic_timeout: Duration::from_secs(3),
            max_redirects: 10,
            credentials: None,
            proxy: Proxy::None,
            host_proxies: Vec::new(),
        }
    }
}

/// After the last probe byte, how long to wait for the probe's response to end.
const PROBE_DRAIN: Duration = Duration::from_secs(2);
/// In `Auto`, HTTP/3 is kept once its connections, on average, deliver at least this share of
/// what TCP's do, measured over at least `RACE_TCP` and `RACE_QUIC` of streaming.
const RACE_KEEP: f64 = 0.7;
const RACE_TCP: Duration = Duration::from_secs(2);
const RACE_QUIC: Duration = Duration::from_secs(4);
const RACE_BYTES: u64 = 1 << 20;
/// Happy Eyeballs: the other transport starts this long after the preferred one, unless the
/// preferred one fails sooner (RFC 8305's connection attempt delay).
const HEAD_START: Duration = Duration::from_millis(250);
/// QUIC handshakes that lost to TCP without finishing before HTTP/3 is given up on.
const NO_SHOWS: u32 = 2;

/// What we know about the origin's HTTP/3 support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum H3State {
    Unknown,
    /// Offered on this port; in `Auto`, still being compared with TCP.
    Trial(u16),
    Kept(u16),
    Broken,
}

/// HTTP/3 state, shared with connections and bodies so they can measure the race.
#[derive(Debug)]
struct H3 {
    state: H3State,
    tcp: Tally,
    quic: Tally,
    /// While on trial, connections take turns preferring QUIC and TCP, so both get measured.
    quic_turn: bool,
    no_shows: u32,
}

/// Which transport won a connection race.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leg {
    Quic,
    Tcp,
}

/// Bytes and connection-time spent streaming them, summed over connections.
#[derive(Debug, Default, Clone, Copy)]
struct Tally {
    bytes: u64,
    busy: Duration,
}

impl Tally {
    #[expect(clippy::cast_precision_loss, reason = "a rate estimate")]
    fn rate(self) -> f64 {
        self.bytes as f64 / self.busy.as_secs_f64().max(1e-3)
    }

    fn enough(self, busy: Duration) -> bool {
        self.busy >= busy && self.bytes >= RACE_BYTES
    }
}

impl H3 {
    /// Keep HTTP/3, or not, once both sides have been measured long enough.
    fn verdict(&self) -> Option<bool> {
        (self.tcp.enough(RACE_TCP) && self.quic.enough(RACE_QUIC))
            .then(|| self.quic.rate() >= RACE_KEEP * self.tcp.rate())
    }
}

fn lock(h3: &Mutex<H3>) -> MutexGuard<'_, H3> {
    h3.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One remote file over HTTP(S). Every connection is a separate TCP stream or QUIC connection.
#[derive(Debug)]
pub struct HttpSource {
    cfg: Arc<HttpConfig>,
    /// Final URL once redirects are resolved.
    url: RwLock<Url>,
    connector: HttpsConnector<HttpConnector>,
    tls: rustls::ClientConfig,
    proxies: Proxies,
    auth: Arc<Auth>,
    quic: Option<Quic>,
    h3: Arc<Mutex<H3>>,
    /// What the probe learned besides the `Probe` itself.
    learned: RwLock<Learned>,
}

#[derive(Debug, Default)]
struct Learned {
    checksum: Option<Checksum>,
    content_type: Option<String>,
}

impl HttpSource {
    pub fn new(url: &str, cfg: HttpConfig) -> Result<Self, SourceError> {
        let mut url = Url::parse(url).map_err(|e| SourceError::Protocol(format!("invalid URL: {e}")))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(SourceError::Protocol(format!("unsupported scheme: {}", url.scheme())));
        }
        // Never sent; also lets several tasks share one document (e.g. a Metalink's files).
        url.set_fragment(None);
        let credentials = take_credentials(&mut url).or_else(|| cfg.credentials.clone());
        let tls = tls_config(&cfg.extra_roots)?;
        let connector = wrap_tls(&tls, cfg.http2, tcp(&cfg));
        let quic = if cfg.http3 == Http3::Off { None } else { Some(Quic::new(tls.clone())?) };
        let offered = quic::remembered(&url);
        Ok(Self {
            proxies: Proxies::new(&cfg.proxy, &cfg.host_proxies),
            auth: Arc::new(Auth::new(credentials, &url)),
            cfg: Arc::new(cfg),
            url: RwLock::new(url),
            connector,
            tls,
            quic,
            h3: Arc::new(Mutex::new(H3 {
                state: offered.map_or(H3State::Unknown, H3State::Trial),
                tcp: Tally::default(),
                quic: Tally::default(),
                quic_turn: false,
                no_shows: 0,
            })),
            learned: RwLock::default(),
        })
    }

    /// The `Content-Type` the probe saw.
    pub fn content_type(&self) -> Option<String> {
        self.learned.read().unwrap_or_else(PoisonError::into_inner).content_type.clone()
    }

    /// Fetches a small document whole, e.g. a Metalink; returns its content type and body.
    pub async fn fetch_document(&self, limit: usize) -> Result<(Option<String>, Bytes), SourceError> {
        let mut url = self.url();
        let idle = self.cfg.response_timeout;
        for _ in 0..=self.cfg.max_redirects {
            let mut conn = self.connect_to(&url).await?;
            let res = conn.send(Span::Whole, None).await?;
            if let Some(next) = redirect(&url, &res)? {
                url = next;
                continue;
            }
            if res.status() != StatusCode::OK {
                return Err(status_error(&res));
            }
            let content_type = text(res.headers(), header::CONTENT_TYPE);
            let mut body = res.into_body();
            let mut data = Vec::new();
            while let Some(chunk) = within(idle, "reading the response", body.chunk()).await? {
                if data.len() + chunk.len() > limit {
                    return Err(SourceError::Protocol(format!("document larger than {limit} bytes")));
                }
                data.extend_from_slice(&chunk);
            }
            return Ok((content_type, Bytes::from(data)));
        }
        Err(SourceError::Redirects)
    }

    pub fn url(&self) -> Url {
        self.url.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    async fn connect_to(&self, url: &Url) -> Result<HttpConn, SourceError> {
        let mut failed = None;
        for hop in self.proxies.routes(url).await {
            let Some(route) = hop else { return self.connect_direct(url).await };
            match Box::pin(self.connect_via(url, &route)).await {
                Ok(conn) => {
                    route.mark_up();
                    return Ok(conn);
                }
                Err(ViaError::Proxy(e)) => {
                    tracing::warn!(proxy = route.key(), error = %e, "proxy unreachable; trying the next choice");
                    route.mark_down();
                    failed = Some(e);
                }
                Err(ViaError::Origin(e)) => return Err(e),
            }
        }
        Err(failed.unwrap_or(SourceError::Closed))
    }

    async fn connect_direct(&self, url: &Url) -> Result<HttpConn, SourceError> {
        let (Some(quic), Some(port), Some(host)) = (&self.quic, self.h3_port(url), url.host_str()) else {
            return Ok(self.direct(url, self.tcp(url).await?));
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let quic_leg = async {
            let only = self.cfg.http3 == Http3::Only;
            let limit = if only { self.cfg.connect_timeout } else { self.cfg.quic_timeout };
            let connected = tokio::time::timeout(limit, quic.connect(host, port)).await;
            connected.unwrap_or(Err(SourceError::Stalled)).map(Sender::H3)
        };
        if self.cfg.http3 == Http3::Only {
            return Ok(self.conn(url, quic_leg.await?, Via::Direct));
        }
        let sender = self.race(Box::pin(quic_leg), Box::pin(self.tcp(url))).await?;
        Ok(self.direct(url, sender))
    }

    /// A connection straight to the origin. One made over TCP before HTTP/3 won the comparison
    /// makes way for QUIC once it has.
    fn direct(&self, url: &Url, sender: Sender) -> HttpConn {
        let yields = self.quic.is_some() && !matches!(lock(&self.h3).state, H3State::Kept(_));
        HttpConn { yields_to_quic: yields, ..self.conn(url, sender, Via::Direct) }
    }

    async fn tcp(&self, url: &Url) -> Result<Sender, SourceError> {
        let tcp = async { handshake(self.connector.clone().call(uri(url)?).await.map_err(io_error)?).await };
        within(self.cfg.connect_timeout, "connecting", Box::pin(tcp)).await
    }

    /// Happy Eyeballs between QUIC and TCP: the preferred transport starts first, the other after
    /// `HEAD_START` or as soon as the first fails, and the first connection up wins. HTTP/3 is
    /// given up on when its handshake fails, or keeps losing without finishing.
    async fn race(
        &self,
        quic: Pin<Box<impl Future<Output = Result<Sender, SourceError>>>>,
        tcp: Pin<Box<impl Future<Output = Result<Sender, SourceError>>>>,
    ) -> Result<Sender, SourceError> {
        let first = {
            let mut h3 = lock(&self.h3);
            let quic_first = match h3.state {
                H3State::Trial(_) => {
                    h3.quic_turn = !h3.quic_turn;
                    h3.quic_turn
                }
                _ => true,
            };
            if quic_first { Leg::Quic } else { Leg::Tcp }
        };
        let (mut quic, mut tcp) = (quic, tcp);
        let diag_t0 = Instant::now();
        let mut quic_started = first == Leg::Quic;
        let mut tcp_started = first == Leg::Tcp;
        let (mut quic_err, mut tcp_err) = (None, None);
        let head_start = tokio::time::sleep(HEAD_START);
        tokio::pin!(head_start);
        let (sender, leg) = loop {
            tokio::select! {
                r = &mut quic, if quic_started && quic_err.is_none() => match r {
                    Ok(sender) => break (sender, Leg::Quic),
                    Err(e) => {
                        eprintln!("DIAG race: quic handshake failed after {:?}: {e}", diag_t0.elapsed());
                        tracing::debug!(error = %e, "HTTP/3 unavailable; using TCP");
                        self.give_up_h3();
                        quic_err = Some(e);
                        tcp_started = true;
                    }
                },
                r = &mut tcp, if tcp_started && tcp_err.is_none() => match r {
                    Ok(sender) => break (sender, Leg::Tcp),
                    Err(e) => {
                        tcp_err = Some(e);
                        quic_started = true;
                    }
                },
                () = &mut head_start, if !(quic_started && tcp_started) => {
                    quic_started = true;
                    tcp_started = true;
                }
            }
            if quic_err.is_some() && tcp_err.is_some() {
                return Err(tcp_err.or(quic_err).unwrap_or(SourceError::Closed));
            }
        };
        let mut h3 = lock(&self.h3);
        eprintln!(
            "DIAG race: first {first:?} won {leg:?} after {:?} quic_started {quic_started} tcp_started {tcp_started} no_shows {} state {:?}",
            diag_t0.elapsed(),
            h3.no_shows,
            h3.state
        );
        match leg {
            Leg::Quic => h3.no_shows = 0,
            Leg::Tcp if quic_started && quic_err.is_none() => {
                h3.no_shows += 1;
                if h3.no_shows >= NO_SHOWS {
                    drop(h3);
                    tracing::debug!("HTTP/3 handshakes keep losing to TCP; using TCP");
                    self.give_up_h3();
                }
            }
            Leg::Tcp => {}
        }
        Ok(sender)
    }

    fn give_up_h3(&self) {
        eprintln!("DIAG give_up_h3");
        lock(&self.h3).state = H3State::Broken;
        quic::forget(&self.url());
    }

    /// Connects through one proxy within the connect timeout, in two steps: reaching the
    /// proxy (and its `CONNECT` or SOCKS handshake), whose failure means trying the next
    /// choice; then TLS and HTTP with the origin, whose failure doesn't. HTTP/3 is never used
    /// through a proxy.
    async fn connect_via(&self, url: &Url, route: &Route) -> Result<HttpConn, ViaError> {
        tracing::debug!(?route, "connecting through proxy");
        let deadline = tokio::time::Instant::now() + self.cfg.connect_timeout;
        let target = uri(url).map_err(ViaError::Origin)?;
        match route.clone() {
            Route::Http { uri: proxy, auth } if url.scheme() == "http" => {
                let io = by(
                    deadline,
                    "connecting to the proxy",
                    Box::pin(async { self.connector.clone().call(proxy).await.map_err(io_error) }),
                );
                let io = io.await.map_err(ViaError::Proxy)?;
                let sender =
                    by(deadline, "connecting", Box::pin(handshake(io))).await.map_err(ViaError::Origin)?;
                Ok(self.conn(url, sender, Via::Forward(auth)))
            }
            Route::Http { uri: proxy, auth } => {
                let inner = wrap_tls(&self.tls, false, tcp(&self.cfg));
                let mut tunnel = Tunnel::new(proxy, inner);
                if let Some(auth) = auth {
                    tunnel = tunnel.with_auth(auth);
                }
                let io = by(
                    deadline,
                    "the proxy tunnel",
                    Box::pin(async { tunnel.call(target.clone()).await.map_err(io_error) }),
                );
                let io = io.await.map_err(ViaError::Proxy)?;
                let tls = wrap_tls(&self.tls, self.cfg.http2, Ready(Some(io)));
                let sender = by(deadline, "connecting", Box::pin(tls_handshake(tls, target)))
                    .await
                    .map_err(ViaError::Origin)?;
                Ok(self.conn(url, sender, Via::Direct))
            }
            Route::Socks5 { uri: proxy, auth, remote_dns } => {
                let mut socks = SocksV5::new(proxy, tcp(&self.cfg)).local_dns(!remote_dns);
                if let Some((user, pass)) = auth {
                    socks = socks.with_auth(user, pass);
                }
                let io = by(
                    deadline,
                    "the SOCKS handshake",
                    Box::pin(async { socks.call(target.clone()).await.map_err(io_error) }),
                );
                let io = io.await.map_err(ViaError::Proxy)?;
                let tls = wrap_tls(&self.tls, self.cfg.http2, Ready(Some(io)));
                let sender = by(deadline, "connecting", Box::pin(tls_handshake(tls, target)))
                    .await
                    .map_err(ViaError::Origin)?;
                Ok(self.conn(url, sender, Via::Direct))
            }
        }
    }

    fn conn(&self, url: &Url, sender: Sender, forward: Via) -> HttpConn {
        tracing::debug!(?sender, "connected");
        HttpConn {
            sender,
            url: url.clone(),
            cfg: Arc::clone(&self.cfg),
            auth: Arc::clone(&self.auth),
            forward,
            h3: Arc::clone(&self.h3),
            yields_to_quic: false,
        }
    }

    /// The UDP port to try HTTP/3 on, if any.
    fn h3_port(&self, url: &Url) -> Option<u16> {
        if url.scheme() != "https" {
            return None;
        }
        match (self.cfg.http3, lock(&self.h3).state) {
            (Http3::Off, _) | (Http3::Auto, H3State::Unknown | H3State::Broken) => None,
            (Http3::Auto, H3State::Trial(port) | H3State::Kept(port)) => Some(port),
            (Http3::Only, _) => url.port_or_known_default(),
        }
    }

    /// Notes an `Alt-Svc` offer so later connections use HTTP/3.
    fn learn_alt_svc(&self, url: &Url, headers: &HeaderMap) {
        let offered = headers.get(header::ALT_SVC).and_then(|v| v.to_str().ok()).and_then(quic::alt_svc_port);
        let mut h3 = lock(&self.h3);
        if let (H3State::Unknown, Some(port)) = (h3.state, offered) {
            tracing::debug!(port, "server offers HTTP/3");
            h3.state = H3State::Trial(port);
            drop(h3);
            quic::remember(url, port);
        }
    }
}

/// Why a connection through a proxy failed.
enum ViaError {
    /// The proxy couldn't be reached, or refused the tunnel.
    Proxy(SourceError),
    /// Past the proxy: TLS or HTTP with the origin.
    Origin(SourceError),
}

/// Fails with a timeout if `work` isn't done by `deadline`.
async fn by<T>(
    deadline: tokio::time::Instant,
    what: &str,
    work: Pin<Box<impl Future<Output = Result<T, SourceError>>>>,
) -> Result<T, SourceError> {
    match tokio::time::timeout_at(deadline, work).await {
        Ok(done) => done,
        Err(_) => Err(SourceError::Io(io::Error::new(io::ErrorKind::TimedOut, format!("{what} timed out")))),
    }
}

/// Starts TLS (if `target` is `https`) over a stream that is already open, then HTTP.
async fn tls_handshake<T>(mut tls: HttpsConnector<Ready<T>>, target: Uri) -> Result<Sender, SourceError>
where
    T: hyper::rt::Read
        + hyper::rt::Write
        + hyper_util::client::legacy::connect::Connection
        + Unpin
        + Send
        + 'static,
{
    handshake(tls.call(target).await.map_err(io_error)?).await
}

/// A connector that hands out one stream that is already open, such as a proxy tunnel.
#[derive(Debug)]
struct Ready<T>(Option<T>);

impl<T> tower_service::Service<Uri> for Ready<T> {
    type Response = T;
    type Error = io::Error;
    type Future = std::future::Ready<io::Result<T>>;

    fn poll_ready(&mut self, _: &mut std::task::Context<'_>) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: Uri) -> Self::Future {
        std::future::ready(self.0.take().ok_or_else(|| io::Error::other("stream already used")))
    }
}

fn tcp(cfg: &HttpConfig) -> HttpConnector {
    let mut http = HttpConnector::new();
    http.enforce_http(false);
    http.set_nodelay(true);
    http.set_connect_timeout(Some(cfg.connect_timeout));
    http.set_happy_eyeballs_timeout(Some(Duration::from_millis(250)));
    http
}

fn wrap_tls<C>(tls: &rustls::ClientConfig, http2: bool, inner: C) -> HttpsConnector<C> {
    let builder = HttpsConnectorBuilder::new().with_tls_config(tls.clone()).https_or_http();
    if http2 {
        builder.enable_all_versions().wrap_connector(inner)
    } else {
        builder.enable_http1().wrap_connector(inner)
    }
}

/// Speaks HTTP/2 if TLS negotiated it, else HTTP/1.1.
async fn handshake<T>(io: T) -> Result<Sender, SourceError>
where
    T: hyper::rt::Read
        + hyper::rt::Write
        + hyper_util::client::legacy::connect::Connection
        + Unpin
        + Send
        + 'static,
{
    if io.connected().is_negotiated_h2() {
        let (sender, conn) = http2::Builder::new(TokioExecutor::new())
            .timer(TokioTimer::new())
            .adaptive_window(true)
            .initial_connection_window_size(32 << 20)
            .initial_stream_window_size(16 << 20)
            // Lets servers send DATA frames this large instead of 16 KiB: each frame is a body
            // chunk with its own trip through hyper and the engine (bench/RESULTS.md).
            .max_frame_size(256 << 10)
            .handshake(io)
            .await
            .map_err(protocol)?;
        tokio::spawn(drive(conn));
        Ok(Sender::H2(sender))
    } else {
        let (sender, conn) = http1::handshake(io).await.map_err(protocol)?;
        tokio::spawn(drive(conn));
        Ok(Sender::H1(sender))
    }
}

fn uri(url: &Url) -> Result<Uri, SourceError> {
    url.as_str().parse().map_err(|e| SourceError::Protocol(format!("{e}")))
}

fn io_error(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> SourceError {
    SourceError::Io(io::Error::other(e))
}

/// Fails with a timeout if `work` takes longer than `limit`.
async fn within<T>(
    limit: Duration,
    what: &str,
    work: impl Future<Output = Result<T, SourceError>>,
) -> Result<T, SourceError> {
    tokio::time::timeout(limit, work).await.unwrap_or_else(|_| {
        Err(SourceError::Io(io::Error::new(io::ErrorKind::TimedOut, format!("{what} timed out"))))
    })
}

/// Moves `user:password@` out of the URL, so it's never sent as part of a request target.
fn take_credentials(url: &mut Url) -> Option<Credentials> {
    if url.username().is_empty() && url.password().is_none() {
        return None;
    }
    let decode = |s: &str| percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned();
    let creds = Credentials::new(decode(url.username()), decode(url.password().unwrap_or_default()));
    let _ = url.set_username("");
    let _ = url.set_password(None);
    Some(creds)
}

fn text(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned)
}

/// The next URL, if `res` redirects.
fn redirect<B>(url: &Url, res: &Response<B>) -> Result<Option<Url>, SourceError> {
    if !res.status().is_redirection() {
        return Ok(None);
    }
    let Some(location) = res.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()) else {
        return Ok(None);
    };
    url.join(location).map(Some).map_err(|e| SourceError::Protocol(format!("bad redirect: {e}")))
}

/// Certificates from PEM text, or a single DER certificate.
pub fn parse_certificates(data: &[u8]) -> Vec<Vec<u8>> {
    use rustls::pki_types::pem::PemObject as _;
    let pem: Vec<_> =
        CertificateDer::pem_slice_iter(data).filter_map(Result::ok).map(|c| c.to_vec()).collect();
    if pem.is_empty() { vec![data.to_vec()] } else { pem }
}

/// Platform roots plus any extras, shared by TCP and QUIC.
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

impl Source for HttpSource {
    type Conn = HttpConn;

    async fn probe(&self) -> Result<(Probe, HttpConn), SourceError> {
        let mut url = self.url();
        for _ in 0..=self.cfg.max_redirects {
            let mut conn = self.connect_to(&url).await?;
            let res = conn.send(Span::Range(ByteRange::up_to(1)), None).await?;
            if let Some(next) = redirect(&url, &res)? {
                url = next;
                continue;
            }
            let probe = describe(&url, &res)?;
            self.learn_alt_svc(&url, res.headers());
            *self.learned.write().unwrap_or_else(PoisonError::into_inner) = Learned {
                checksum: headers::digest(res.headers()),
                content_type: text(res.headers(), header::CONTENT_TYPE),
            };
            if res.status() == StatusCode::PARTIAL_CONTENT {
                // A response that doesn't end leaves the connection unusable; the first request
                // on it then reconnects.
                let _ = tokio::time::timeout(PROBE_DRAIN, res.into_body().drain()).await;
            }
            *self.url.write().unwrap_or_else(PoisonError::into_inner) = url;
            return Ok((probe, conn));
        }
        Err(SourceError::Redirects)
    }

    async fn connect(&self) -> Result<HttpConn, SourceError> {
        self.connect_to(&self.url()).await
    }

    fn checksum(&self) -> Option<Checksum> {
        self.learned.read().unwrap_or_else(PoisonError::into_inner).checksum.clone()
    }
}

/// Probe result from the response to `Range: bytes=0-0`.
fn describe<B>(url: &Url, res: &Response<B>) -> Result<Probe, SourceError> {
    let h = res.headers();
    let (size, ranges) = match res.status() {
        StatusCode::PARTIAL_CONTENT => (headers::content_range(h).and_then(|(_, total)| total), true),
        StatusCode::RANGE_NOT_SATISFIABLE => (headers::content_range(h).and_then(|(_, total)| total), true),
        StatusCode::OK => (headers::content_length(h), false),
        _ => return Err(status_error(res)),
    };
    let filename = h
        .get(header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(disposition::from_header)
        .or_else(|| disposition::from_path(url.path()));
    Ok(Probe { url: url.to_string(), size, ranges, validator: headers::validator(h), filename })
}

/// How requests reach the server.
#[derive(Debug, Clone)]
enum Via {
    /// Directly, or through a tunnel.
    Direct,
    /// To an HTTP proxy in absolute form, with this `Proxy-Authorization`.
    Forward(Option<HeaderValue>),
}

enum Sender {
    H1(http1::SendRequest<Empty<Bytes>>),
    H2(http2::SendRequest<Empty<Bytes>>),
    H3(H3Send),
}

impl std::fmt::Debug for Sender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::H1(_) => "H1",
            Self::H2(_) => "H2",
            Self::H3(_) => "H3",
        };
        f.write_str(name)
    }
}

/// HTTP version of a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    Http1,
    Http2,
    Http3,
}

#[derive(Debug)]
pub struct HttpConn {
    sender: Sender,
    url: Url,
    cfg: Arc<HttpConfig>,
    auth: Arc<Auth>,
    forward: Via,
    h3: Arc<Mutex<H3>>,
    /// A direct TCP connection, closed once HTTP/3 is kept so its slot reconnects over QUIC.
    yields_to_quic: bool,
}

impl HttpConn {
    pub fn version(&self) -> Version {
        match self.sender {
            Sender::H1(_) => Version::Http1,
            Sender::H2(_) => Version::Http2,
            Sender::H3(_) => Version::Http3,
        }
    }

    /// Sends a request, logging in and sending it again if the server asks.
    async fn send(
        &mut self,
        span: Span,
        validator: Option<&Validator>,
    ) -> Result<Response<Raw>, SourceError> {
        let mut res = self.send_once(span, validator).await?;
        // A stale Digest nonce is refreshed once; a second refusal means wrong credentials.
        for _ in 0..2 {
            if res.status() != StatusCode::UNAUTHORIZED {
                break;
            }
            let sent = self.auth.header_known();
            if !self.auth.refused(res.headers(), &self.url, sent) {
                break;
            }
            res.into_body().drain().await;
            res = self.send_once(span, validator).await?;
        }
        Ok(res)
    }

    async fn send_once(
        &mut self,
        span: Span,
        validator: Option<&Validator>,
    ) -> Result<Response<Raw>, SourceError> {
        let req = self.request(span, validator)?;
        let hyper_err = |e: hyper::Error| {
            if e.is_closed() || e.is_canceled() || e.is_incomplete_message() {
                SourceError::Closed
            } else {
                protocol(e)
            }
        };
        let sent = async {
            Ok(match &mut self.sender {
                Sender::H1(s) => {
                    s.ready().await.map_err(|_| SourceError::Closed)?;
                    s.send_request(req).await.map_err(hyper_err)?.map(Raw::Hyper)
                }
                Sender::H2(s) => {
                    s.ready().await.map_err(|_| SourceError::Closed)?;
                    s.send_request(req).await.map_err(hyper_err)?.map(Raw::Hyper)
                }
                Sender::H3(s) => {
                    quic::send(s, req.map(|_| ())).await?.map(|stream| Raw::H3(Box::new(stream)))
                }
            })
        };
        within(self.cfg.response_timeout, "waiting for the response", sent).await
    }

    fn request(
        &self,
        span: Span,
        validator: Option<&Validator>,
    ) -> Result<Request<Empty<Bytes>>, SourceError> {
        let url = &self.url;
        // HTTP/1.1 wants origin-form plus Host; HTTP/2 and 3, and proxies, take the absolute URI.
        let h1 = self.version() == Version::Http1;
        let origin_form = h1 && matches!(self.forward, Via::Direct);
        let target =
            if origin_form { &url[Position::BeforePath..Position::AfterQuery] } else { url.as_str() };
        let mut req = Request::get(target)
            .header(header::USER_AGENT, &self.cfg.user_agent)
            .header(header::ACCEPT, "*/*")
            .header(header::ACCEPT_ENCODING, "identity");
        if h1 {
            req = req.header(header::HOST, &url[Position::BeforeHost..Position::AfterPort]);
        }
        if let Span::Range(range) = span {
            req = req.header(header::RANGE, range.to_header().unwrap_or_default());
            if let Some(value) = validator.and_then(headers::validator_value) {
                req = req.header(header::IF_RANGE, value);
            }
        }
        if let Via::Forward(Some(auth)) = &self.forward {
            req = req.header(header::PROXY_AUTHORIZATION, auth.clone());
        }
        if let Some(auth) = self.auth.header(url) {
            req = req.header(header::AUTHORIZATION, auth);
        }
        let mut req = req.body(Empty::new()).map_err(protocol)?;
        if !self.cfg.headers.is_empty() && self.auth.same_origin(url) {
            req.headers_mut().extend(self.cfg.headers.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        Ok(req)
    }
}

impl HttpConn {
    /// For [`crate::HttpPool`]: GETs `url`, which is on this connection's origin. A redirect
    /// comes back as `Ok(Err(next))`, its body read so the connection can be reused.
    /// The body (with its `Content-Length`, when the server sends one), or where it redirects.
    pub(crate) async fn get_on(
        &mut self,
        url: &Url,
        span: Span,
    ) -> Result<Result<(HttpBody, Option<u64>), Url>, SourceError> {
        self.url = url.clone();
        let res = self.send(span, None).await?;
        if let Some(next) = redirect(url, &res)? {
            res.into_body().drain().await;
            return Ok(Err(next));
        }
        match (res.status(), span) {
            (StatusCode::OK, Span::Whole) | (StatusCode::PARTIAL_CONTENT, Span::Range(_)) => {}
            (StatusCode::OK, Span::Range(_)) => return Err(SourceError::RangeIgnored),
            _ => return Err(status_error(&res)),
        }
        let length = res
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        Ok(Ok((HttpBody { raw: res.into_body(), race: None }, length)))
    }
}

impl Connection for HttpConn {
    type Body = HttpBody;

    async fn fetch(&mut self, span: Span, validator: Option<&Validator>) -> Result<HttpBody, SourceError> {
        let quic = self.version() == Version::Http3;
        let racing = self.cfg.http3 == Http3::Auto && {
            let state = lock(&self.h3).state;
            if quic && state == H3State::Broken {
                // Lost the race to TCP: the caller reconnects, over TCP this time.
                return Err(SourceError::Closed);
            }
            if !quic && self.yields_to_quic && matches!(state, H3State::Kept(_)) {
                return Err(SourceError::Closed);
            }
            matches!(state, H3State::Trial(_))
        };
        let res = self.send(span, validator).await?;
        match (res.status(), span) {
            (StatusCode::OK, Span::Whole) => {}
            (StatusCode::PARTIAL_CONTENT, Span::Range(want)) => {
                let start = headers::content_range(res.headers()).and_then(|(r, _)| r).map(ByteRange::start);
                if start != Some(want.start()) {
                    return Err(SourceError::Protocol(format!(
                        "asked for {want:?}, got Content-Range start {start:?}"
                    )));
                }
            }
            (StatusCode::OK, Span::Range(_)) if validator.is_some() => return Err(SourceError::Changed),
            (StatusCode::OK, Span::Range(_)) => return Err(SourceError::RangeIgnored),
            (StatusCode::RANGE_NOT_SATISFIABLE, _) => return Err(SourceError::Changed),
            _ => return Err(status_error(&res)),
        }
        let race = racing.then(|| Race { h3: Arc::clone(&self.h3), quic, last: Instant::now() });
        Ok(HttpBody { raw: res.into_body(), race })
    }

    fn protocol(&self) -> Option<&'static str> {
        Some(match self.version() {
            Version::Http1 => "HTTP/1.1",
            Version::Http2 => "HTTP/2",
            Version::Http3 => "HTTP/3",
        })
    }
}

/// A response body from any HTTP version.
enum Raw {
    Hyper(Incoming),
    H3(Box<H3Stream>),
}

impl std::fmt::Debug for Raw {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hyper(body) => body.fmt(f),
            Self::H3(_) => f.write_str("H3Stream"),
        }
    }
}

impl Raw {
    async fn chunk(&mut self) -> Result<Option<Bytes>, SourceError> {
        let body = match self {
            Self::Hyper(body) => body,
            Self::H3(stream) => return quic::chunk(stream).await,
        };
        loop {
            match body.frame().await {
                None => return Ok(None),
                Some(Err(e)) if e.is_incomplete_message() => return Err(SourceError::Truncated),
                Some(Err(e)) => return Err(protocol(e)),
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data()
                        && !data.is_empty()
                    {
                        return Ok(Some(data));
                    }
                }
            }
        }
    }

    async fn drain(mut self) {
        while let Ok(Some(_)) = self.chunk().await {}
    }
}

#[derive(Debug)]
pub struct HttpBody {
    raw: Raw,
    /// Set while HTTP/3 and TCP are being compared.
    race: Option<Race>,
}

impl Body for HttpBody {
    async fn chunk(&mut self) -> Result<Option<Bytes>, SourceError> {
        let chunk = self.raw.chunk().await?;
        if let (Some(race), Some(data)) = (&mut self.race, &chunk)
            && !race.record(data.len())
        {
            self.race = None;
        }
        Ok(chunk)
    }
}

/// One response's share of the HTTP/3 race.
#[derive(Debug)]
struct Race {
    h3: Arc<Mutex<H3>>,
    quic: bool,
    last: Instant,
}

impl Race {
    /// Adds a chunk to its transport's tally and decides once both have enough; false once
    /// there's nothing left to measure.
    fn record(&mut self, len: usize) -> bool {
        let now = Instant::now();
        let busy = now.duration_since(std::mem::replace(&mut self.last, now));
        let mut h3 = lock(&self.h3);
        let H3State::Trial(port) = h3.state else { return false };
        let tally = if self.quic { &mut h3.quic } else { &mut h3.tcp };
        tally.bytes += len as u64;
        tally.busy += busy;
        if let Some(keep) = h3.verdict() {
            let (quic, tcp) = (h3.quic.rate(), h3.tcp.rate());
            eprintln!("DIAG verdict keep {keep} quic {quic:.0} {:?} tcp {tcp:.0} {:?}", h3.quic, h3.tcp);
            tracing::debug!(keep, quic, tcp, "HTTP/3 vs TCP, bytes/s per connection");
            h3.state = if keep { H3State::Kept(port) } else { H3State::Broken };
        }
        true
    }
}

fn status_error<B>(res: &Response<B>) -> SourceError {
    match res.status() {
        status @ (StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE) => {
            SourceError::Throttled {
                status: status.as_u16(),
                retry_after: headers::retry_after(res.headers(), SystemTime::now()),
            }
        }
        status => SourceError::Status(status.as_u16()),
    }
}

fn protocol(e: impl std::fmt::Display) -> SourceError {
    SourceError::Protocol(e.to_string())
}

async fn drive<F: Future<Output = Result<(), hyper::Error>>>(conn: F) {
    if let Err(e) = conn.await {
        tracing::trace!(error = %e, "connection ended");
    }
}
