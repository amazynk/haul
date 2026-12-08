use std::{
    collections::VecDeque,
    io,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use tokio::{
    io::{AsyncWriteExt, ReadHalf, WriteHalf},
    sync::{mpsc, oneshot, watch},
};

use crate::{
    AddRequest, Added, Closed, Command, Endpoint, Snapshot, frame,
    sys::{self, ClientStream},
    wire::{Hello, Request, Response},
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("Haul isn't running")]
    NotRunning(#[source] io::Error),
    #[error("{0}")]
    Incompatible(String),
    #[error("couldn't start Haul")]
    Start(#[source] io::Error),
    #[error("Haul didn't start in time")]
    Timeout,
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RequestError {
    #[error(transparent)]
    Closed(#[from] Closed),
    #[error("{0}")]
    Rejected(String),
}

/// `Some` for an [`Request::Add`]'s answer.
type Reply = oneshot::Sender<Result<Option<Added>, String>>;

/// Replies owed by the app, in request order; `None` once the connection is gone.
type Pending = Arc<Mutex<Option<VecDeque<Reply>>>>;

/// A [`crate::Client`] for another process, over the local socket. Cheap to clone.
#[derive(Debug, Clone)]
pub struct RemoteClient {
    requests: mpsc::UnboundedSender<(Request, Reply)>,
    snapshot: watch::Receiver<Snapshot>,
    server: Hello,
}

impl RemoteClient {
    /// Connects to the running app; must be called within a tokio runtime.
    pub async fn connect(endpoint: &Endpoint) -> Result<Self, ConnectError> {
        let stream = sys::connect(endpoint).await.map_err(ConnectError::NotRunning)?;
        let (mut reader, mut writer) = tokio::io::split(stream);
        let server = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake(&mut reader, &mut writer))
            .await
            .map_err(|_| ConnectError::Io(io::ErrorKind::TimedOut.into()))??;

        let (requests, rx) = mpsc::unbounded_channel();
        let (snapshot_tx, snapshot) = watch::channel(Snapshot::default());
        let pending: Pending = Arc::new(Mutex::new(Some(VecDeque::new())));
        let (stop, stopped) = oneshot::channel();
        tokio::spawn(write_loop(writer, rx, Arc::clone(&pending), stop));
        tokio::spawn(read_loop(reader, snapshot_tx, pending, stopped));
        Ok(Self { requests, snapshot, server })
    }

    /// The app's version.
    pub fn server(&self) -> &Hello {
        &self.server
    }

    /// Queues a command without waiting for the app to take it.
    pub fn send(&self, command: Command) -> Result<(), Closed> {
        let (reply, _) = oneshot::channel();
        self.requests.send((Request::Command(Box::new(command)), reply)).map_err(|_| Closed)
    }

    /// Sends a command and waits until the app has taken it.
    pub async fn call(&self, command: Command) -> Result<(), RequestError> {
        self.request(Request::Command(Box::new(command))).await
    }

    /// Adds a download and waits for what came of it: the new task, or the one already in
    /// the list for that link. After [`Self::subscribe`], the snapshot showing it has arrived
    /// by the time this returns.
    pub async fn add(&self, request: AddRequest) -> Result<Added, RequestError> {
        match self.answer(Request::Add(Box::new(request))).await? {
            Some(added) => Ok(added),
            None => Err(RequestError::Rejected("the app didn't say what it added".into())),
        }
    }

    /// Starts receiving snapshots; the current one is in [`Self::latest`] once this returns.
    pub async fn subscribe(&self) -> Result<(), RequestError> {
        self.request(Request::Subscribe).await
    }

    /// Raises the app's main window.
    pub async fn show(&self) -> Result<(), RequestError> {
        self.request(Request::Show).await
    }

    /// Offers a selection to the desktop without adding any downloads.
    pub async fn review(&self, links: Vec<crate::ReviewLink>) -> Result<(), RequestError> {
        self.request(Request::Review(links)).await
    }

    pub async fn ping(&self) -> Result<(), RequestError> {
        self.request(Request::Ping).await
    }

    /// The latest snapshot, marking it seen.
    pub fn latest(&mut self) -> Snapshot {
        self.snapshot.borrow_and_update().clone()
    }

    /// Waits until the snapshot differs from the last one seen; needs [`Self::subscribe`].
    pub async fn changed(&mut self) -> Result<(), Closed> {
        self.snapshot.changed().await.map_err(|_| Closed)
    }

    /// Whether a snapshot arrived that `latest` hasn't returned yet.
    pub fn has_changed(&self) -> bool {
        self.snapshot.has_changed().unwrap_or(false)
    }

    async fn request(&self, request: Request) -> Result<(), RequestError> {
        self.answer(request).await.map(drop)
    }

    async fn answer(&self, request: Request) -> Result<Option<Added>, RequestError> {
        let (reply, rx) = oneshot::channel();
        self.requests.send((request, reply)).map_err(|_| Closed)?;
        rx.await.map_err(|_| Closed)?.map_err(RequestError::Rejected)
    }
}

async fn handshake(
    reader: &mut ReadHalf<ClientStream>,
    writer: &mut WriteHalf<ClientStream>,
) -> Result<Hello, ConnectError> {
    let ours = Hello::ours();
    frame::write(writer, &Request::Hello(ours.clone())).await?;
    let unrecognised = || ConnectError::Incompatible("a different version of Haul is running".into());
    match frame::read(reader).await {
        Ok(Some(Response::Hello(theirs))) if theirs.compatible(&ours) => Ok(theirs),
        Ok(Some(Response::Error(reason))) => Err(ConnectError::Incompatible(reason)),
        Ok(None) => Err(ConnectError::Io(io::ErrorKind::UnexpectedEof.into())),
        Err(e) if e.kind() != io::ErrorKind::InvalidData => Err(e.into()),
        _ => Err(unrecognised()),
    }
}

async fn write_loop(
    mut writer: WriteHalf<ClientStream>,
    mut requests: mpsc::UnboundedReceiver<(Request, Reply)>,
    pending: Pending,
    _stop: oneshot::Sender<()>,
) {
    while let Some((request, reply)) = requests.recv().await {
        match pending.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            Some(queue) => queue.push_back(reply),
            None => break,
        }
        if frame::write(&mut writer, &request).await.is_err() {
            break;
        }
    }
    let _ = writer.shutdown().await;
}

async fn read_loop(
    mut reader: ReadHalf<ClientStream>,
    snapshot: watch::Sender<Snapshot>,
    pending: Pending,
    mut stopped: oneshot::Receiver<()>,
) {
    loop {
        let response = tokio::select! {
            response = frame::read(&mut reader) => response,
            // Every client handle is gone; nothing will read what's left.
            _ = &mut stopped => break,
        };
        let reply = match response {
            Ok(Some(Response::Snapshot(snap))) => {
                snapshot.send_replace(*snap);
                continue;
            }
            Ok(Some(Response::Ack)) => Ok(None),
            Ok(Some(Response::Added(added))) => Ok(Some(added)),
            Ok(Some(Response::Error(reason))) => Err(reason),
            Ok(Some(Response::Hello(_)) | None) | Err(_) => break,
        };
        let next =
            pending.lock().unwrap_or_else(PoisonError::into_inner).as_mut().and_then(VecDeque::pop_front);
        if let Some(next) = next {
            let _ = next.send(reply);
        }
    }
    // Owed replies resolve as `Closed` when dropped here.
    pending.lock().unwrap_or_else(PoisonError::into_inner).take();
}
