//! Records the frames of the demo video: the real engine host and the real app windows, downloading
//! from shaped servers on localhost. Every frame comes from Haul's own windows (`App::snapshots`),
//! never from the screen.
//!
//! `HAUL_HOME=<empty dir> cargo run --release -p haul-app --example record -- <frames-dir>`
//!
//! Writes `<frames-dir>/<window>/<n>.png` (main, popover, pill) at about 15 per second, with
//! `frames.tsv` (frame, ms since start, window) and `cues.tsv` (ms, caption) for the compositor.
//! `packaging/demo.sh` runs it and encodes the video. The servers sit behind a SOCKS proxy that
//! answers only for the made-up mirrors below, so nothing leaves the machine.

#![allow(clippy::print_stderr, reason = "progress for the person running it")]

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    fmt::Write as _,
    io::Write as _,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use haul_host::{HostConfig, TorrentConfig};
use haul_ipc::{AddRequest, Client, Command, HostSettings, Proxy, State};
use haul_platform::{Inhibitor, Metered, PowerSource};
use haul_testkit::{QuirkServer, Quirks, pattern};
use haul_torrent::{Phase, Torrents, testing::Tracker};
use haul_types::{Rate, TaskId};
use haul_ui::{Floating, MiniModeSettings, ThemeChoice};
use sha2::Digest as _;
use slint::{Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    runtime::Runtime,
};

const FPS: u64 = 15;
const MB: u64 = 1_000_000;
const MIB: u64 = 1 << 20;

/// A file on a made-up mirror: where it lives and how the server behaves.
struct Site {
    host: &'static str,
    path: &'static str,
    size: u64,
    quirks: Quirks,
}

impl Site {
    fn new(host: &'static str, path: &'static str, size: u64, per_conn: u64, conns: usize) -> Self {
        let quirks = Quirks { conn_rate: Some(per_conn), max_conns: Some(conns), ..Quirks::default() };
        Self { host, path, size, quirks }
    }

    fn url(&self) -> String {
        format!("http://{}{}", self.host, self.path)
    }
}

fn sites() -> Vec<Site> {
    let mut throttled = Site::new(
        "mirror.example.net",
        "/blender/release/Blender5.1/blender-5.1.0-linux-x64.tar.xz",
        368 * MB,
        3_200_000,
        8,
    );
    throttled.quirks.reject_first = 3;
    throttled.quirks.retry_after = Some(3);
    vec![
        Site::new("cdn.example.org", "/fonts/Inter-4.1.zip", 13_900_000, 8 * MB, 2),
        Site::new(
            "files.example.org",
            "/libreoffice/stable/25.8.3/LibreOffice_25.8.3_Linux_x86-64_deb.tar.gz",
            231 * MB,
            40 * MB,
            4,
        ),
        Site::new(
            "releases.example.com",
            "/26.04/ubuntu-26.04-desktop-amd64.iso",
            6_115 * MIB,
            3_400_000,
            12,
        ),
        Site::new(
            "dl.example.org",
            "/fedora/44/Workstation/x86_64/iso/Fedora-Workstation-Live-44-1.6.x86_64.iso",
            2_496 * MIB,
            2_300_000,
            8,
        ),
        throttled,
        Site::new("cdimage.example.org", DEBIAN, 754 * MIB, 4_200_000, 6),
        Site::new("ftp.de.example.org", DEBIAN, 754 * MIB, 4_200_000, 6),
    ]
}

const DEBIAN: &str = "/debian-cd/13.2.0/amd64/iso-cd/debian-13.2.0-amd64-netinst.iso";
const TORRENT: &str = "archlinux-2026.11.01-x86_64.iso";
const TORRENT_SIZE: usize = 412 * (1 << 20);

/// Servers, the proxy that routes the mirrors' names to them, and a torrent swarm.
struct Fixtures {
    _servers: Vec<QuirkServer>,
    proxy: SocketAddr,
    tracker: Tracker,
    seeder: Torrents,
    torrent: Vec<u8>,
    swarm: PathBuf,
    /// The peer that fetches the torrent back from the app; runs until the process ends.
    leecher: std::sync::Mutex<Option<Torrents>>,
}

impl Fixtures {
    async fn start(root: &Path) -> Result<Self> {
        let mut routes = HashMap::new();
        let mut servers = Vec::new();
        for site in sites() {
            let server = QuirkServer::start(site.size, site.quirks).await?;
            let port = server.url().split(':').nth(2).and_then(|p| p.split('/').next()?.parse().ok());
            routes.insert(site.host.to_owned(), port.context("server url")?);
            servers.push(server);
        }
        let proxy = socks(routes).await?;
        let tracker = Tracker::start().await?;
        let swarm = root.join("swarm");
        let seed_dir = swarm.join("seed");
        std::fs::create_dir_all(&seed_dir)?;
        let file = seed_dir.join(TORRENT);
        std::fs::write(&file, pattern_bytes(0, TORRENT_SIZE))?;
        let torrent = haul_torrent::make_torrent(&file, vec![tracker.url().to_owned()]).await?;
        let seeder = swarm_session(&swarm.join("seed-state"), &tracker);
        seeder.set_limits(None, Some(Rate(29 * MB)));
        let magnet = seeder.save_file(&torrent)?;
        seeder.adopt(&magnet, &seed_dir)?;
        let seeding = seeder.start(&magnet, &seed_dir).await?;
        while seeding.status().phase != Phase::Seeding {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(Self {
            _servers: servers,
            proxy,
            tracker,
            seeder,
            torrent,
            swarm,
            leecher: std::sync::Mutex::default(),
        })
    }

    /// Once the app has the whole torrent, another peer starts fetching it from the app only.
    async fn leech_from_app(&self) -> Result<()> {
        self.seeder.shutdown().await;
        let leecher = swarm_session(&self.swarm.join("leech-state"), &self.tracker);
        leecher.set_limits(Some(Rate(9 * MB)), None);
        let magnet = leecher.save_file(&self.torrent)?;
        let dir = self.swarm.join("leech");
        std::fs::create_dir_all(&dir)?;
        let _torrent = leecher.start(&magnet, &dir).await?;
        if let Ok(mut slot) = self.leecher.lock() {
            *slot = Some(leecher);
        }
        Ok(())
    }
}

fn swarm_session(dir: &Path, tracker: &Tracker) -> Torrents {
    Torrents::new(TorrentConfig {
        extra_trackers: vec![tracker.url().to_owned()],
        ..TorrentConfig::isolated(dir)
    })
}

fn pattern_bytes(start: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0; len];
    pattern::fill(start, &mut buf);
    buf
}

fn sha256_of_pattern(size: u64) -> String {
    let mut hasher = sha2::Sha256::new();
    let mut offset = 0;
    while offset < size {
        let len = (size - offset).min(8 << 20);
        hasher.update(pattern_bytes(offset, usize::try_from(len).unwrap_or(0)));
        offset += len;
    }
    hasher.finalize().iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// A SOCKS5 proxy (no auth, CONNECT by name) that only knows the mirrors' names.
async fn socks(routes: HashMap<String, u16>) -> Result<SocketAddr> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = listener.local_addr()?;
    let routes = Arc::new(routes);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(relay(stream, Arc::clone(&routes)));
        }
    });
    Ok(addr)
}

async fn relay(mut client: TcpStream, routes: Arc<HashMap<String, u16>>) -> std::io::Result<()> {
    let mut head = [0; 2];
    client.read_exact(&mut head).await?;
    let mut methods = vec![0; usize::from(head[1])];
    client.read_exact(&mut methods).await?;
    client.write_all(&[5, 0]).await?;
    let mut request = [0; 4];
    client.read_exact(&mut request).await?;
    let host = match request[3] {
        3 => {
            let len = client.read_u8().await?;
            let mut name = vec![0; usize::from(len)];
            client.read_exact(&mut name).await?;
            String::from_utf8_lossy(&name).into_owned()
        }
        1 => {
            let mut ip = [0; 4];
            client.read_exact(&mut ip).await?;
            Ipv4Addr::from(ip).to_string()
        }
        _ => String::new(),
    };
    let _port = client.read_u16().await?;
    let Some(&port) = routes.get(&host) else {
        // "Connection not allowed by ruleset": nothing goes past localhost.
        client.write_all(&[5, 2, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
        return Ok(());
    };
    let mut server = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    server.set_nodelay(true)?;
    client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    copy_bidirectional(&mut client, &mut server).await?;
    Ok(())
}

/// Never sleeps the machine; keeping it awake is a no-op too.
#[derive(Debug)]
struct Calm;

impl haul_platform::System for Calm {
    fn power_source(&self) -> PowerSource {
        PowerSource::Ac
    }

    fn metered(&self) -> Metered {
        Metered::No
    }

    fn sleep(&self) -> std::io::Result<()> {
        Ok(())
    }

    fn keep_awake(&self, _reason: &str) -> std::io::Result<Inhibitor> {
        Ok(Inhibitor::new(()))
    }
}

/// No start at login, no updates.
struct NoSystem;

impl haul_ui::System for NoSystem {
    fn autostart(&self) -> Result<bool, String> {
        Ok(false)
    }

    fn set_autostart(&self, _: bool) -> Result<(), String> {
        Ok(())
    }

    fn update_status(&self) -> haul_ui::UpdateStatus {
        haul_ui::UpdateStatus::UpToDate
    }

    fn set_automatic_updates(&self, _: bool) {}

    fn check_updates(&self, _: bool) -> haul_ui::UpdateStatus {
        haul_ui::UpdateStatus::UpToDate
    }

    fn restart_after_quit(&self) {}
}

/// One step of the scenario.
enum Step {
    Paste(Vec<String>),
    Add(Box<AddRequest>),
    Select(&'static str),
    Pause(&'static str),
    Resume(&'static str),
    /// Shows or hides the tray popover.
    Popover(bool),
    /// Shows or hides the floating mini Pill.
    Pill(bool),
    Look(ThemeChoice),
    /// A caption for the compositor; empty clears it.
    Caption(&'static str),
    /// Waits for the downloaded torrent, then has another peer fetch it from the app.
    Leech,
    Quit,
}

fn scenario(fixtures: &Fixtures, all: &[Site]) -> Vec<(f32, Step)> {
    let url = |path: &str| all.iter().find(|s| s.path.contains(path)).map_or_default(Site::url);
    let debian = AddRequest {
        url: url("debian-13.2.0"),
        mirrors: vec![all.iter().filter(|s| s.path == DEBIAN).map(Site::url).nth(1).unwrap_or_default()],
        checksum: format!("sha256:{}", sha256_of_pattern(754 * MIB)).parse().ok(),
        ..AddRequest::default()
    };
    let torrent = AddRequest {
        url: format!("{TORRENT}.torrent"),
        torrent: Some(fixtures.torrent.clone()),
        ..AddRequest::default()
    };
    vec![
        (0.0, Step::Caption("Haul · a fast, adaptive download manager")),
        (0.0, Step::Paste(vec![url("ubuntu-26.04"), url("Fedora-Workstation")])),
        // Again once the window has the new downloads; a selection it doesn't know yet is reset.
        (0.6, Step::Select("ubuntu-26.04")),
        (1.2, Step::Select("ubuntu-26.04")),
        (3.0, Step::Caption("Paste links · each file splits across connections that ramp up")),
        (11.0, Step::Caption("A server answers 429 · Haul waits as asked, then carries on")),
        (11.5, Step::Paste(vec![url("blender-5.1.0")])),
        (12.0, Step::Select("blender-5.1.0")),
        (12.6, Step::Select("blender-5.1.0")),
        (21.5, Step::Caption("Two mirrors and a checksum · verified as it downloads")),
        (22.0, Step::Add(Box::new(debian))),
        (22.5, Step::Select("debian-13.2.0")),
        (23.1, Step::Select("debian-13.2.0")),
        (34.5, Step::Caption("Pause and resume · nothing is lost")),
        (35.0, Step::Select("ubuntu-26.04")),
        (36.0, Step::Pause("ubuntu-26.04")),
        (39.0, Step::Resume("ubuntu-26.04")),
        (41.5, Step::Caption("Torrents in the same list · then seeding back")),
        (42.0, Step::Add(Box::new(torrent))),
        (42.5, Step::Select(TORRENT)),
        (43.1, Step::Select(TORRENT)),
        (43.0, Step::Leech),
        (57.0, Step::Caption("The tray popover · speeds, lanes and quick pauses")),
        (57.5, Step::Popover(true)),
        (63.0, Step::Popover(false)),
        (63.5, Step::Caption("Mini mode · a floating pill with the live total")),
        (64.0, Step::Pill(true)),
        (68.5, Step::Pill(false)),
        (69.0, Step::Caption("Light or dark, following the system")),
        (69.5, Step::Look(ThemeChoice::Light)),
        (73.5, Step::Caption("")),
        (74.0, Step::Quit),
    ]
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(
            std::env::var("HAUL_LOG").unwrap_or_else(|_| "error".to_owned()),
        ))
        .with_writer(std::io::stderr)
        .init();
    let out = std::env::args_os().nth(1).map(PathBuf::from).context("usage: record <frames-dir>")?;
    // Never the user's own downloads and settings.
    let home =
        std::env::var_os("HAUL_HOME").map(PathBuf::from).context("set HAUL_HOME to an empty directory")?;
    if home.join("state.redb").exists() {
        bail!("{} already holds Haul state; use an empty directory", home.display());
    }
    std::fs::create_dir_all(&out)?;
    let downloads = home.join("Downloads");
    std::fs::create_dir_all(&downloads)?;
    std::fs::write(
        home.join("ui.json"),
        r#"{"window": [1440, 860], "told_tray": true, "theme": "dark", "manual_updates": true}"#,
    )?;

    let runtime = Runtime::new()?;
    eprintln!("starting servers and the seeder…");
    let fixtures = Arc::new(runtime.block_on(Fixtures::start(&home))?);
    let all = sites();

    let store = Arc::new(haul_store::Store::open(&home.join("state.redb"))?);
    let mut config = HostConfig::new(&downloads);
    config.system = Arc::new(Calm);
    config.torrents = Some(TorrentConfig {
        extra_trackers: vec![fixtures.tracker.url().to_owned()],
        ..TorrentConfig::isolated(home.join("torrents"))
    });
    let (mut client, server) = haul_ipc::channel();
    let handle = runtime.handle().clone();
    let host = thread::Builder::new()
        .name("haul-host".into())
        .spawn(move || runtime.block_on(haul_host::run(server, store, config)))?;
    client.send(Command::Configure(HostSettings {
        download_dir: downloads,
        max_active: 6,
        auto_active: false,
        proxy: Proxy::Url(format!("socks5h://{}", fixtures.proxy)),
        seed_ratio: None,
        ..HostSettings::default()
    }))?;
    eprintln!("downloading the files that are already done when the video starts…");
    for site in all.iter().take(2) {
        client.send(Command::Add(AddRequest { url: site.url(), ..AddRequest::default() }))?;
    }
    handle.block_on(async {
        loop {
            let snap = client.latest();
            if snap.tasks.len() == 2 && snap.tasks.iter().all(|t| t.state == State::Done) {
                break;
            }
            let _ = tokio::time::timeout(Duration::from_secs(1), client.changed()).await;
        }
    });

    haul_ui::init()?;
    let app = Rc::new(haul_ui::App::new(client.clone())?);
    app.set_system(Arc::new(NoSystem));
    app.show()?;

    let recorder = Rc::new(Recorder::new(&out)?);
    let steps =
        RefCell::new(scenario(&fixtures, &all).into_iter().collect::<std::collections::VecDeque<_>>());
    let started = Instant::now();
    let director = Director {
        app: Rc::clone(&app),
        client,
        handle: handle.clone(),
        fixtures,
        recorder: Rc::clone(&recorder),
    };
    let timer = Timer::default();
    let frame = Cell::new(0u64);
    timer.start(TimerMode::Repeated, Duration::from_millis(1000 / FPS), move || {
        let now = started.elapsed();
        while steps.borrow().front().is_some_and(|(at, _)| Duration::from_secs_f32(*at) <= now) {
            let Some((at, step)) = steps.borrow_mut().pop_front() else { break };
            // A step about a download the host hasn't listed yet waits for the next frame.
            if let Some(step) = director.run(step, now) {
                steps.borrow_mut().push_front((at, step));
                break;
            }
        }
        let n = frame.get();
        frame.set(n + 1);
        director.recorder.capture(&director.app, n, now);
    });
    app.run()?;
    drop(timer);
    recorder.finish()?;
    drop(app);
    host.join().map_err(|_| anyhow::anyhow!("engine host panicked"))?;
    eprintln!("frames in {}", out.display());
    Ok(())
}

struct Director {
    app: Rc<haul_ui::App>,
    client: Client,
    handle: tokio::runtime::Handle,
    fixtures: Arc<Fixtures>,
    recorder: Rc<Recorder>,
}

impl Director {
    /// Runs `step`, or hands it back if it names a download that isn't there yet.
    fn run(&self, step: Step, now: Duration) -> Option<Step> {
        let main = self.app.main_window();
        let result = match step {
            Step::Paste(urls) => {
                main.paste(&urls.join("\n"));
                Ok(())
            }
            Step::Add(request) => self.client.send(Command::Add(*request)).map_err(anyhow::Error::from),
            Step::Select(name) => {
                let Some(id) = self.find(name) else { return Some(Step::Select(name)) };
                main.select(Some(id));
                Ok(())
            }
            Step::Pause(name) => self.send_for(name, Command::Pause),
            Step::Resume(name) => self.send_for(name, Command::Resume),
            Step::Popover(on) => {
                let shown = self.app.snapshots().iter().any(|(name, _)| *name == "popover");
                if shown == on {
                    Ok(())
                } else {
                    self.app.tray().and_then(|t| t.toggle_popover()).map_err(anyhow::Error::from)
                }
            }
            Step::Pill(on) => {
                let floating = if on { Floating::Pill } else { Floating::Off };
                self.app
                    .tray()
                    .and_then(|tray| tray.set_settings(MiniModeSettings { floating, ..tray.settings() }))
                    .map_err(anyhow::Error::from)
            }
            Step::Look(theme) => {
                self.app.set_look(theme, None);
                Ok(())
            }
            Step::Caption(text) => {
                self.recorder.cue(now, text);
                Ok(())
            }
            Step::Leech => {
                let (fixtures, mut client) = (Arc::clone(&self.fixtures), self.client.clone());
                self.handle.spawn(async move {
                    loop {
                        let snap = client.latest();
                        if snap
                            .tasks
                            .iter()
                            .any(|t| t.display_name().contains(TORRENT) && t.state == State::Done)
                        {
                            break;
                        }
                        let _ = tokio::time::timeout(Duration::from_secs(1), client.changed()).await;
                    }
                    if let Err(e) = fixtures.leech_from_app().await {
                        eprintln!("leecher: {e:#}");
                    }
                });
                Ok(())
            }
            Step::Quit => slint::quit_event_loop().map_err(anyhow::Error::from),
        };
        if let Err(e) = result {
            eprintln!("step failed: {e:#}");
        }
        None
    }

    fn find(&self, name: &str) -> Option<TaskId> {
        self.client.clone().latest().tasks.iter().find(|t| t.display_name().contains(name)).map(|t| t.id)
    }

    fn send_for(&self, name: &str, command: fn(TaskId) -> Command) -> Result<()> {
        let id = self.find(name).with_context(|| format!("no task named {name}"))?;
        Ok(self.client.send(command(id))?)
    }
}

type Job = (PathBuf, SharedPixelBuffer<Rgba8Pixel>);

/// Saves snapshots as PNG on worker threads, so capturing keeps pace with the frame rate.
struct Recorder {
    dir: PathBuf,
    jobs: RefCell<Option<mpsc::Sender<Job>>>,
    workers: RefCell<Vec<thread::JoinHandle<()>>>,
    index: RefCell<std::fs::File>,
    cues: RefCell<std::fs::File>,
}

impl Recorder {
    fn new(dir: &Path) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<Job>();
        let rx = Arc::new(std::sync::Mutex::new(rx));
        let workers = (0..4)
            .map(|_| {
                let rx = Arc::clone(&rx);
                thread::spawn(move || {
                    loop {
                        let job = rx.lock().map_or(None, |rx| rx.recv().ok());
                        let Some((path, pixels)) = job else { break };
                        if let Err(e) = save_png(&path, &pixels) {
                            eprintln!("{}: {e:#}", path.display());
                        }
                    }
                })
            })
            .collect();
        for window in ["main", "popover", "pill"] {
            std::fs::create_dir_all(dir.join(window))?;
        }
        let mut index = std::fs::File::create(dir.join("frames.tsv"))?;
        writeln!(index, "frame\tms\twindow")?;
        let mut cues = std::fs::File::create(dir.join("cues.tsv"))?;
        writeln!(cues, "ms\tcaption")?;
        Ok(Self {
            dir: dir.to_owned(),
            jobs: RefCell::new(Some(tx)),
            workers: RefCell::new(workers),
            index: RefCell::new(index),
            cues: RefCell::new(cues),
        })
    }

    fn capture(&self, app: &haul_ui::App, frame: u64, at: Duration) {
        let jobs = self.jobs.borrow();
        let Some(jobs) = jobs.as_ref() else { return };
        for (window, pixels) in app.snapshots() {
            if !matches!(window, "main" | "popover" | "pill") {
                continue;
            }
            let path = self.dir.join(window).join(format!("{frame:06}.png"));
            let _ = writeln!(self.index.borrow_mut(), "{frame}\t{}\t{window}", at.as_millis());
            let _ = jobs.send((path, pixels));
        }
    }

    fn cue(&self, at: Duration, text: &str) {
        let _ = writeln!(self.cues.borrow_mut(), "{}\t{text}", at.as_millis());
    }

    fn finish(&self) -> Result<()> {
        self.jobs.borrow_mut().take();
        for worker in self.workers.borrow_mut().drain(..) {
            worker.join().map_err(|_| anyhow::anyhow!("png worker panicked"))?;
        }
        Ok(())
    }
}

fn save_png(path: &Path, pixels: &SharedPixelBuffer<Rgba8Pixel>) -> Result<()> {
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut encoder = png::Encoder::new(file, pixels.width(), pixels.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    encoder.write_header()?.write_image_data(pixels.as_bytes())?;
    Ok(())
}
