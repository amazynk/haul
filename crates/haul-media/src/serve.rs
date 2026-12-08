//! Plays files while they download: a local HTTP endpoint (127.0.0.1, random port, a random
//! token per file) with Range support. A read of bytes that aren't there yet waits for them,
//! and pulls the download's playhead there.

use std::{
    collections::HashMap,
    fmt::Write as _,
    hash::{BuildHasher, Hasher},
    io::{self, SeekFrom},
    net::SocketAddr,
    path::Path,
    pin::Pin,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use futures_util::{Stream, StreamExt, future::BoxFuture, stream::BoxStream};
use haul_engine::{Available, Playhead};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
};

pub(crate) const CHUNK: usize = 256 << 10;
const MAX_HEAD: usize = 16 << 10;
/// A connection with no request for this long is closed.
const IDLE: Duration = Duration::from_secs(60);

/// Something to play: its length and its bytes from any offset.
pub trait Playable: Send + Sync + 'static {
    /// Total length, once known (waits for it); `None` if it never will be.
    fn size(&self) -> BoxFuture<'_, io::Result<Option<u64>>>;
    /// Bytes from `offset` to the end, waiting for any not downloaded yet.
    fn read_from(&self, offset: u64) -> BoxStream<'static, io::Result<Bytes>>;
    fn content_type(&self) -> &str;
    /// Another resource served beside this one, at `<token>/<name>`, for media made of several
    /// (playlists and their segments); `None` serves this one for any name.
    fn part(&self, _name: &str) -> Option<Arc<dyn Playable>> {
        None
    }
}

/// The local endpoint. Cheap to clone; it stops when the last clone is dropped.
#[derive(Clone)]
pub struct StreamServer {
    inner: Arc<Inner>,
}

struct Inner {
    addr: SocketAddr,
    files: Files,
    accept: tokio::task::AbortHandle,
    counter: AtomicU64,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl std::fmt::Debug for StreamServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamServer").field("addr", &self.inner.addr).finish_non_exhaustive()
    }
}

type Files = Arc<Mutex<HashMap<String, Arc<dyn Playable>>>>;

impl StreamServer {
    /// Listens on a random localhost port. Call from within a Tokio runtime.
    pub fn start() -> io::Result<Self> {
        let std_listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        std_listener.set_nonblocking(true)?;
        let listener = TcpListener::from_std(std_listener)?;
        let addr = listener.local_addr()?;
        let files = Files::default();
        let served = Arc::clone(&files);
        let accept = tokio::spawn(async move {
            loop {
                if let Ok((sock, _)) = listener.accept().await {
                    tokio::spawn(connection(sock, Arc::clone(&served)));
                }
            }
        });
        let inner = Inner { addr, files, accept: accept.abort_handle(), counter: AtomicU64::new(0) };
        Ok(Self { inner: Arc::new(inner) })
    }

    pub fn addr(&self) -> SocketAddr {
        self.inner.addr
    }

    /// Serves `file` until [`remove`](Self::remove); returns its URL, which ends in `name`.
    pub fn add(&self, name: &str, file: Arc<dyn Playable>) -> String {
        let token = self.token();
        self.files().insert(token.clone(), file);
        let name: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
            .collect();
        format!("http://{}/{token}/{name}", self.inner.addr)
    }

    /// Stops serving the file at `url`.
    pub fn remove(&self, url: &str) {
        if let Some(token) = token_of(url) {
            self.files().remove(token);
        }
    }

    fn files(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<dyn Playable>>> {
        self.inner.files.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 128 unguessable bits: `RandomState` keys come from the OS's random source.
    fn token(&self) -> String {
        let n = self.inner.counter.fetch_add(1, Ordering::Relaxed);
        let half = || {
            let mut h = std::hash::RandomState::new().build_hasher();
            h.write_u64(n);
            h.finish()
        };
        format!("{:016x}{:016x}", half(), half())
    }
}

fn token_of(url: &str) -> Option<&str> {
    let path = url.split_once("://").map_or(url, |(_, rest)| rest);
    let path = path.split_once('/').map_or("", |(_, p)| p);
    path.split('/').next().filter(|t| !t.is_empty())
}

struct Request {
    head_only: bool,
    token: String,
    /// The path after the token.
    name: String,
    range: Option<(Option<u64>, Option<u64>)>,
    close: bool,
}

async fn connection(mut sock: TcpStream, files: Files) {
    let _ = sock.set_nodelay(true);
    let mut buf = Vec::new();
    loop {
        let Ok(Ok(Some(request))) = tokio::time::timeout(IDLE, read_request(&mut sock, &mut buf)).await
        else {
            return;
        };
        let file = files.lock().unwrap_or_else(PoisonError::into_inner).get(&request.token).cloned();
        let file = file.map(|f| f.part(&request.name).unwrap_or(f));
        let keep = match file {
            Some(file) => respond(&mut sock, &request, file.as_ref()).await,
            None => reply(&mut sock, "404 Not Found", &[], request.close).await,
        };
        if !matches!(keep, Ok(true)) {
            return;
        }
    }
}

/// Reads one request head; `None` when the client is done.
async fn read_request(sock: &mut TcpStream, buf: &mut Vec<u8>) -> io::Result<Option<Request>> {
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > MAX_HEAD {
            return Ok(None);
        }
        let mut chunk = [0; 4096];
        let n = sock.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    buf.drain(..end);
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or_default().split_whitespace();
    let (method, target, version) = (first.next(), first.next().unwrap_or("/"), first.next());
    let path = target.trim_start_matches('/').split('?').next().unwrap_or_default();
    let (token, name) = path.split_once('/').unwrap_or((path, ""));
    let mut request = Request {
        head_only: method == Some("HEAD"),
        token: token.to_owned(),
        name: name.to_owned(),
        range: None,
        close: version != Some("HTTP/1.1"),
    };
    if !matches!(method, Some("GET" | "HEAD")) {
        request.token.clear();
        request.close = true;
    }
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        if name.eq_ignore_ascii_case("range") {
            request.range = parse_range(value);
        } else if name.eq_ignore_ascii_case("connection") {
            request.close = value.eq_ignore_ascii_case("close");
        }
    }
    Ok(Some(request))
}

/// `bytes=a-b`, `bytes=a-` or `bytes=-n` (the last n); only the first range of a list.
fn parse_range(value: &str) -> Option<(Option<u64>, Option<u64>)> {
    let spec = value.strip_prefix("bytes=")?.split(',').next()?.trim();
    let (a, b) = spec.split_once('-')?;
    let parse = |s: &str| if s.is_empty() { Ok(None) } else { s.trim().parse().map(Some) };
    let (a, b) = (parse(a).ok()?, parse(b).ok()?);
    (a.is_some() || b.is_some()).then_some((a, b))
}

async fn reply(sock: &mut TcpStream, status: &str, headers: &[String], close: bool) -> io::Result<bool> {
    let mut head = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n");
    for h in headers {
        head.push_str(h);
        head.push_str("\r\n");
    }
    head.push_str(if close { "Connection: close\r\n\r\n" } else { "\r\n" });
    sock.write_all(head.as_bytes()).await?;
    Ok(!close)
}

/// Sends the file (or the range asked for); true if the connection can carry on.
async fn respond(sock: &mut TcpStream, req: &Request, file: &dyn Playable) -> io::Result<bool> {
    let Some(size) = file.size().await? else {
        // Unknown length: the whole thing, ended by closing.
        let head =
            format!("HTTP/1.1 200 OK\r\nContent-Type: {}\r\nConnection: close\r\n\r\n", file.content_type());
        sock.write_all(head.as_bytes()).await?;
        if !req.head_only {
            send(sock, file.read_from(0), u64::MAX).await?;
        }
        return Ok(false);
    };
    let (status, start, end) = match req.range {
        None => ("200 OK", 0, size),
        Some((Some(a), b)) if a < size => {
            ("206 Partial Content", a, b.map_or(size, |b| b.saturating_add(1).min(size)))
        }
        Some((None, Some(n))) if n > 0 => ("206 Partial Content", size.saturating_sub(n), size),
        Some(_) => {
            let range = format!("Content-Range: bytes */{size}");
            return reply(sock, "416 Range Not Satisfiable", &[range], req.close).await;
        }
    };
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\n",
        file.content_type(),
        end - start
    );
    if req.range.is_some() {
        let _ = write!(head, "Content-Range: bytes {start}-{}/{size}\r\n", end.saturating_sub(1));
    }
    head.push_str(if req.close { "Connection: close\r\n\r\n" } else { "\r\n" });
    sock.write_all(head.as_bytes()).await?;
    if !req.head_only && end > start {
        send(sock, file.read_from(start), end - start).await?;
    }
    Ok(!req.close)
}

async fn send(
    sock: &mut TcpStream,
    mut data: impl Stream<Item = io::Result<Bytes>> + Unpin,
    mut left: u64,
) -> io::Result<()> {
    while left > 0 {
        let Some(chunk) = data.next().await else {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the download stopped"));
        };
        let chunk = chunk?;
        let take = usize::try_from(left).unwrap_or(usize::MAX).min(chunk.len());
        sock.write_all(&chunk[..take]).await?;
        left -= take as u64;
    }
    Ok(())
}

/// A file an engine download is writing, read as its bytes land.
pub struct PartialFile {
    playhead: Playhead,
    content_type: &'static str,
    readers: Arc<AtomicUsize>,
}

impl std::fmt::Debug for PartialFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PartialFile").field("content_type", &self.content_type).finish_non_exhaustive()
    }
}

impl PartialFile {
    /// `name` picks the content type.
    pub fn new(playhead: Playhead, name: &str) -> Self {
        Self { playhead, content_type: content_type(name), readers: Arc::default() }
    }
}

/// While a reader exists, the download fetches where it reads.
struct Reader {
    playhead: Playhead,
    readers: Arc<AtomicUsize>,
}

impl Drop for Reader {
    fn drop(&mut self) {
        if self.readers.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.playhead.release();
        }
    }
}

struct ReadState {
    reader: Reader,
    available: watch::Receiver<Available>,
    file: Option<(tokio::fs::File, u64)>,
    pos: u64,
}

impl Playable for PartialFile {
    fn size(&self) -> BoxFuture<'_, io::Result<Option<u64>>> {
        let mut rx = self.playhead.subscribe();
        Box::pin(async move {
            let ready = rx.wait_for(|a| a.size.is_some() || a.ended || a.file.is_some()).await;
            Ok(ready.map_err(|_| io::Error::other("the download is gone"))?.size)
        })
    }

    fn read_from(&self, offset: u64) -> BoxStream<'static, io::Result<Bytes>> {
        self.readers.fetch_add(1, Ordering::AcqRel);
        let reader = Reader { playhead: self.playhead.clone(), readers: Arc::clone(&self.readers) };
        reader.playhead.seek(offset);
        let state = ReadState { reader, available: self.playhead.subscribe(), file: None, pos: offset };
        futures_util::stream::unfold(state, |mut st| async move {
            match next_chunk(&mut st).await {
                Ok(Some(bytes)) => Some((Ok(bytes), st)),
                Ok(None) => None,
                Err(e) => Some((Err(e), st)),
            }
        })
        .boxed()
    }

    fn content_type(&self) -> &str {
        self.content_type
    }
}

async fn next_chunk(st: &mut ReadState) -> io::Result<Option<Bytes>> {
    loop {
        st.reader.playhead.seek(st.pos);
        let (ready, path, ended, size) = {
            let a = st.available.borrow_and_update();
            (a.written.contiguous_end(st.pos) - st.pos, a.file.clone(), a.ended, a.size)
        };
        if ready > 0
            && let Some(path) = path
        {
            let want = usize::try_from(ready).unwrap_or(usize::MAX).min(CHUNK);
            let data = read_at(&mut st.file, &path, st.pos, want).await?;
            st.pos += data.len() as u64;
            return Ok(Some(data));
        }
        if size.is_some_and(|s| st.pos >= s) {
            return Ok(None);
        }
        if ended {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the download stopped"));
        }
        if st.available.changed().await.is_err() {
            return Ok(None);
        }
    }
}

/// Reads `len` bytes at `pos`, reopening the file if it was renamed into place.
async fn read_at(
    file: &mut Option<(tokio::fs::File, u64)>,
    path: &Path,
    pos: u64,
    len: usize,
) -> io::Result<Bytes> {
    if file.is_none() {
        *file = Some((tokio::fs::File::open(path).await?, 0));
    }
    let Some((f, at)) = file.as_mut() else { return Err(io::Error::other("no file")) };
    if *at != pos {
        f.seek(SeekFrom::Start(pos)).await?;
        *at = pos;
    }
    let mut buf = vec![0; len];
    f.read_exact(&mut buf).await?;
    *at += len as u64;
    Ok(Bytes::from(buf))
}

/// A finished file on disk.
#[derive(Debug)]
pub struct DiskFile {
    path: std::path::PathBuf,
    content_type: &'static str,
}

impl DiskFile {
    pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
        let path = path.into();
        let content_type = content_type(&path.to_string_lossy());
        Self { path, content_type }
    }
}

impl Playable for DiskFile {
    fn size(&self) -> BoxFuture<'_, io::Result<Option<u64>>> {
        Box::pin(async move { Ok(Some(tokio::fs::metadata(&self.path).await?.len())) })
    }

    fn read_from(&self, offset: u64) -> BoxStream<'static, io::Result<Bytes>> {
        seekable(tokio::fs::File::open(self.path.clone()), offset)
    }

    fn content_type(&self) -> &str {
        self.content_type
    }
}

type Opened<R> = Pin<Box<dyn Future<Output = io::Result<R>> + Send>>;

/// Something that opens a seekable reader, such as a torrent file being streamed.
pub struct SeekableFile<R> {
    open: Box<dyn Fn() -> Opened<R> + Send + Sync>,
    size: u64,
    content_type: &'static str,
}

impl<R> std::fmt::Debug for SeekableFile<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SeekableFile").field("size", &self.size).finish_non_exhaustive()
    }
}

impl<R> SeekableFile<R>
where
    R: AsyncRead + AsyncSeek + Send + Unpin + 'static,
{
    /// `open` is called for every read; the reader waits for data itself (librqbit's does).
    pub fn new<F, Fut>(size: u64, name: &str, open: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = io::Result<R>> + Send + 'static,
    {
        Self { open: Box::new(move || Box::pin(open())), size, content_type: content_type(name) }
    }
}

impl<R> Playable for SeekableFile<R>
where
    R: AsyncRead + AsyncSeek + Send + Unpin + 'static,
{
    fn size(&self) -> BoxFuture<'_, io::Result<Option<u64>>> {
        Box::pin(async move { Ok(Some(self.size)) })
    }

    fn read_from(&self, offset: u64) -> BoxStream<'static, io::Result<Bytes>> {
        seekable((self.open)(), offset)
    }

    fn content_type(&self) -> &str {
        self.content_type
    }
}

fn seekable<R>(
    open: impl Future<Output = io::Result<R>> + Send + 'static,
    offset: u64,
) -> BoxStream<'static, io::Result<Bytes>>
where
    R: AsyncRead + AsyncSeek + Send + Unpin + 'static,
{
    let opened = futures_util::stream::once(async move {
        let mut reader = open.await?;
        reader.seek(SeekFrom::Start(offset)).await?;
        Ok::<_, io::Error>(reader)
    });
    opened
        .flat_map(|reader| match reader {
            Err(e) => futures_util::stream::once(async move { Err(e) }).boxed(),
            Ok(reader) => futures_util::stream::unfold(reader, |mut r| async move {
                let mut buf = vec![0; CHUNK];
                match r.read(&mut buf).await {
                    Ok(0) => None,
                    Ok(n) => {
                        buf.truncate(n);
                        Some((Ok(Bytes::from(buf)), r))
                    }
                    Err(e) => Some((Err(e), r)),
                }
            })
            .boxed(),
        })
        .boxed()
}

/// A content type players understand, from the file name.
pub fn content_type(name: &str) -> &'static str {
    let ext = Path::new(name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase());
    match ext.as_deref() {
        Some("mp4" | "m4v") => "video/mp4",
        Some("mkv") => "video/x-matroska",
        Some("webm") => "video/webm",
        Some("ts" | "m2ts") => "video/mp2t",
        Some("mov") => "video/quicktime",
        Some("avi") => "video/x-msvideo",
        Some("mp3") => "audio/mpeg",
        Some("m4a") => "audio/mp4",
        Some("flac") => "audio/flac",
        Some("ogg" | "oga") => "audio/ogg",
        Some("opus") => "audio/opus",
        Some("wav") => "audio/wav",
        _ => "application/octet-stream",
    }
}

/// Plausibly playable, from the file name.
pub fn is_media(name: &str) -> bool {
    let t = content_type(name);
    t.starts_with("video/") || t.starts_with("audio/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-"), Some((Some(0), None)));
        assert_eq!(parse_range("bytes=10-19"), Some((Some(10), Some(19))));
        assert_eq!(parse_range("bytes=-500"), Some((None, Some(500))));
        assert_eq!(parse_range("bytes=1-2, 5-6"), Some((Some(1), Some(2))));
        assert_eq!(parse_range("bytes=-"), None);
        assert_eq!(parse_range("items=1-2"), None);
        assert_eq!(token_of("http://127.0.0.1:5/abc/x.mp4"), Some("abc"));
    }
}
