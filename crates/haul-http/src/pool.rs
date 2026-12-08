//! Connections kept open across many small requests to the same origins, such as a playlist's
//! segments: one TLS setup and handshake per connection, not per request.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

use bytes::{Bytes, BytesMut};
use haul_engine::{Body as _, Source as _, SourceError, Span};
use url::Url;

use crate::{HttpConfig, HttpConn, HttpSource};

/// Idle connections per origin, reused for any URL there. Cheap to clone; clones share them.
#[derive(Debug, Clone)]
pub struct HttpPool {
    cfg: HttpConfig,
    origins: Arc<Mutex<HashMap<String, Origin>>>,
    /// Browser headers and the supplied login belong to the initial request.
    header_origin: Arc<OnceLock<url::Origin>>,
}

#[derive(Debug)]
struct Origin {
    source: Arc<HttpSource>,
    idle: Vec<HttpConn>,
}

impl HttpPool {
    pub fn new(cfg: HttpConfig) -> Self {
        Self { cfg, origins: Arc::default(), header_origin: Arc::default() }
    }

    /// GETs `url` (or a byte range of it) whole, following redirects; at most `limit` bytes.
    pub async fn get(&self, url: &Url, span: Span, limit: usize) -> Result<Bytes, SourceError> {
        let mut body = self.open(url, span, limit as u64).await?;
        let mut out = BytesMut::new();
        while let Some(chunk) = body.chunk().await? {
            out.extend_from_slice(&chunk);
        }
        Ok(out.freeze())
    }

    /// GETs `url` (or a byte range of it), following redirects, and hands its body over as it
    /// arrives; at most `limit` bytes.
    pub async fn open(&self, url: &Url, span: Span, limit: u64) -> Result<Streamed, SourceError> {
        let mut url = url.clone();
        for _ in 0..=self.cfg.max_redirects {
            let mut conn = self.checkout(&url).await?;
            let sent = match conn.get_on(&url, span).await {
                // The server closed an idle connection: once more on a fresh one.
                Err(SourceError::Closed) => {
                    conn = self.source(&url)?.connect().await?;
                    conn.get_on(&url, span).await?
                }
                other => other?,
            };
            let (body, length) = match sent {
                Ok(sent) => sent,
                Err(next) => {
                    self.checkin(&url, conn);
                    url = next;
                    continue;
                }
            };
            let expected = match span {
                Span::Range(range) => Some(range.len()),
                Span::Whole => length,
            };
            if expected.is_some_and(|n| n > limit) {
                return Err(too_large(&url, limit));
            }
            return Ok(Streamed { pool: self.clone(), url, conn: Some(conn), body, expected, got: 0, limit });
        }
        Err(SourceError::Redirects)
    }

    /// Open connections waiting for a request.
    pub fn idle(&self) -> usize {
        self.lock().values().map(|o| o.idle.len()).sum()
    }

    async fn checkout(&self, url: &Url) -> Result<HttpConn, SourceError> {
        if let Some(conn) = self.lock().get_mut(&origin(url)).and_then(|o| o.idle.pop()) {
            return Ok(conn);
        }
        self.source(url)?.connect().await
    }

    fn checkin(&self, url: &Url, conn: HttpConn) {
        if let Some(o) = self.lock().get_mut(&origin(url)) {
            o.idle.push(conn);
        }
    }

    fn source(&self, url: &Url) -> Result<Arc<HttpSource>, SourceError> {
        let mut origins = self.lock();
        let key = origin(url);
        if let Some(o) = origins.get(&key) {
            return Ok(Arc::clone(&o.source));
        }
        let mut cfg = self.cfg.clone();
        if !cfg.headers.is_empty() || cfg.credentials.is_some() {
            let origin = url.origin();
            if self.header_origin.get_or_init(|| origin.clone()) != &origin {
                cfg.headers.clear();
                cfg.credentials = None;
            }
        }
        let source = Arc::new(HttpSource::new(url.as_str(), cfg)?);
        origins.insert(key, Origin { source: Arc::clone(&source), idle: Vec::new() });
        Ok(source)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Origin>> {
        self.origins.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn too_large(url: &Url, limit: u64) -> SourceError {
    SourceError::Protocol(format!("{url} is larger than {limit} bytes"))
}

/// A response's body as it arrives, from [`HttpPool::open`]. Its connection goes back to the pool
/// once the body has been read to the end.
#[derive(Debug)]
pub struct Streamed {
    pool: HttpPool,
    url: Url,
    conn: Option<HttpConn>,
    body: crate::HttpBody,
    expected: Option<u64>,
    got: u64,
    limit: u64,
}

impl Streamed {
    /// The body's length, when the server said (or the range asked for).
    pub fn length(&self) -> Option<u64> {
        self.expected
    }

    /// The next part of the body, `None` at its end. Fails if it ends short of its length.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, SourceError> {
        if let Some(chunk) = self.body.chunk().await? {
            self.got += chunk.len() as u64;
            if self.got > self.limit {
                return Err(too_large(&self.url, self.limit));
            }
            return Ok(Some(chunk));
        }
        if self.expected.is_some_and(|n| n != self.got) {
            return Err(SourceError::Truncated);
        }
        if let Some(conn) = self.conn.take() {
            self.pool.checkin(&self.url, conn);
        }
        Ok(None)
    }
}

fn origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}
