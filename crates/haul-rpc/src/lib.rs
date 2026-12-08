//! An aria2-compatible JSON-RPC endpoint (HTTP `POST /jsonrpc` and `WebSocket`), so `AriaNg`,
//! Motrix-style front ends and aria2 scripts can drive Haul. Off by default; it listens on
//! localhost only. With no secret, requests from web pages (with an `Origin`) are refused, so
//! a site can't reach it through the browser.

#![forbid(unsafe_code)]

mod aria2;
mod http;
mod notify;
mod status;
mod ws;

use std::{io, net::Ipv6Addr, sync::Arc};

use haul_ipc::{Client, RpcSettings};
use serde_json::Value;
use tokio::{
    io::{AsyncWrite, BufReader},
    net::{TcpListener, TcpStream},
    sync::{broadcast, mpsc},
    task::JoinSet,
};

use crate::aria2::Api;

/// Serves the endpoint while Settings enable it, following changes to its port and secret,
/// until the host goes away.
pub async fn run(mut client: Client) {
    let mut serving: Option<(RpcSettings, tokio::task::JoinHandle<()>)> = None;
    loop {
        let wanted = client.peek(|s| s.totals.settings.rpc.clone());
        if serving.as_ref().map(|(s, _)| s) != Some(&wanted) {
            if let Some((_, task)) = serving.take() {
                task.abort();
            }
            if wanted.enabled {
                match bind(wanted.port).await {
                    Ok(listeners) => {
                        tracing::info!(port = wanted.port, "aria2 JSON-RPC listening on localhost");
                        let task = tokio::spawn(serve(listeners, client.clone(), wanted.secret.clone()));
                        serving = Some((wanted, task));
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, port = wanted.port, "couldn't start the aria2 JSON-RPC endpoint");
                        serving = Some((wanted, tokio::spawn(async {})));
                    }
                }
            }
        }
        if client.changed().await.is_err() {
            break;
        }
    }
    if let Some((_, task)) = serving {
        task.abort();
    }
}

/// `127.0.0.1:port`, and `[::1]:port` where IPv6 is available.
pub async fn bind(port: u16) -> io::Result<Vec<TcpListener>> {
    let mut listeners = vec![TcpListener::bind(("127.0.0.1", port)).await?];
    let port = listeners[0].local_addr()?.port();
    if let Ok(v6) = TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await {
        listeners.push(v6);
    }
    Ok(listeners)
}

/// Answers on `listeners` until dropped; `secret` is aria2's `--rpc-secret` (empty for none).
pub async fn serve(listeners: Vec<TcpListener>, client: Client, secret: String) {
    let protected = !secret.is_empty();
    let api = Arc::new(Api::new(client.clone(), secret));
    let (notes, _) = broadcast::channel(256);
    let mut tasks = JoinSet::new();
    tasks.spawn(watch(client, notes.clone()));
    for listener in listeners {
        let (api, notes) = (Arc::clone(&api), notes.clone());
        tasks.spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    // Out of file descriptors, say: let some close.
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                };
                let (api, notes) = (Arc::clone(&api), notes.subscribe());
                tokio::spawn(async move {
                    if let Err(e) = connection(stream, &api, notes, protected).await {
                        tracing::debug!(error = %e, "JSON-RPC connection ended");
                    }
                });
            }
        });
    }
    while tasks.join_next().await.is_some() {}
}

/// Turns snapshot changes into notifications for `WebSocket` clients.
async fn watch(mut client: Client, notes: broadcast::Sender<Value>) {
    let mut before = client.latest();
    while client.changed().await.is_ok() {
        let after = client.latest();
        for note in notify::changes(&before, &after) {
            let _ = notes.send(note);
        }
        before = after;
    }
}

async fn connection(
    stream: TcpStream,
    api: &Api,
    notes: broadcast::Receiver<Value>,
    protected: bool,
) -> io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    while let Some(request) = http::read(&mut read).await? {
        let keep_alive = request.keep_alive();
        let path = request.path.split('?').next().unwrap_or_default();
        if !protected && request.header("origin").is_some() {
            let body = b"Set an RPC secret in Haul's settings to use this from a web page.";
            http::respond(&mut write, "403 Forbidden", "text/plain", body, false).await?;
            return Ok(());
        }
        match (request.method.as_str(), path) {
            ("OPTIONS", _) => {
                http::respond(&mut write, "204 No Content", "text/plain", b"", keep_alive).await?;
            }
            (_, "/jsonrpc") if request.upgrade().is_some() => {
                ws::handshake(&mut write, request.upgrade().unwrap_or_default()).await?;
                return websocket(read, write, api, notes).await;
            }
            ("POST", "/jsonrpc") => {
                let reply = api.handle(&request.body).await;
                http::respond(
                    &mut write,
                    "200 OK",
                    "application/json-rpc",
                    reply.to_string().as_bytes(),
                    keep_alive,
                )
                .await?;
            }
            (_, "/jsonrpc") => {
                http::respond(&mut write, "405 Method Not Allowed", "text/plain", b"", keep_alive).await?;
            }
            _ => http::respond(&mut write, "404 Not Found", "text/plain", b"", keep_alive).await?,
        }
        if !keep_alive {
            break;
        }
    }
    Ok(())
}

async fn websocket<R, W>(
    read: R,
    mut write: W,
    api: &Api,
    mut notes: broadcast::Receiver<Value>,
) -> io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    // Frames are read on their own task: a read cut short by a notification would lose bytes.
    let (tx, mut messages) = mpsc::channel(16);
    let reader = tokio::spawn(async move {
        let mut read = read;
        loop {
            let message = ws::read(&mut read).await;
            let end = !matches!(message, Ok(ws::Message::Text(_) | ws::Message::Ping(_)));
            if tx.send(message).await.is_err() || end {
                break;
            }
        }
    });
    let result = async {
        loop {
            tokio::select! {
                message = messages.recv() => match message {
                    Some(Ok(ws::Message::Text(text))) => {
                        let reply = api.handle(text.as_bytes()).await;
                        ws::text(&mut write, &reply.to_string()).await?;
                    }
                    Some(Ok(ws::Message::Ping(data))) => ws::write(&mut write, 0xA, &data).await?,
                    Some(Ok(ws::Message::Close)) | None => {
                        let _ = ws::write(&mut write, 0x8, &[]).await;
                        return Ok(());
                    }
                    Some(Err(e)) => return Err(e),
                },
                note = notes.recv() => match note {
                    Ok(note) => ws::text(&mut write, &note.to_string()).await?,
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                },
            }
        }
    }
    .await;
    reader.abort();
    result
}
