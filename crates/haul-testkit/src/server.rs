use std::{
    convert::Infallible,
    io,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use futures_util::stream;
use haul_types::ByteRange;
use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Empty, Full, StreamBody, combinators::BoxBody};
use hyper::{body::Frame, service::service_fn};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto,
};
use tokio::{net::TcpListener, task::JoinHandle};

use crate::{
    auth::Login,
    pattern,
    range::{self, Requested},
};

type Body = BoxBody<Bytes, io::Error>;

const CHUNK: u64 = 64 * 1024;
/// How far a throttled response may fall behind its pace and still catch up.
const PACE_SLACK: Duration = Duration::from_millis(200);

/// Ways the server misbehaves. `Default` is a well-behaved server.
#[derive(Debug, Clone, Default)]
#[expect(clippy::struct_excessive_bools, reason = "independent switches")]
pub struct Quirks {
    /// Ignore `Range` and always answer 200 with the full body.
    pub ignore_ranges: bool,
    /// Omit `Content-Length`, forcing chunked transfer.
    pub hide_length: bool,
    /// Per-connection throughput cap in bytes/s.
    pub conn_rate: Option<u64>,
    /// Connection number `n` (in accept order, 0 first) is capped at this many bytes/s instead.
    pub slow_conn: Option<(usize, u64)>,
    /// Answer 503 on connections beyond this many concurrent ones.
    pub max_conns: Option<usize>,
    /// Abort every response after this many body bytes.
    pub reset_after: Option<u64>,
    /// Stop sending (but keep the connection open) after this many body bytes.
    pub stall_after: Option<u64>,
    /// Send every body byte but never end the response (with `hide_length`, the client can't
    /// tell it's complete).
    pub hold_open: bool,
    /// Answer 429 to this many requests first.
    pub reject_first: usize,
    /// Serve this many requests normally before the `reject_first` refusals begin.
    pub pass_first: usize,
    /// `Retry-After` seconds sent with 429 and 503 answers.
    pub retry_after: Option<u64>,
    /// Answer 500 to this many requests (after any `reject_first` ones).
    pub fail_first: usize,
    /// Serve other bytes of the same size, like a bad mirror.
    pub different_content: bool,
    /// Serve other bytes in `[start, end)` of the file only, like a mirror with a damaged copy.
    pub corrupt: Option<(u64, u64)>,
    /// Require this login (401 with a challenge otherwise).
    pub login: Option<Login>,
    /// Extra headers on every file response, e.g. `Repr-Digest`.
    pub headers: Vec<(String, String)>,
    /// Fixed documents served at their paths instead of the file.
    pub documents: Vec<Document>,
    /// Wait this long before each TLS handshake, like a server far away.
    pub handshake_delay: Option<Duration>,
}

/// A fixed response body at one path.
#[derive(Debug, Clone)]
pub struct Document {
    pub path: String,
    pub content_type: String,
    pub body: Bytes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub connections: usize,
    pub peak_concurrent: usize,
    /// Body bytes sent, over every connection.
    pub bytes: u64,
}

#[derive(Debug, Default)]
pub(crate) struct Counters {
    total: AtomicUsize,
    pub(crate) active: AtomicUsize,
    peak: AtomicUsize,
    requests: AtomicUsize,
}

impl Counters {
    /// Counts a new connection; returns whether it's over the limit and its number.
    pub(crate) fn open(&self, file: &File) -> (bool, usize) {
        let active = self.active.fetch_add(1, Ordering::Relaxed) + 1;
        let number = self.total.fetch_add(1, Ordering::Relaxed);
        self.peak.fetch_max(active, Ordering::Relaxed);
        (file.quirks.max_conns.is_some_and(|max| active > max), number)
    }

    /// The refusal, if any, for the next request.
    pub(crate) fn refusal(&self, file: &File, over_limit: bool) -> Option<StatusCode> {
        let n = self.requests.fetch_add(1, Ordering::Relaxed).checked_sub(file.quirks.pass_first);
        let Some(n) = n else { return over_limit.then_some(StatusCode::SERVICE_UNAVAILABLE) };
        if n < file.quirks.reject_first {
            Some(StatusCode::TOO_MANY_REQUESTS)
        } else if n < file.quirks.reject_first + file.quirks.fail_first {
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        } else {
            over_limit.then_some(StatusCode::SERVICE_UNAVAILABLE)
        }
    }
}

#[derive(Debug)]
pub(crate) struct File {
    size: u64,
    etag: HeaderValue,
    quirks: Quirks,
    /// Body bytes sent so far.
    sent: Arc<AtomicU64>,
}

/// Serves one deterministic file of `size` bytes at every path. Stops on drop.
#[derive(Debug)]
pub struct QuirkServer {
    url: String,
    /// CA to trust, for the HTTP/3 server.
    ca: Option<Vec<u8>>,
    counters: Arc<Counters>,
    sent: Arc<AtomicU64>,
    task: JoinHandle<()>,
}

impl QuirkServer {
    /// Plain HTTP/1.1 and h2c over TCP.
    pub async fn start(size: u64, quirks: Quirks) -> io::Result<Self> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let (file, counters) = (File::new(size, quirks)?, Arc::new(Counters::default()));
        let sent = Arc::clone(&file.sent);
        let task = tokio::spawn(accept_loop(listener, file, Arc::clone(&counters)));
        Ok(Self { url: format!("http://{addr}/file.bin"), ca: None, counters, sent, task })
    }

    /// HTTP/1.1 and HTTP/2 over TLS at `https://localhost`, with a certificate signed by `ca_der()`.
    pub async fn start_tls(size: u64, quirks: Quirks) -> io::Result<Self> {
        let (ca, mut tls) = crate::h3::certified()?;
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let (file, counters) = (File::new(size, quirks)?, Arc::new(Counters::default()));
        let sent = Arc::clone(&file.sent);
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let task = tokio::spawn(tls_accept_loop(listener, acceptor, file, Arc::clone(&counters)));
        Ok(Self { url: format!("https://localhost:{port}/file.bin"), ca: Some(ca), counters, sent, task })
    }

    /// HTTP/3 over QUIC at `https://localhost`, with a certificate signed by `ca_der()`.
    pub fn start_h3(size: u64, quirks: Quirks) -> io::Result<Self> {
        let (ca, config) = crate::h3::tls()?;
        let endpoint = crate::h3::bind(config)?;
        let port = endpoint.local_addr()?.port();
        let (file, counters) = (File::new(size, quirks)?, Arc::new(Counters::default()));
        let sent = Arc::clone(&file.sent);
        let task = tokio::spawn(crate::h3::accept_loop(endpoint, file, Arc::clone(&counters)));
        Ok(Self { url: format!("https://localhost:{port}/file.bin"), ca: Some(ca), counters, sent, task })
    }

    pub fn url(&self) -> String {
        self.url.clone()
    }

    pub fn ca_der(&self) -> Option<&[u8]> {
        self.ca.as_deref()
    }

    pub fn stats(&self) -> Stats {
        Stats {
            connections: self.counters.total.load(Ordering::Relaxed),
            peak_concurrent: self.counters.peak.load(Ordering::Relaxed),
            bytes: self.sent.load(Ordering::Relaxed),
        }
    }
}

impl Drop for QuirkServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl File {
    fn new(size: u64, quirks: Quirks) -> io::Result<Arc<Self>> {
        let etag = HeaderValue::try_from(format!("\"haul-{size}\"")).map_err(io::Error::other)?;
        Ok(Arc::new(Self { size, etag, quirks, sent: Arc::default() }))
    }
}

async fn accept_loop(listener: TcpListener, file: Arc<File>, counters: Arc<Counters>) {
    while let Ok((tcp, _)) = listener.accept().await {
        let (over_limit, number) = counters.open(&file);
        let (file, counters) = (Arc::clone(&file), Arc::clone(&counters));
        tokio::spawn(async move {
            let requests = Arc::clone(&counters);
            let service = service_fn(move |req| {
                let refusal = requests.refusal(&file, over_limit);
                std::future::ready(Ok::<_, Infallible>(handle(&req, &file, refusal, number)))
            });
            // Client disconnects and quirk-induced resets are expected here.
            let _ =
                auto::Builder::new(TokioExecutor::new()).serve_connection(TokioIo::new(tcp), service).await;
            counters.active.fetch_sub(1, Ordering::Relaxed);
        });
    }
}

async fn tls_accept_loop(
    listener: TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
    file: Arc<File>,
    counters: Arc<Counters>,
) {
    while let Ok((tcp, _)) = listener.accept().await {
        let (over_limit, number) = counters.open(&file);
        let (file, counters, acceptor) = (Arc::clone(&file), Arc::clone(&counters), acceptor.clone());
        tokio::spawn(async move {
            if let Some(delay) = file.quirks.handshake_delay {
                tokio::time::sleep(delay).await;
            }
            if let Ok(tls) = acceptor.accept(tcp).await {
                let requests = Arc::clone(&counters);
                let service = service_fn(move |req| {
                    let refusal = requests.refusal(&file, over_limit);
                    std::future::ready(Ok::<_, Infallible>(handle(&req, &file, refusal, number)))
                });
                let _ = auto::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
            }
            counters.active.fetch_sub(1, Ordering::Relaxed);
        });
    }
}

/// Answers one request on connection number `conn`.
pub(crate) fn handle<B>(
    req: &Request<B>,
    file: &File,
    refusal: Option<StatusCode>,
    conn: usize,
) -> Response<Body> {
    if let Some(status) = refusal {
        let mut res = empty(status);
        if let Some(secs) = file.quirks.retry_after {
            res.headers_mut().insert(header::RETRY_AFTER, secs.into());
        }
        return res;
    }
    if let Some(login) = &file.quirks.login
        && !login.allows(req)
    {
        let mut res = empty(StatusCode::UNAUTHORIZED);
        res.headers_mut().insert(header::WWW_AUTHENTICATE, login.challenge());
        return res;
    }
    if let Some(doc) = file.quirks.documents.iter().find(|d| d.path == req.uri().path()) {
        let mut res = Response::new(Full::new(doc.body.clone()).map_err(io::Error::other).boxed());
        insert(&mut res, header::CONTENT_TYPE, doc.content_type.clone());
        res.headers_mut().insert(header::CONTENT_LENGTH, doc.body.len().into());
        return res;
    }
    let requested = if file.quirks.ignore_ranges || !if_range_matches(req, file) {
        Requested::Full
    } else {
        let header = req.headers().get(header::RANGE).and_then(|v| v.to_str().ok());
        range::parse(header, file.size)
    };
    let (status, range) = match requested {
        Requested::Full => (StatusCode::OK, ByteRange::up_to(file.size)),
        Requested::Partial(r) => (StatusCode::PARTIAL_CONTENT, r),
        Requested::Unsatisfiable => {
            let mut res = empty(StatusCode::RANGE_NOT_SATISFIABLE);
            insert(&mut res, header::CONTENT_RANGE, format!("bytes */{}", file.size));
            return res;
        }
    };

    let body = if req.method() == Method::HEAD {
        Empty::new().map_err(io::Error::other).boxed()
    } else {
        body(range, &file.quirks, conn, Arc::clone(&file.sent))
    };
    let mut res = Response::new(body);
    *res.status_mut() = status;
    res.headers_mut().insert(header::ETAG, file.etag.clone());
    if !file.quirks.ignore_ranges {
        res.headers_mut().insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    if status == StatusCode::PARTIAL_CONTENT {
        insert(
            &mut res,
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", range.start(), range.end() - 1, file.size),
        );
    }
    if !file.quirks.hide_length {
        res.headers_mut().insert(header::CONTENT_LENGTH, range.len().into());
    }
    for (name, value) in &file.quirks.headers {
        if let Ok(name) = header::HeaderName::try_from(name.as_str()) {
            insert(&mut res, name, value.clone());
        }
    }
    res
}

/// A stale `If-Range` validator means the client's partial copy is outdated: send everything.
fn if_range_matches<B>(req: &Request<B>, file: &File) -> bool {
    req.headers().get(header::IF_RANGE).is_none_or(|v| v == file.etag)
}

fn body(range: ByteRange, quirks: &Quirks, conn: usize, sent: Arc<AtomicU64>) -> Body {
    let rate = match quirks.slow_conn {
        Some((slow, rate)) if slow == conn => Some(rate),
        _ => quirks.conn_rate,
    };
    let chunk = rate.map_or(CHUNK, |rate| (rate / 20).clamp(1, CHUNK));
    let (different, hold_open, corrupt) = (quirks.different_content, quirks.hold_open, quirks.corrupt);
    let limit = |n: Option<u64>| n.map_or(range.end(), |n| range.end().min(range.start().saturating_add(n)));
    let (cutoff, stall_at) = (limit(quirks.reset_after), limit(quirks.stall_after));

    let frames = stream::unfold((range.start(), None), move |(pos, mut due)| {
        let sent = Arc::clone(&sent);
        async move {
            if pos >= range.end() {
                if hold_open {
                    std::future::pending::<()>().await;
                }
                return None;
            }
            if pos >= stall_at && pos < range.end() {
                std::future::pending::<()>().await;
            }
            if pos >= cutoff {
                let reset = io::Error::new(io::ErrorKind::ConnectionReset, "quirk: reset_after");
                return Some((Err(reset), (range.end(), due)));
            }
            let n = chunk.min(cutoff.min(stall_at.max(pos + 1)) - pos);
            if let Some(rate) = rate {
                // Paced against the clock: a coarse timer or a slow send doesn't lower the rate.
                let now = tokio::time::Instant::now();
                let from = due.filter(|&due| due + PACE_SLACK >= now).unwrap_or(now);
                let at = from + Duration::from_nanos(n * 1_000_000_000 / rate.max(1));
                tokio::time::sleep_until(at).await;
                due = Some(at);
            }
            #[expect(clippy::cast_possible_truncation, reason = "n <= CHUNK")]
            let mut buf = vec![0; n as usize];
            pattern::fill(pos, &mut buf);
            for (i, b) in buf.iter_mut().enumerate() {
                let at = pos + i as u64;
                if different || corrupt.is_some_and(|(start, end)| (start..end).contains(&at)) {
                    *b ^= 0x5a;
                }
            }
            sent.fetch_add(n, Ordering::Relaxed);
            Some((Ok(Frame::data(Bytes::from(buf))), (pos + n, due)))
        }
    });
    StreamBody::new(frames).boxed()
}

fn empty(status: StatusCode) -> Response<Body> {
    let mut res = Response::new(Empty::new().map_err(io::Error::other).boxed());
    *res.status_mut() = status;
    res
}

fn insert(res: &mut Response<Body>, name: header::HeaderName, value: String) {
    if let Ok(value) = HeaderValue::try_from(value) {
        res.headers_mut().insert(name, value);
    }
}
