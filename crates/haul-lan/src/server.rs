use std::{
    io,
    net::SocketAddr,
    sync::{Arc, PoisonError, atomic::Ordering},
    time::Duration,
};

use haul_engine::Validator;
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};

use crate::{
    Inner,
    catalog::{ShareId, available},
    identity::Fingerprint,
    pairing::{self, Role, Window},
    peers::Peer,
    proto::{Refusal, Request, Response, receive, send},
};

/// Idle connections are closed after this long.
const IDLE: Duration = Duration::from_secs(60);

type Stream = TlsStream<TcpStream>;

/// Serves peers until the task is aborted, which also ends every open connection.
pub(crate) async fn run(inner: Arc<Inner>, listener: TcpListener, acceptor: TlsAcceptor) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((tcp, remote)) => {
                    let (inner, acceptor) = (Arc::clone(&inner), acceptor.clone());
                    connections.spawn(async move {
                        if let Err(e) = handle(&inner, &acceptor, tcp, remote).await {
                            tracing::debug!(%remote, error = %e, "LAN connection ended");
                        }
                    });
                }
                Err(e) => {
                    tracing::debug!(error = %e, "LAN accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(_) = connections.join_next() => {}
        }
    }
}

async fn handle(inner: &Inner, acceptor: &TlsAcceptor, tcp: TcpStream, remote: SocketAddr) -> io::Result<()> {
    tcp.set_nodelay(true)?;
    let mut stream = tokio::time::timeout(IDLE, acceptor.accept(tcp)).await.map_err(|_| timed_out())??;
    let client = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(<[_]>::first)
        .map(|cert| Fingerprint::of(cert))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no client certificate"))?;
    loop {
        let Some(request) =
            tokio::time::timeout(IDLE, receive(&mut stream)).await.map_err(|_| timed_out())??
        else {
            return Ok(());
        };
        if let Request::Pair { name, port, spake } = request {
            return pair(inner, &mut stream, client, SocketAddr::new(remote.ip(), port), name, &spake).await;
        }
        if !inner.is_paired(client) {
            return refuse(&mut stream, Refusal::NotPaired).await;
        }
        match request {
            Request::Have { query } => {
                send(&mut stream, &Response::Have { offer: inner.catalog.find(&query) }).await?;
            }
            Request::Read { id, start, end, validator } => {
                read(inner, &mut stream, id, start, end, validator.as_ref()).await?;
            }
            Request::Pair { .. } | Request::Confirm { .. } => {
                return refuse(&mut stream, Refusal::Unexpected).await;
            }
        }
    }
}

async fn refuse(stream: &mut Stream, refusal: Refusal) -> io::Result<()> {
    send(stream, &Response::Error { error: refusal }).await?;
    stream.shutdown().await
}

/// Sends what is on disk of `start..end`, from `start` on; an error keeps the connection usable.
async fn read(
    inner: &Inner,
    stream: &mut Stream,
    id: ShareId,
    start: u64,
    end: u64,
    validator: Option<&Validator>,
) -> io::Result<()> {
    let Some(file) = inner.catalog.get(id) else {
        return send(stream, &Response::Error { error: Refusal::Gone }).await;
    };
    if validator.is_some_and(|v| Some(v) != file.validator.as_ref()) {
        return send(stream, &Response::Error { error: Refusal::Changed }).await;
    }
    let len = available(&file.have, start, end.min(file.size));
    if len == 0 {
        return send(stream, &Response::Error { error: Refusal::Unavailable }).await;
    }
    let mut disk = match tokio::fs::File::open(&file.path).await {
        Ok(disk) => disk,
        Err(e) => {
            tracing::debug!(path = %file.path.display(), error = %e, "shared file is gone");
            return send(stream, &Response::Error { error: Refusal::Gone }).await;
        }
    };
    disk.seek(io::SeekFrom::Start(start)).await?;
    send(stream, &Response::Data { len }).await?;
    let copied = tokio::io::copy(&mut disk.take(len), stream).await?;
    inner.served.fetch_add(copied, Ordering::Relaxed);
    if copied < len {
        // The peer expects `len` bytes; closing tells it the response is cut short.
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "shared file is shorter than recorded"));
    }
    stream.flush().await
}

/// The server half of pairing; see [`crate::pairing`].
async fn pair(
    inner: &Inner,
    stream: &mut Stream,
    client: Fingerprint,
    addr: SocketAddr,
    name: String,
    theirs: &[u8],
) -> io::Result<()> {
    let code = {
        let mut window = inner.pairing.lock().unwrap_or_else(PoisonError::into_inner);
        window.as_mut().and_then(Window::attempt).map(str::to_owned)
    };
    let Some(code) = code else {
        return refuse(stream, Refusal::NotPairing).await;
    };
    let (spake, message) = pairing::start(&code);
    send(stream, &Response::Pair { name: inner.name.clone(), spake: message }).await?;
    let Ok(key) = spake.finish(theirs) else {
        return refuse(stream, Refusal::WrongCode).await;
    };
    let confirm = tokio::time::timeout(IDLE, receive(stream)).await.map_err(|_| timed_out())??;
    let Some(Request::Confirm { mac }) = confirm else {
        return refuse(stream, Refusal::Unexpected).await;
    };
    if !pairing::verify(&key, Role::Client, inner.fingerprint, client, &mac) {
        return refuse(stream, Refusal::WrongCode).await;
    }
    let name: String = name.chars().filter(|c| !c.is_control()).take(60).collect();
    inner.peers().add(Peer { fingerprint: client, name, addr: Some(addr) })?;
    *inner.pairing.lock().unwrap_or_else(PoisonError::into_inner) = None;
    let mac = pairing::mac(&key, Role::Server, inner.fingerprint, client);
    send(stream, &Response::Confirmed { mac }).await
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "peer went quiet")
}
