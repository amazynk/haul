#![allow(clippy::unwrap_used)]

use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use haul_ipc::{
    BindError, Closed, Command, ConnectError, Endpoint, Listener, RemoteClient, RequestError, Server,
    Snapshot, Totals, channel, serve,
};
use tokio::{task::JoinHandle, time::timeout};

const WAIT: Duration = Duration::from_secs(30);

struct App {
    _dir: tempfile::TempDir,
    endpoint: Endpoint,
    server: Server,
    shows: Arc<AtomicU32>,
    serving: JoinHandle<()>,
}

fn start() -> App {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::new(dir.path().join("ipc"));
    let (client, server) = channel();
    let shows = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&shows);
    let listener = Listener::bind(&endpoint).unwrap();
    let serving = tokio::spawn(serve(listener, client, move || {
        counter.fetch_add(1, Ordering::SeqCst);
    }));
    App { _dir: dir, endpoint, server, shows, serving }
}

fn snapshot(active: u32) -> Snapshot {
    Snapshot { tasks: vec![], totals: Totals { active, ..Totals::default() } }
}

#[tokio::test(flavor = "multi_thread")]
async fn round_trip() {
    let mut app = start();
    let mut remote = RemoteClient::connect(&app.endpoint).await.unwrap();
    assert_eq!(remote.server().version, env!("CARGO_PKG_VERSION"));

    remote.call(Command::PauseAll).await.unwrap();
    assert_eq!(timeout(WAIT, app.server.recv()).await.unwrap(), Some(Command::PauseAll));
    remote.send(Command::ResumeAll).unwrap();
    assert_eq!(timeout(WAIT, app.server.recv()).await.unwrap(), Some(Command::ResumeAll));

    app.server.publish(snapshot(1));
    remote.subscribe().await.unwrap();
    assert_eq!(remote.latest(), snapshot(1));
    app.server.publish(snapshot(2));
    timeout(WAIT, remote.changed()).await.unwrap().unwrap();
    assert_eq!(remote.latest(), snapshot(2));
    assert!(!remote.has_changed());

    remote.show().await.unwrap();
    remote.ping().await.unwrap();
    assert_eq!(app.shows.load(Ordering::SeqCst), 1);
}

/// A client of an app that's still starting (its host hasn't published yet) gets the host's
/// first snapshot when it subscribes, never the empty default the channel starts with.
#[tokio::test(flavor = "multi_thread")]
async fn subscribing_while_the_app_starts_waits_for_its_state() {
    let app = start();
    let mut remote = RemoteClient::connect(&app.endpoint).await.unwrap();
    let subscribing = tokio::spawn(async move {
        remote.subscribe().await.unwrap();
        remote.latest()
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!subscribing.is_finished(), "nothing published yet");
    app.server.publish(snapshot(4));
    assert_eq!(timeout(WAIT, subscribing).await.unwrap().unwrap(), snapshot(4));
}

#[tokio::test(flavor = "multi_thread")]
async fn multiple_clients() {
    let mut app = start();
    let mut a = RemoteClient::connect(&app.endpoint).await.unwrap();
    let mut b = RemoteClient::connect(&app.endpoint).await.unwrap();
    app.server.publish(snapshot(0));
    for remote in [&mut a, &mut b] {
        remote.subscribe().await.unwrap();
        assert_eq!(remote.latest(), snapshot(0));
    }

    app.server.publish(snapshot(3));
    for remote in [&mut a, &mut b] {
        timeout(WAIT, remote.changed()).await.unwrap().unwrap();
        assert_eq!(remote.latest(), snapshot(3));
    }

    a.call(Command::PauseAll).await.unwrap();
    b.call(Command::ResumeAll).await.unwrap();
    assert_eq!(app.server.recv().await, Some(Command::PauseAll));
    assert_eq!(app.server.recv().await, Some(Command::ResumeAll));
}

#[tokio::test(flavor = "multi_thread")]
async fn client_disconnect_leaves_others_working() {
    let mut app = start();
    app.server.publish(snapshot(4));
    let gone = RemoteClient::connect(&app.endpoint).await.unwrap();
    gone.subscribe().await.unwrap();
    drop(gone);

    let mut remote = RemoteClient::connect(&app.endpoint).await.unwrap();
    remote.subscribe().await.unwrap();
    assert_eq!(remote.latest(), snapshot(4));
    remote.call(Command::PauseAll).await.unwrap();
    assert_eq!(app.server.recv().await, Some(Command::PauseAll));
}

#[tokio::test(flavor = "multi_thread")]
async fn host_gone_closes_clients_and_frees_the_endpoint() {
    let app = start();
    app.server.publish(snapshot(0));
    let mut remote = RemoteClient::connect(&app.endpoint).await.unwrap();
    remote.subscribe().await.unwrap();
    remote.latest();
    assert!(matches!(Listener::bind(&app.endpoint), Err(BindError::AlreadyRunning)));

    drop(app.server);
    timeout(WAIT, app.serving).await.unwrap().unwrap();
    assert_eq!(timeout(WAIT, remote.changed()).await.unwrap(), Err(Closed));
    assert_eq!(remote.call(Command::PauseAll).await, Err(RequestError::Closed(Closed)));
    assert!(matches!(RemoteClient::connect(&app.endpoint).await, Err(ConnectError::NotRunning(_))));
    Listener::bind(&app.endpoint).unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn socket_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let app = start();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(app.endpoint.dir()), 0o700);
    assert_eq!(mode(&app.endpoint.dir().join("haul.sock")), 0o600);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn deep_directories_still_work() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::new(dir.path().join("a-rather-long-directory-name".repeat(4)).join("ipc"));
    let (client, mut server) = channel();
    tokio::spawn(serve(Listener::bind(&endpoint).unwrap(), client, || {}));
    RemoteClient::connect(&endpoint).await.unwrap().call(Command::PauseAll).await.unwrap();
    assert_eq!(server.recv().await, Some(Command::PauseAll));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn mirror_reaches_the_same_app() {
    let dir = tempfile::tempdir().unwrap();
    let (client, mut server) = channel();
    let main = Listener::bind(&Endpoint::new(dir.path().join("ipc"))).unwrap();
    let sandbox = Endpoint::snap(dir.path(), "chromium");
    assert_eq!(sandbox.dir(), dir.path().join("snap.chromium/haul/ipc"));
    let mirror = main.mirror(&sandbox).unwrap();
    tokio::spawn(serve(main, client.clone(), || {}));
    tokio::spawn(serve(mirror, client, || {}));

    let remote = RemoteClient::connect(&sandbox).await.unwrap();
    remote.call(Command::PauseAll).await.unwrap();
    assert_eq!(timeout(WAIT, server.recv()).await.unwrap(), Some(Command::PauseAll));
    // The mirror shares the instance lock.
    assert!(matches!(Listener::bind(&Endpoint::new(dir.path().join("ipc"))), Err(BindError::AlreadyRunning)));
}
