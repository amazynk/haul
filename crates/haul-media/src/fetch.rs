//! Whole small resources (playlists, keys, segments) over haul-http, on pooled connections.

use std::time::Duration;

use bytes::Bytes;
use haul_engine::Span;
use haul_http::HttpPool;
use haul_types::ByteRange;
use url::Url;

use crate::Error;

const ATTEMPTS: u32 = 4;

/// GETs `url` (or one byte range of it), retrying transient failures; at most `limit` bytes.
pub(crate) async fn get(
    pool: &HttpPool,
    url: &Url,
    range: Option<ByteRange>,
    limit: usize,
) -> Result<Bytes, Error> {
    let span = range.map_or(Span::Whole, Span::Range);
    let mut attempt = 0;
    loop {
        attempt += 1;
        // Boxed: HTTP connection futures are large.
        match Box::pin(pool.get(url, span, limit)).await {
            Err(e) if attempt < ATTEMPTS && e.is_transient() => {
                tokio::time::sleep(Duration::from_millis(250 << attempt)).await;
            }
            other => return other.map_err(|e| Error::Http(url.to_string(), e)),
        }
    }
}

/// GETs all of `url`, handing its body over as it arrives; retries failures before the body
/// starts. At most `limit` bytes.
pub(crate) async fn open(pool: &HttpPool, url: &Url, limit: u64) -> Result<haul_http::Streamed, Error> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match Box::pin(pool.open(url, Span::Whole, limit)).await {
            Err(e) if attempt < ATTEMPTS && e.is_transient() => {
                tokio::time::sleep(Duration::from_millis(250 << attempt)).await;
            }
            other => return other.map_err(|e| Error::Http(url.to_string(), e)),
        }
    }
}
