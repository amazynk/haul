//! Just enough HTTP/1.1 for JSON-RPC: requests with a `Content-Length` body, keep-alive, CORS
//! and the `WebSocket` upgrade.

use std::io;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Headers larger than this are refused.
const MAX_HEAD: usize = 64 << 10;
/// Bodies larger than this (a `.torrent` or Metalink in base64) are refused.
pub(crate) const MAX_BODY: usize = 32 << 20;

#[derive(Debug)]
pub(crate) struct Request {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl Request {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub(crate) fn keep_alive(&self) -> bool {
        !self.header("connection").is_some_and(|c| c.eq_ignore_ascii_case("close"))
    }

    /// Asks to switch to `WebSocket`.
    pub(crate) fn upgrade(&self) -> Option<&str> {
        let upgrade = self.header("upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket"));
        upgrade.then(|| self.header("sec-websocket-key")).flatten()
    }
}

/// Reads one request; `Ok(None)` when the client closed the connection between requests.
pub(crate) async fn read<R: AsyncBufRead + Unpin>(r: &mut R) -> io::Result<Option<Request>> {
    let mut head = Vec::new();
    loop {
        let before = head.len();
        let n = r.read_until(b'\n', &mut head).await?;
        if n == 0 {
            return if before == 0 { Ok(None) } else { Err(io::ErrorKind::UnexpectedEof.into()) };
        }
        if head.len() > MAX_HEAD {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "headers too large"));
        }
        if head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") || head == b"\r\n" {
            if head.iter().all(u8::is_ascii_whitespace) {
                head.clear();
                continue;
            }
            break;
        }
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.lines();
    let mut start = lines.next().unwrap_or_default().split_whitespace();
    let (method, path) =
        (start.next().unwrap_or_default().to_owned(), start.next().unwrap_or_default().to_owned());
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned()))
        .collect();
    let mut request = Request { method, path, headers, body: Vec::new() };
    let length = request.header("content-length").map(str::parse::<usize>).transpose();
    let length = length.map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad Content-Length"))?;
    if let Some(length) = length {
        if length > MAX_BODY {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "body too large"));
        }
        request.body = vec![0; length];
        r.read_exact(&mut request.body).await?;
    }
    Ok(Some(request))
}

/// Writes a response with CORS headers (the secret, not the origin, guards the API).
pub(crate) async fn respond<W: AsyncWrite + Unpin>(
    w: &mut W,
    status: &str,
    content_type: &str,
    body: &[u8],
    keep_alive: bool,
) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Allow-Headers: Content-Type, Authorization\r\nAccess-Control-Max-Age: 1728000\r\n\
         Connection: {}\r\n\r\n",
        body.len(),
        if keep_alive { "keep-alive" } else { "close" },
    );
    w.write_all(head.as_bytes()).await?;
    w.write_all(body).await?;
    w.flush().await
}

#[cfg(test)]
mod tests {
    use tokio::io::BufReader;

    use super::*;

    #[tokio::test]
    async fn reads_requests_in_a_row() {
        let raw = b"POST /jsonrpc HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\n{}GET /jsonrpc HTTP/1.1\r\nUpgrade: websocket\r\nSec-WebSocket-Key: k\r\nConnection: close\r\n\r\n";
        let mut r = BufReader::new(&raw[..]);
        let first = read(&mut r).await.unwrap().unwrap();
        assert_eq!(
            (first.method.as_str(), first.path.as_str(), &first.body[..]),
            ("POST", "/jsonrpc", &b"{}"[..])
        );
        assert!(first.keep_alive());
        let second = read(&mut r).await.unwrap().unwrap();
        assert_eq!(second.upgrade(), Some("k"));
        assert!(!second.keep_alive());
        assert!(read(&mut r).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn refuses_huge_bodies() {
        let raw = format!("POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n", MAX_BODY + 1);
        assert!(read(&mut BufReader::new(raw.as_bytes())).await.is_err());
    }
}
