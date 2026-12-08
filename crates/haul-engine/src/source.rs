use std::{io, time::Duration};

use bytes::Bytes;
use haul_types::{ByteRange, Checksum};
use serde::{Deserialize, Serialize};

/// What to request from a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Span {
    Whole,
    Range(ByteRange),
}

/// Identifies one version of a remote file; resuming requires it to be unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Validator {
    ETag(String),
    LastModified(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    /// URL after redirects.
    pub url: String,
    pub size: Option<u64>,
    pub ranges: bool,
    pub validator: Option<Validator>,
    pub filename: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error("server is rate limiting (HTTP {status})")]
    Throttled { status: u16, retry_after: Option<Duration> },
    #[error("server returned HTTP {0}")]
    Status(u16),
    #[error("server ignored the byte range")]
    RangeIgnored,
    #[error("remote file changed")]
    Changed,
    #[error("connection closed")]
    Closed,
    #[error("response ended early")]
    Truncated,
    #[error("no data received for too long")]
    Stalled,
    #[error("too many redirects")]
    Redirects,
    /// A private key (SSH) is encrypted and no working passphrase was given.
    #[error("key passphrase needed")]
    Passphrase,
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("{0}")]
    Protocol(String),
}

impl SourceError {
    /// Worth retrying on a fresh connection.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Closed | Self::Truncated | Self::Stalled | Self::Io(_) | Self::Protocol(_) => true,
            Self::Status(code) => *code >= 500,
            Self::Throttled { .. }
            | Self::RangeIgnored
            | Self::Changed
            | Self::Redirects
            | Self::Passphrase => false,
        }
    }
}

/// A remote file reachable over one or more connections.
pub trait Source: Send + Sync + 'static {
    type Conn: Connection;
    /// Resolves the final URL and metadata; returns the warm connection it used.
    async fn probe(&self) -> Result<(Probe, Self::Conn), SourceError>;
    async fn connect(&self) -> Result<Self::Conn, SourceError>;

    /// A whole-file digest the server advertised while probing.
    fn checksum(&self) -> Option<Checksum> {
        None
    }

    /// Bytes in `range` failed verification; a source with several origins can blame the one
    /// that served them.
    fn reject(&self, range: ByteRange) {
        let _ = range;
    }
}

/// One transport connection that serves requests sequentially.
pub trait Connection: Send + 'static {
    type Body: Body;
    /// `Closed` means the connection can't be reused; the caller reconnects.
    async fn fetch(&mut self, span: Span, validator: Option<&Validator>) -> Result<Self::Body, SourceError>;

    /// Wire protocol for display, e.g. "HTTP/2".
    fn protocol(&self) -> Option<&'static str> {
        None
    }
}

pub trait Body: Send + 'static {
    /// Next chunk, or `None` at the end of the response.
    async fn chunk(&mut self) -> Result<Option<Bytes>, SourceError>;
}

/// A `Source` whose futures are `Send`, so its work can be spawned.
pub trait SendSource: Source<probe(..): Send, connect(..): Send, Conn: SendConn> {}
impl<S> SendSource for S where S: Source<probe(..): Send, connect(..): Send, Conn: SendConn> {}

pub trait SendConn: Connection<fetch(..): Send, Body: Body<chunk(..): Send>> {}
impl<C> SendConn for C where C: Connection<fetch(..): Send, Body: Body<chunk(..): Send>> {}
