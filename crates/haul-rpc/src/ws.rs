//! `WebSocket` (RFC 6455) text messages: the handshake and framing aria2 clients use.

use std::io;

use base64::Engine as _;
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::http::MAX_BODY;

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// The `Sec-WebSocket-Accept` value for a client's key.
pub(crate) fn accept_key(key: &str) -> String {
    let mut sha = Sha1::new();
    sha.update(key.trim().as_bytes());
    sha.update(GUID.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(sha.finalize())
}

pub(crate) async fn handshake<W: AsyncWrite + Unpin>(w: &mut W, key: &str) -> io::Result<()> {
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        accept_key(key)
    );
    w.write_all(response.as_bytes()).await?;
    w.flush().await
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Message {
    Text(String),
    Ping(Vec<u8>),
    Close,
}

/// Reads the next whole message, joining fragments.
pub(crate) async fn read<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Message> {
    let mut text = Vec::new();
    loop {
        let mut head = [0; 2];
        r.read_exact(&mut head).await?;
        let (fin, opcode, masked) = (head[0] & 0x80 != 0, head[0] & 0x0f, head[1] & 0x80 != 0);
        let len = match head[1] & 0x7f {
            126 => u64::from(r.read_u16().await?),
            127 => r.read_u64().await?,
            n => u64::from(n),
        };
        let len = usize::try_from(len).ok().filter(|&l| l + text.len() <= MAX_BODY);
        let len = len.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "message too large"))?;
        let mut mask = [0; 4];
        if masked {
            r.read_exact(&mut mask).await?;
        }
        let mut payload = vec![0; len];
        r.read_exact(&mut payload).await?;
        if masked {
            payload.iter_mut().enumerate().for_each(|(i, b)| *b ^= mask[i % 4]);
        }
        match opcode {
            0x8 => return Ok(Message::Close),
            0x9 => return Ok(Message::Ping(payload)),
            0xA => {}
            0x0..=0x2 => {
                text.extend_from_slice(&payload);
                if fin {
                    return String::from_utf8(text)
                        .map(Message::Text)
                        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not UTF-8"));
                }
            }
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown opcode")),
        }
    }
}

/// Writes one unmasked frame (server to client).
pub(crate) async fn write<W: AsyncWrite + Unpin>(w: &mut W, opcode: u8, payload: &[u8]) -> io::Result<()> {
    let mut frame = vec![0x80 | opcode];
    match payload.len() {
        n if n < 126 => frame.push(u8::try_from(n).unwrap_or(0)),
        n if u16::try_from(n).is_ok() => {
            frame.push(126);
            frame.extend_from_slice(&u16::try_from(n).unwrap_or(u16::MAX).to_be_bytes());
        }
        n => {
            frame.push(127);
            frame.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(payload);
    w.write_all(&frame).await?;
    w.flush().await
}

pub(crate) async fn text<W: AsyncWrite + Unpin>(w: &mut W, text: &str) -> io::Result<()> {
    write(w, 0x1, text.as_bytes()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_key_from_the_rfc() {
        assert_eq!(accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[tokio::test]
    async fn reads_masked_fragments() {
        let mask = [1, 2, 3, 4];
        let frame = |fin: bool, op: u8, data: &[u8]| {
            let mut f = vec![if fin { 0x80 } else { 0 } | op, 0x80 | u8::try_from(data.len()).unwrap()];
            f.extend_from_slice(&mask);
            f.extend(data.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
            f
        };
        let mut raw = frame(false, 1, b"hel");
        raw.extend(frame(true, 0, b"lo"));
        raw.extend(frame(true, 9, b"p"));
        raw.extend(frame(true, 8, b""));
        let mut r = &raw[..];
        assert_eq!(read(&mut r).await.unwrap(), Message::Text("hello".into()));
        assert_eq!(read(&mut r).await.unwrap(), Message::Ping(b"p".to_vec()));
        assert_eq!(read(&mut r).await.unwrap(), Message::Close);
    }

    #[tokio::test]
    async fn writes_lengths() {
        let mut out = Vec::new();
        write(&mut out, 1, &[7; 300]).await.unwrap();
        assert_eq!(&out[..4], &[0x81, 126, 1, 44]);
        assert_eq!(out.len(), 304);
    }
}
