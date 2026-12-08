#![allow(clippy::unwrap_used, clippy::expect_used, dead_code, unreachable_pub)]

use std::{
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use haul_engine::part_path;
use haul_host::{HostConfig, LatencyProbe};
use haul_ipc::{AddRequest, Client, Command, Snapshot, State, TaskView};
use haul_platform::{Inhibitor, Metered, PowerSource, System, trash::Trash};
use haul_store::Store;
use haul_testkit::{QuirkServer, pattern};
use haul_unpack::{Invocation, Ran, Runner};
use tokio::task::JoinHandle;

pub const MIB: u64 = 1 << 20;

/// Stands in for the OS: never sleeps the machine, records what was asked.
#[derive(Debug)]
pub struct FakeSystem {
    pub power: Mutex<PowerSource>,
    pub metered: Mutex<Metered>,
    pub sleeps: AtomicUsize,
    /// As in a Flatpak not given logind: sleeping can't work.
    pub sleep_forbidden: AtomicBool,
    /// Keep-awake locks currently held.
    pub awake: Arc<AtomicUsize>,
    pub awake_taken: AtomicUsize,
    /// Wake-ups armed and cancelled; never real ones.
    pub wakes: Mutex<Vec<u64>>,
    pub cancelled_wakes: Mutex<Vec<u64>>,
    /// The user's idle time; `None` as if the desktop wouldn't say. Never the real session.
    pub idle: Mutex<Option<Duration>>,
}

impl Default for FakeSystem {
    fn default() -> Self {
        Self {
            power: Mutex::new(PowerSource::Ac),
            metered: Mutex::new(Metered::No),
            sleeps: AtomicUsize::new(0),
            sleep_forbidden: AtomicBool::new(false),
            awake: Arc::default(),
            awake_taken: AtomicUsize::new(0),
            wakes: Mutex::default(),
            cancelled_wakes: Mutex::default(),
            idle: Mutex::new(None),
        }
    }
}

struct Held(Arc<AtomicUsize>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl System for FakeSystem {
    fn power_source(&self) -> PowerSource {
        *self.power.lock().unwrap()
    }

    fn metered(&self) -> Metered {
        *self.metered.lock().unwrap()
    }

    fn sleep(&self) -> io::Result<()> {
        self.sleeps.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn can_sleep(&self) -> bool {
        !self.sleep_forbidden.load(Ordering::SeqCst)
    }

    fn keep_awake(&self, _reason: &str) -> io::Result<Inhibitor> {
        self.awake_taken.fetch_add(1, Ordering::SeqCst);
        self.awake.fetch_add(1, Ordering::SeqCst);
        Ok(Inhibitor::new(Held(Arc::clone(&self.awake))))
    }

    fn schedule_wake(&self, at: u64) -> io::Result<()> {
        self.wakes.lock().unwrap().push(at);
        Ok(())
    }

    fn cancel_wake(&self, at: u64) -> io::Result<()> {
        self.cancelled_wakes.lock().unwrap().push(at);
        Ok(())
    }

    fn idle_time(&self) -> Option<Duration> {
        *self.idle.lock().unwrap()
    }
}

/// Polite mode's round trips, set by the test.
#[derive(Debug)]
pub struct FakeProbe {
    pub rtt: Mutex<Duration>,
}

impl Default for FakeProbe {
    fn default() -> Self {
        Self { rtt: Mutex::new(Duration::from_millis(20)) }
    }
}

impl FakeProbe {
    pub fn set(&self, ms: u64) {
        *self.rtt.lock().unwrap() = Duration::from_millis(ms);
    }
}

impl LatencyProbe for FakeProbe {
    fn rtt(&self, _host: String, _port: u16) -> Pin<Box<dyn Future<Output = Option<Duration>> + Send + '_>> {
        let rtt = *self.rtt.lock().unwrap();
        Box::pin(async move { Some(rtt) })
    }
}

/// Records Baler and installer commands and returns queued responses, then empty successes.
#[derive(Debug, Default)]
pub struct FakeRunner {
    pub calls: Mutex<Vec<Invocation>>,
    pub spawned: Mutex<Vec<Invocation>>,
    pub replies: Mutex<std::collections::VecDeque<Ran>>,
    pub integrated_baler_gui: Mutex<bool>,
    pub gui_checks: Mutex<Vec<Invocation>>,
}

impl FakeRunner {
    pub fn reply(&self, success: bool, stderr: &str) {
        self.replies.lock().unwrap().push_back(Ran { success, stderr: stderr.to_owned() });
    }

    pub fn calls(&self) -> Vec<Invocation> {
        self.calls.lock().unwrap().clone()
    }
}

impl Runner for FakeRunner {
    fn run(&self, call: Invocation) -> Pin<Box<dyn Future<Output = io::Result<Ran>> + Send + '_>> {
        let reply = if call.args.last().is_some_and(|a| a == "--help") {
            self.gui_checks.lock().unwrap().push(call);
            Ran { success: *self.integrated_baler_gui.lock().unwrap(), stderr: String::new() }
        } else {
            self.calls.lock().unwrap().push(call);
            self.replies.lock().unwrap().pop_front().unwrap_or(Ran { success: true, stderr: String::new() })
        };
        Box::pin(async move { Ok(reply) })
    }

    fn spawn(&self, call: Invocation) -> io::Result<()> {
        self.spawned.lock().unwrap().push(call);
        Ok(())
    }
}

/// Records what would have gone to the Trash; never the real one.
#[derive(Debug, Default)]
pub struct FakeTrash {
    pub trashed: Mutex<Vec<PathBuf>>,
}

impl Trash for FakeTrash {
    fn trash(&self, path: &Path) -> io::Result<()> {
        self.trashed.lock().unwrap().push(path.to_owned());
        Ok(())
    }
}

/// A host on a fresh store in a temporary directory.
pub struct Setup {
    pub dir: tempfile::TempDir,
    pub system: Arc<FakeSystem>,
    pub probe: Arc<FakeProbe>,
    pub runner: Arc<FakeRunner>,
    pub trash: Arc<FakeTrash>,
}

impl Setup {
    pub fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            system: Arc::default(),
            probe: Arc::default(),
            runner: Arc::default(),
            trash: Arc::default(),
        }
    }

    /// Search root for Baler and its installer, with `places/bin` on the test PATH.
    pub fn places(&self) -> PathBuf {
        self.dir.path().join("places")
    }

    pub fn downloads(&self) -> PathBuf {
        self.dir.path().join("downloads")
    }

    pub fn store(&self) -> Arc<Store> {
        Arc::new(Store::open(&self.dir.path().join("state.redb")).unwrap())
    }

    pub fn config(&self, max_active: usize) -> HostConfig {
        let mut config = HostConfig::new(self.downloads());
        config.max_active = max_active;
        // Tests count on a fixed number; Auto has tests of its own.
        config.auto = false;
        config.options.ramp.warm = Duration::from_millis(200);
        config.options.ramp.window = Duration::from_millis(400);
        config.options.policy.min_split = 256 << 10;
        config.options.checkpoint_every = Duration::from_millis(200);
        config.options.boot_id = Some("test-boot".into());
        config.system = self.system.clone();
        config.sleep_grace = Duration::from_millis(300);
        config.poll_every = Duration::from_millis(100);
        config.pace_every = Duration::from_millis(250);
        config.latency = self.probe.clone();
        config.probe_every = Duration::from_millis(50);
        config.balance_every = Duration::from_millis(200);
        // Not whatever yt-dlp this machine has on PATH (asking its version would publish).
        config.ytdlp = Some(self.dir.path().join("no-yt-dlp"));
        // Never this machine's baler, Suite, Trash or home.
        let places = self.places();
        config.baler_places = haul_unpack::Places {
            path: Some(places.join("bin").into_os_string()),
            home: Some(places.join("home")),
            data: Some(places.join("data")),
            root: places.join("sys"),
            os: haul_unpack::baler::Os::Linux,
            host_spawn: None,
        };
        config.runner = self.runner.clone();
        config.trash = self.trash.clone();
        config.playlists = Some(self.dir.path().join("playlists"));
        config.shortest_watch = Duration::ZERO;
        config
    }

    pub fn start(&self, max_active: usize) -> (Client, JoinHandle<()>) {
        self.start_with(self.config(max_active))
    }

    pub fn start_with(&self, config: HostConfig) -> (Client, JoinHandle<()>) {
        let (client, server) = haul_ipc::channel();
        (client, tokio::spawn(haul_host::run(server, self.store(), config)))
    }
}

/// The testkit serves the same file at every path; distinct names keep tasks apart.
pub fn url(srv: &QuirkServer, name: &str) -> String {
    srv.url().replace("file.bin", name)
}

pub fn add(client: &Client, url: String, paused: bool) {
    client.send(Command::Add(AddRequest { url, paused, ..AddRequest::default() })).unwrap();
}

/// Waits for a snapshot satisfying `ok`, checking `each` on every one seen.
pub async fn until(
    client: &mut Client,
    ok: impl Fn(&Snapshot) -> bool,
    mut each: impl FnMut(&Snapshot),
) -> Snapshot {
    let wait = async {
        loop {
            let snap = client.latest();
            each(&snap);
            if ok(&snap) {
                return snap;
            }
            client.changed().await.unwrap();
        }
    };
    // Generous: a busy machine only makes the host slower, and a wait that holds returns at once.
    match tokio::time::timeout(Duration::from_mins(3), wait).await {
        Ok(snap) => snap,
        Err(_) => panic!("timed out waiting for host; its tasks: {:#?}", client.latest().tasks),
    }
}

pub async fn wait(client: &mut Client, ok: impl Fn(&Snapshot) -> bool) -> Snapshot {
    until(client, ok, |_| {}).await
}

pub fn all_done(snap: &Snapshot, n: usize) -> bool {
    snap.tasks.len() == n && snap.tasks.iter().all(|t| t.state == State::Done)
}

pub fn assert_pattern(path: &Path, size: u64) {
    let data = std::fs::read(path).unwrap();
    assert_eq!(data.len() as u64, size);
    assert_eq!(pattern::first_mismatch(0, &data), None);
    assert!(!part_path(path).exists());
}

pub fn running(t: &TaskView) -> bool {
    matches!(t.state, State::Probing | State::Running | State::Throttled(_))
}

pub async fn shut_down(client: Client, host: JoinHandle<()>) {
    drop(client);
    tokio::time::timeout(Duration::from_mins(1), host).await.unwrap().unwrap();
}

/// Polls `ok` until it holds or `limit` passes.
pub async fn eventually(limit: Duration, ok: impl Fn() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    while tokio::time::Instant::now() < deadline {
        if ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    ok()
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}
