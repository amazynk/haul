//! Length-prefixed postcard frames: a little-endian `u32` length, then the payload.

use std::io;

use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Large enough for a snapshot of thousands of tasks with their segment maps.
pub(crate) const MAX_FRAME: usize = 32 << 20;

/// Reads one frame; `None` on a clean end of stream between frames.
pub(crate) async fn read<T, R>(reader: &mut R) -> io::Result<Option<T>>
where
    T: DeserializeOwned,
    R: AsyncRead + Unpin,
{
    let mut len = [0; 4];
    match reader.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = usize::try_from(u32::from_le_bytes(len)).unwrap_or(usize::MAX);
    if len > MAX_FRAME {
        return Err(invalid(format!("frame of {len} bytes exceeds the limit")));
    }
    let mut buf = vec![0; len];
    reader.read_exact(&mut buf).await?;
    postcard::from_bytes(&buf).map(Some).map_err(|e| invalid(e.to_string()))
}

pub(crate) async fn write<T, W>(writer: &mut W, message: &T) -> io::Result<()>
where
    T: Serialize,
    W: AsyncWrite + Unpin,
{
    let body = postcard::to_stdvec(message).map_err(|e| invalid(e.to_string()))?;
    if body.len() > MAX_FRAME {
        return Err(invalid(format!("frame of {} bytes exceeds the limit", body.len())));
    }
    let len = u32::try_from(body.len()).map_err(|e| invalid(e.to_string()))?;
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(&body);
    writer.write_all(&buf).await?;
    writer.flush().await
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Command, wire::Request};

    #[tokio::test]
    async fn round_trip() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        let sent = Request::Command(Box::new(Command::PauseAll));
        write(&mut a, &sent).await.unwrap();
        drop(a);
        assert_eq!(read::<Request, _>(&mut b).await.unwrap(), Some(sent));
        assert_eq!(read::<Request, _>(&mut b).await.unwrap(), None);
    }

    #[tokio::test]
    async fn rejects_oversize_and_truncated() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&u32::MAX.to_le_bytes()).await.unwrap();
        assert!(read::<Request, _>(&mut b).await.is_err());

        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[10, 0, 0, 0, 1, 2]).await.unwrap();
        drop(a);
        assert!(read::<Request, _>(&mut b).await.is_err());
    }
}
