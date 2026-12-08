//! Requests and responses are length-prefixed JSON; file data follows a `Data` response raw.

use std::io;

use haul_engine::Validator;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::catalog::{Offer, Query, ShareId};

const MAX_MESSAGE: u32 = 64 << 10;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum Request {
    /// Starts pairing: the client's SPAKE2 message, and the port it listens on.
    Pair {
        name: String,
        port: u16,
        spake: Vec<u8>,
    },
    /// Proves the client derived the same key for the same two certificates.
    Confirm {
        mac: Vec<u8>,
    },
    Have {
        query: Query,
    },
    /// Bytes `start..end` of a shared file; the response may cover only a prefix.
    Read {
        id: ShareId,
        start: u64,
        end: u64,
        validator: Option<Validator>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum Response {
    Pair {
        name: String,
        spake: Vec<u8>,
    },
    Confirmed {
        mac: Vec<u8>,
    },
    Have {
        offer: Option<Offer>,
    },
    /// `len` bytes follow.
    Data {
        len: u64,
    },
    Error {
        error: Refusal,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    #[error("not paired with this instance")]
    NotPaired,
    #[error("the other instance isn't pairing")]
    NotPairing,
    #[error("wrong pairing code")]
    WrongCode,
    #[error("the file is no longer shared")]
    Gone,
    #[error("the shared file changed")]
    Changed,
    #[error("that part of the file isn't there yet")]
    Unavailable,
    #[error("unexpected request")]
    Unexpected,
}

pub(crate) async fn send<T: Serialize>(io: &mut (impl AsyncWrite + Unpin), message: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec(message)?;
    let len = u32::try_from(bytes.len()).ok().filter(|l| *l <= MAX_MESSAGE).ok_or_else(too_big)?;
    io.write_all(&len.to_be_bytes()).await?;
    io.write_all(&bytes).await?;
    io.flush().await
}

/// `None` when the other side closed the connection between messages.
pub(crate) async fn receive<T: DeserializeOwned>(io: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<T>> {
    let mut len = [0; 4];
    match io.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len);
    if len > MAX_MESSAGE {
        return Err(too_big());
    }
    let mut bytes = vec![0; len as usize];
    io.read_exact(&mut bytes).await?;
    Ok(Some(serde_json::from_slice(&bytes)?))
}

fn too_big() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "message too large")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn round_trip_and_limits() {
        let (mut a, mut b) = tokio::io::duplex(1 << 20);
        send(&mut a, &Request::Read { id: ShareId(3), start: 1, end: 9, validator: None }).await.unwrap();
        let got: Request = receive(&mut b).await.unwrap().unwrap();
        assert!(matches!(got, Request::Read { id: ShareId(3), start: 1, end: 9, validator: None }));
        a.write_all(&(MAX_MESSAGE + 1).to_be_bytes()).await.unwrap();
        assert!(receive::<Request>(&mut b).await.is_err());
        drop(a);
        assert!(receive::<Request>(&mut b).await.unwrap().is_none());
    }
}
