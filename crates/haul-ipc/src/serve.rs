use std::{fs::File, io, sync::Arc, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncWrite, WriteHalf},
    sync::mpsc,
    task::JoinSet,
};

use crate::{
    Client, Endpoint, frame,
    sys::{self, ServerStream},
    wire::{Hello, Request, Response},
};

#[derive(Debug, thiserror::Error)]
pub enum BindError {
    #[error("another Haul instance is running")]
    AlreadyRunning,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// The app's end of the socket; owning it makes this process the single instance.
#[derive(Debug)]
pub struct Listener {
    // Dropped before the lock, so the next instance never meets a live socket file.
    raw: sys::RawListener,
    lock: File,
}

impl Listener {
    /// Must be called within a tokio runtime.
    pub fn bind(endpoint: &Endpoint) -> Result<Self, BindError> {
        endpoint.prepare()?;
        let lock = endpoint.lock()?.ok_or(BindError::AlreadyRunning)?;
        Ok(Self { raw: sys::RawListener::bind(endpoint)?, lock })
    }

    /// Also listens at `endpoint` (e.g. inside a sandboxed browser's runtime directory), for this
    /// same instance; serve it alongside the first.
    pub fn mirror(&self, endpoint: &Endpoint) -> io::Result<Self> {
        endpoint.prepare()?;
        Ok(Self { raw: sys::RawListener::bind(endpoint)?, lock: self.lock.try_clone()? })
    }
}

/// Bridges socket clients to the in-process host behind `local` until the host goes away.
/// `on_show` runs on a runtime thread whenever a client asks for the main window.
pub async fn serve<F>(mut listener: Listener, local: Client, on_show: F)
where
    F: Fn() + Send + Sync + 'static,
{
    let on_show = Arc::new(on_show);
    let mut host = local.clone();
    // Dropping the set when we return closes every connection.
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.raw.accept() => match accepted {
                Ok(stream) => {
                    connections.spawn(connection(stream, local.clone(), Arc::clone(&on_show)));
                }
                // Usually out of file descriptors; give connections a moment to close.
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            },
            changed = host.changed() => if changed.is_err() { break },
            Some(_) = connections.join_next() => {}
        }
    }
}

async fn connection<F: Fn() + Send + Sync>(stream: ServerStream, mut local: Client, on_show: Arc<F>) {
    let (mut reader, mut writer) = tokio::io::split(stream);
    let Ok(Some(Request::Hello(peer))) = frame::read(&mut reader).await else { return };
    let ours = Hello::ours();
    if !ours.compatible(&peer) {
        let reason = format!("Haul {} is running; this is Haul {}", ours.version, peer.version);
        let _ = frame::write(&mut writer, &Response::Error(reason)).await;
        return;
    }
    if frame::write(&mut writer, &Response::Hello(ours)).await.is_err() {
        return;
    }

    // Reads run beside replies so a half-read frame is never cancelled.
    let (tx, mut requests) = mpsc::channel(16);
    let reading = async move {
        while let Ok(Some(request)) = frame::read::<Request, _>(&mut reader).await {
            if tx.send(request).await.is_err() {
                break;
            }
        }
    };
    tokio::pin!(reading);
    let mut reading_done = false;
    let mut subscribed = false;
    loop {
        let (response, last) = tokio::select! {
            () = &mut reading, if !reading_done => {
                reading_done = true;
                continue;
            }
            request = requests.recv() => match request {
                Some(request) => handle(request, &mut local, &mut subscribed, &*on_show, &mut writer).await,
                None => break,
            },
            changed = local.changed(), if subscribed => match changed {
                Ok(()) => (Response::Snapshot(Box::new(local.latest())), false),
                Err(closed) => (Response::Error(closed.to_string()), true),
            },
        };
        if frame::write(&mut writer, &response).await.is_err() || last {
            break;
        }
    }
}

/// The reply to send, and whether to hang up after it.
async fn handle<S: AsyncRead + AsyncWrite, F: Fn() + Sync>(
    request: Request,
    local: &mut Client,
    subscribed: &mut bool,
    on_show: &F,
    writer: &mut WriteHalf<S>,
) -> (Response, bool) {
    match request {
        Request::Hello(_) => (Response::Error("already greeted".into()), false),
        Request::Command(command) => match local.send(*command) {
            Ok(()) => (Response::Ack, false),
            Err(closed) => (Response::Error(closed.to_string()), true),
        },
        Request::Add(request) => match local.add(*request).await {
            Ok(added) => {
                // The task is in the snapshot by now; a follower sees it before the answer.
                if *subscribed
                    && let Err(e) = frame::write(writer, &Response::Snapshot(Box::new(local.latest()))).await
                {
                    return (Response::Error(e.to_string()), true);
                }
                (Response::Added(added), false)
            }
            Err(closed) => (Response::Error(closed.to_string()), true),
        },
        Request::Subscribe => {
            // A client of an app that's just starting gets its state, not the empty default.
            if let Err(closed) = local.ready().await {
                return (Response::Error(closed.to_string()), true);
            }
            *subscribed = true;
            let snapshot = Response::Snapshot(Box::new(local.latest()));
            match frame::write(writer, &snapshot).await {
                Ok(()) => (Response::Ack, false),
                Err(e) => (Response::Error(e.to_string()), true),
            }
        }
        Request::Show => {
            on_show();
            (Response::Ack, false)
        }
        Request::Ping => (Response::Ack, false),
        Request::Review(links) => match local.offer_review(links) {
            Ok(()) => {
                on_show();
                (Response::Ack, false)
            }
            Err(reason) => (Response::Error(reason.into()), false),
        },
    }
}
