//! Native messaging frames: a native-endian `u32` length, then UTF-8 JSON.

use std::io::{self, Read, Write};

/// Our limit for messages from the browser.
pub const MAX_INCOMING: usize = 1 << 20;
/// The browser's limit for messages from us.
pub const MAX_OUTGOING: usize = 1 << 20;

#[derive(Debug)]
pub enum FrameError {
    /// Skipped, so the stream stays usable.
    Oversize(usize),
    Truncated,
    Io(io::Error),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Oversize(len) => write!(f, "message of {len} bytes is too large"),
            Self::Truncated => f.write_str("message cut short"),
            Self::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for FrameError {}

/// Reads one message; `None` when the browser closes the pipe between messages.
pub fn read(reader: &mut impl Read) -> Result<Option<Vec<u8>>, FrameError> {
    let mut len = [0; 4];
    let mut filled = 0;
    while filled < len.len() {
        match reader.read(&mut len[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(FrameError::Truncated),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(FrameError::Io(e)),
        }
    }
    let len = u32::from_ne_bytes(len);
    let size = usize::try_from(len).unwrap_or(usize::MAX);
    if size > MAX_INCOMING {
        let skipped = io::copy(&mut reader.take(u64::from(len)), &mut io::sink()).map_err(FrameError::Io)?;
        return Err(if skipped < u64::from(len) {
            FrameError::Truncated
        } else {
            FrameError::Oversize(size)
        });
    }
    let mut buf = vec![0; size];
    reader.read_exact(&mut buf).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => FrameError::Truncated,
        _ => FrameError::Io(e),
    })?;
    Ok(Some(buf))
}

pub fn write(writer: &mut impl Write, message: &[u8]) -> Result<(), FrameError> {
    if message.len() > MAX_OUTGOING {
        return Err(FrameError::Oversize(message.len()));
    }
    let len = u32::try_from(message.len()).map_err(|_| FrameError::Oversize(message.len()))?;
    writer.write_all(&len.to_ne_bytes()).map_err(FrameError::Io)?;
    writer.write_all(message).map_err(FrameError::Io)?;
    writer.flush().map_err(FrameError::Io)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn framed(body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write(&mut out, body).unwrap();
        out
    }

    #[test]
    fn round_trip() {
        let mut stream = framed(br#"{"type":"ping"}"#);
        stream.extend(framed(b"{}"));
        let mut cursor = Cursor::new(stream);
        assert_eq!(read(&mut cursor).unwrap().unwrap(), br#"{"type":"ping"}"#);
        assert_eq!(read(&mut cursor).unwrap().unwrap(), b"{}");
        assert!(read(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn oversize_is_skipped() {
        let big = vec![b' '; MAX_INCOMING + 1];
        let mut stream = u32::try_from(big.len()).unwrap().to_ne_bytes().to_vec();
        stream.extend(&big);
        stream.extend(framed(b"{}"));
        let mut cursor = Cursor::new(stream);
        assert!(matches!(read(&mut cursor), Err(FrameError::Oversize(_))));
        assert_eq!(read(&mut cursor).unwrap().unwrap(), b"{}");
        assert!(matches!(write(&mut Vec::new(), &big), Err(FrameError::Oversize(_))));
    }

    #[test]
    fn truncated() {
        assert!(matches!(read(&mut Cursor::new(vec![5, 0])), Err(FrameError::Truncated)));
        let mut short = 10_u32.to_ne_bytes().to_vec();
        short.extend(b"abc");
        assert!(matches!(read(&mut Cursor::new(short)), Err(FrameError::Truncated)));
    }
}
