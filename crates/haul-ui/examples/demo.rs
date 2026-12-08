//! Opens the desktop UI with a simulated host. Run `cargo run -p haul-ui --example demo`.
//!
//! - `HAUL_DEMO_VIEW=library|new|saving|tools|group:7`, `HAUL_DEMO_COMPACT=1` (list), `HAUL_DEMO_EMPTY=1`.
//! - `HAUL_DEMO_THEME=light|dark`, `HAUL_DEMO_LANG=de|es|en`, `HAUL_DEMO_SIZE=1600x1000`.
//! - `HAUL_DEMO_TYPE=<text>` fills the search field. `HAUL_DEMO_FILES=<dir>` supplies local thumbnail files.
//! - `HAUL_DEMO_SETTINGS=<page>` opens Settings (3 for Browser, 13 for Keyboard Shortcuts).
//!   `HAUL_DEMO_IMPORT=<file>` opens the import preview.
//! - `HAUL_DEMO_ADD=1|advanced|video|live` opens Add download. `HAUL_DEMO_NOYTDLP=1` simulates a missing tool,
//!   `HAUL_DEMO_NOYTDLP=failed` one whose download didn't match its checksum.
//! - `HAUL_DEMO_FIRST=<part of a name>` puts that download first and selects it, so it opens in the
//!   detail panel whichever view lists it.
//! - `HAUL_DEMO_NOTE=<text>` shows that text as a toast, in time for the default snapshot.
//! - `HAUL_DEMO_SNAPSHOT=<prefix>` saves offscreen RGBA buffers after 5 s and exits.
//!   Set `HAUL_DEMO_SNAPSHOT_AFTER=<seconds>` to change the delay. `HAUL_DEMO_BACKGROUND=1` keeps an
//!   interactive run out of sight. Both show nothing on the desktop: no window, Dock or tray icon,
//!   and no notifications. Use `menu` for background access to the Dock icon, menu bar and tray.

use std::{
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use haul_ipc::{
    Actions, AddRequest, Bottleneck, Command, Cull, DUPLICATE, Diagnosis, Duplicate, DuplicateReason, Hook,
    HookOutcome, HookRun, HostInfo, HostProfile, HostProxy, HostSettings, KEY_PASSPHRASE_NEEDED, Kind,
    LOGIN_NEEDED, LanFound, LanPeer, LanView, Lane, LiveRecording, Match, PageFormat, PageInfo, PageMedia,
    Polite, PoliteState, Priority, Proxy, QueueConfig, Retry, RpcSettings, Rule, SafetyReport, ScanResult,
    Scanner, ScheduledStart, Server, Snapshot, State, TailRace, TaskView, TorrentFile, TorrentStats, Totals,
    Until, YtdlpCopy, YtdlpSource, YtdlpStatus,
};
use haul_types::{Rate, TaskId};

const TICK: Duration = Duration::from_millis(250);
const TICKS_PER_SEC: u64 = 4;
const PIECES: u32 = 480;
const DAY: u64 = 86_400;
/// The demo's followed playlist.
const LECTURES: u64 = 7;

fn main() -> Result<(), slint::PlatformError> {
    haul_ui::timing::launched(std::time::Instant::now());
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("haul_ui::timing=info")),
        )
        .init();
    // Screenshot runs (and `HAUL_DEMO_BACKGROUND`) stay out of sight and never take focus.
    if std::env::var("HAUL_DEMO_BACKGROUND").is_ok_and(|b| b == "menu") {
        haul_ui::open_behind();
    } else if std::env::var_os("HAUL_DEMO_SNAPSHOT").is_some()
        || std::env::var_os("HAUL_DEMO_BACKGROUND").is_some()
    {
        haul_ui::open_in_background();
    }
    haul_ui::init()?;
    let (client, server) = haul_ipc::channel();
    let host = Host::new(server);
    // `HAUL_DEMO_FIRST`: that download, to select once the window has its first snapshot.
    let first = std::env::var("HAUL_DEMO_FIRST").ok().filter(|f| !f.is_empty());
    let picked =
        first.and_then(|f| host.tasks.iter().find(|t| t.view.display_name().contains(&f)).map(|t| t.view.id));
    thread::spawn(move || host.run());
    let app = Rc::new(haul_ui::App::with_prefs_file(client, None)?);
    app.set_system(Arc::new(FakeSystem));
    let theme = match std::env::var("HAUL_DEMO_THEME").as_deref() {
        Ok("light") => haul_ui::ThemeChoice::Light,
        Ok("dark") => haul_ui::ThemeChoice::Dark,
        _ => haul_ui::ThemeChoice::System,
    };
    app.set_look(theme, std::env::var("HAUL_DEMO_LANG").ok().as_deref());
    app.main_window().set_compact(std::env::var_os("HAUL_DEMO_COMPACT").is_some());
    if let Some((w, h)) = std::env::var("HAUL_DEMO_SIZE").ok().and_then(|s| {
        let (w, h) = s.split_once('x')?;
        Some((w.parse().ok()?, h.parse().ok()?))
    }) {
        app.main_window().set_size(w, h);
    }
    // Things saved in the last day count as new, so the demo has some.
    app.main_window().set_new_since(now() - DAY);
    app.show()?;
    if let Ok(view) = std::env::var("HAUL_DEMO_VIEW") {
        app.main_window().show_view(&view);
    }
    if picked.is_some() {
        let a = Rc::clone(&app);
        slint::Timer::single_shot(Duration::from_millis(1500), move || a.main_window().select(picked));
    }
    if let Ok(text) = std::env::var("HAUL_DEMO_TYPE") {
        let a = Rc::clone(&app);
        slint::Timer::single_shot(Duration::from_millis(1500), move || a.main_window().type_in(&text));
    }
    if let Ok(text) = std::env::var("HAUL_DEMO_NOTE") {
        let a = Rc::clone(&app);
        slint::Timer::single_shot(Duration::from_millis(2500), move || a.main_window().note(&text));
    }
    if let Ok(add) = std::env::var("HAUL_DEMO_ADD") {
        app.main_window().open_add(add == "advanced");
        if add == "video" {
            app.main_window().find_video("https://video.example.com/watch?v=keynote");
        }
        if add == "live" {
            app.main_window().find_video("https://live.example.com/news/live.m3u8");
        }
    }
    // Settings opens over the main window once it's up, then closes and reopens.
    if let Some(page) = std::env::var("HAUL_DEMO_SETTINGS").ok().and_then(|p| p.parse().ok()) {
        let a = Rc::clone(&app);
        slint::Timer::single_shot(Duration::from_millis(2000), move || drop(a.open_settings_page(page)));
        let a = Rc::clone(&app);
        slint::Timer::single_shot(Duration::from_millis(3000), move || drop(a.close_settings()));
        let a = Rc::clone(&app);
        slint::Timer::single_shot(Duration::from_millis(3500), move || drop(a.open_settings()));
    }
    // `HAUL_DEMO_IMPORT=<file>` opens Settings with that file's import preview.
    if let Some(path) = std::env::var_os("HAUL_DEMO_IMPORT") {
        let a = Rc::clone(&app);
        slint::Timer::single_shot(Duration::from_millis(1500), move || drop(a.preview_import(path.as_ref())));
    }
    if let Some(prefix) = std::env::var_os("HAUL_DEMO_SNAPSHOT") {
        let app = Rc::clone(&app);
        let after = std::env::var("HAUL_DEMO_SNAPSHOT_AFTER").ok().and_then(|s| s.parse().ok()).unwrap_or(5);
        slint::Timer::single_shot(Duration::from_secs(after), move || {
            for (name, pixels) in app.snapshots() {
                let file = format!(
                    "{}-{name}-{}x{}.rgba",
                    prefix.to_string_lossy(),
                    pixels.width(),
                    pixels.height()
                );
                let _ = std::fs::write(file, pixels.as_bytes());
            }
            let _ = slint::quit_event_loop();
        });
    }
    app.run()
}

struct Fake {
    view: TaskView,
    /// Bytes per second each connection aims for.
    speed: u64,
    /// Ticks spent probing before it starts.
    probe: u32,
}

struct Host {
    server: Server,
    tasks: Vec<Fake>,
    next_id: u64,
    tick: u64,
    seed: u64,
    limit: Option<Rate>,
    paused_until: Option<Until>,
    finish_by: Option<u64>,
    sleep_when_done: bool,
    settings: HostSettings,
    /// Pages asked about, and the tick they were asked at.
    pages: Vec<(String, u64)>,
    ytdlp: YtdlpStatus,
}

impl Host {
    #[expect(clippy::too_many_lines, reason = "demo data")]
    fn new(server: Server) -> Self {
        let settings = HostSettings {
            download_dir: downloads(),
            host_proxies: vec![
                HostProxy { host: "intranet.example.com".into(), proxy: Proxy::None },
                HostProxy {
                    host: "archive.example.org".into(),
                    proxy: Proxy::Url("socks5h://me:pw@10.0.0.2:1080".into()),
                },
            ],
            queues: vec![QueueConfig {
                name: "Overnight".into(),
                max_active: 1,
                limit: Some(Rate(5_000_000)),
            }],
            rules: vec![
                Rule {
                    name: "Big ISOs".into(),
                    enabled: true,
                    when: Match {
                        extensions: vec!["iso".into()],
                        min_size: Some(1_000_000_000),
                        ..Match::default()
                    },
                    then: Actions { priority: Some(Priority::High), ..Actions::default() },
                },
                Rule {
                    name: "Lectures to Videos".into(),
                    enabled: false,
                    when: Match {
                        hosts: vec!["*.example.edu".into()],
                        types: vec!["Video".into()],
                        ..Match::default()
                    },
                    then: Actions {
                        folder: Some("~/Videos/Lectures".into()),
                        queue: Some("Overnight".into()),
                        ..Actions::default()
                    },
                },
            ],
            host_profiles: vec![HostProfile {
                host: "mirror.example.net".into(),
                max_connections: Some(8),
                speed_limit: None,
                headers: vec![("X-Mirror-Token".into(), "abc".into())],
                proxy: None,
            }],
            hooks: vec![Hook {
                program: "notify-send".into(),
                args: vec!["Downloaded".into(), "{name}".into()],
                ..Hook::default()
            }],
            schedule: vec![ScheduledStart {
                at: now() + 3600 * 5,
                daily: true,
                queue: Some("Overnight".into()),
                wake: true,
            }],
            polite: Polite { enabled: true, ..Polite::default() },
            rpc: RpcSettings { enabled: true, ..RpcSettings::default() },
            safety: haul_ipc::Safety { scanner: Scanner::Auto, ..haul_ipc::Safety::default() },
            lan_sharing: true,
            lan_name: "Studio".into(),
            ..HostSettings::default()
        };
        let mut host = Self {
            server,
            tasks: Vec::new(),
            next_id: 1,
            tick: 0,
            seed: 0x9E37_79B9_7F4A_7C15,
            limit: None,
            paused_until: None,
            finish_by: None,
            sleep_when_done: false,
            settings,
            pages: Vec::new(),
            ytdlp: if let Ok(missing) = std::env::var("HAUL_DEMO_NOYTDLP") {
                let error = (missing == "failed").then(|| haul_ipc::Msg::new("ytdlp-checksum"));
                YtdlpStatus { error, ..YtdlpStatus::default() }
            } else {
                YtdlpStatus {
                    active: Some(YtdlpCopy {
                        path: "/usr/bin/yt-dlp".into(),
                        version: Some("2026.10.07".into()),
                        source: YtdlpSource::System,
                    }),
                    ..YtdlpStatus::default()
                }
            },
        };
        host.http("ubuntu-26.04-desktop-amd64.iso", 5_800_000_000, 0.46, 8, 7_600_000, State::Running);
        if let Some(task) = host.tasks.last_mut() {
            let v = &mut task.view;
            v.priority = Priority::High;
            v.rules = vec!["Big ISOs".into()];
            v.diagnosis = Some(Diagnosis {
                bottleneck: Bottleneck::ServerPerConnection,
                summary: String::new(),
                details: "8 connections of 8 allowed · 0.95 MB/s each".into(),
            });
            v.culls = vec![Cull { conn: 4, rate: Rate(400_000), median: Rate(6_100_000), at: now() - 20 }];
            v.helpers = vec![TailRace { lane: 2, conn: 9 }];
            v.stream_url = Some("http://127.0.0.1:47811/stream/1/ubuntu-26.04-desktop-amd64.iso".into());
        }
        host.http("blender-5.1-linux-x64.tar.xz", 412_000_000, 0.55, 6, 3_800_000, State::Running);
        host.seeding("archlinux-2026.11.01-x86_64", 1_400_000_000);
        host.video("keynote-2026-1080p.mp4", 2_100_000_000, 0.35);
        host.live("evening-news.mp4");
        host.http("nightly-build-8812.tar.gz", 640_000_000, 0.22, 4, 4_000_000, State::Queued);
        if let Some(task) = host.tasks.last_mut() {
            task.view.retry =
                Some(Retry { attempt: 2, at: now() + 25, reason: haul_ipc::Failure::ConnectionLost.msg() });
        }
        host.http(
            "team-dataset.parquet",
            1_200_000_000,
            0.0,
            1,
            4_000_000,
            State::Failed(haul_ipc::Msg::new(LOGIN_NEEDED)),
        );
        if let Some(task) = host.tasks.last_mut() {
            task.view.url = "https://data.example.org/team/team-dataset.parquet".into();
        }
        host.torrent("debian-13.2.0-amd64-DVD-1.iso", 3_900_000_000, 0.62);
        host.http(
            "climate-reanalysis-part-07.tar.zst",
            9_000_000_000,
            0.14,
            3,
            3_000_000,
            State::Throttled(503),
        );
        if let Some(task) = host.tasks.last_mut() {
            task.view.wait_until = Some(now() + 45);
        }
        host.http(
            "mirror-sync.tar",
            640_000_000,
            0.2,
            1,
            1_000_000,
            State::Failed(haul_ipc::Failure::Refused.msg()),
        );
        host.http("lecture-12-distributed-systems.mp4", 900_000_000, 0.4, 4, 5_200_000, State::Running);
        if let Some(task) = host.tasks.last_mut() {
            task.view.group = Some(lectures());
            task.view.kind = Kind::Video;
            task.view.url = "https://videos.example.org/w/lecture-12".into();
        }
        host.http("photo-archive-2025.7z", 14_200_000_000, 0.31, 4, 4_000_000, State::Paused);
        host.http("ubuntu-26.04-server-arm64.iso", 2_700_000_000, 0.0, 4, 6_000_000, State::Queued);
        if let Some(task) = host.tasks.last_mut() {
            task.view.queue = Some("Overnight".into());
            task.view.priority = Priority::Low;
        }
        host.http("fedora-44-workstation.iso", 2_300_000_000, 0.0, 4, 6_000_000, State::Queued);
        // Finishes a few seconds in, so the "Finished" toast shows.
        host.http("changelog-2026.pdf", 30_000_000, 0.95, 1, 2_500_000, State::Running);
        host.http(
            "quarterly-report-q3.pdf",
            38_000_000,
            0.6,
            2,
            1_000_000,
            State::Failed(haul_ipc::Failure::Forbidden.msg()),
        );
        host.http("inter-4.1-font-pack.zip", 12_000_000, 1.0, 1, 6_000_000, State::Done);
        host.http("podcast-ep-214.mp3", 84_000_000, 1.0, 1, 21_000_000, State::Done);
        if let Some(task) = host.tasks.last_mut() {
            task.view.verified = Some(true);
        }
        let font = host.tasks.iter().find(|t| t.view.display_name().starts_with("inter-")).map(|t| t.view.id);
        host.http(
            "inter-4.1-font-pack (copy).zip",
            12_000_000,
            0.0,
            1,
            6_000_000,
            State::Failed(haul_ipc::Msg::new(DUPLICATE)),
        );
        if let Some(task) = host.tasks.last_mut() {
            task.view.duplicate = Some(Duplicate { reason: DuplicateReason::SameLink, of: font });
        }
        host.http(
            "nightly-backup.tar",
            3_000_000_000,
            0.1,
            1,
            6_000_000,
            State::Failed(haul_ipc::Msg::new(KEY_PASSPHRASE_NEEDED)),
        );
        if let Some(task) = host.tasks.last_mut() {
            task.view.url = "sftp://backup.example.org/srv/nightly-backup.tar".into();
            task.view.protocol = Some("SFTP".into());
        }
        host.http("setup-tool-3.2.exe", 48_000_000, 1.0, 1, 6_000_000, State::Done);
        if let Some(task) = host.tasks.last_mut() {
            task.view.safety =
                Some(SafetyReport { executable: true, marked: true, scan: Some(ScanResult::Clean) });
            task.view.hooks =
                vec![HookRun { program: "notify-send".into(), outcome: HookOutcome::Exited(Some(0)) }];
        }
        host.library();
        // `HAUL_DEMO_EMPTY=1`: a first start, with nothing saved yet.
        if std::env::var_os("HAUL_DEMO_EMPTY").is_some() {
            host.tasks.clear();
        }
        // `HAUL_DEMO_FIRST=debian` puts the matching task first; `main` then selects it.
        if let Some(first) = std::env::var("HAUL_DEMO_FIRST").ok().filter(|f| !f.is_empty()) {
            host.tasks.sort_by_key(|t| !t.view.display_name().contains(&first));
        }
        host
    }

    /// What was saved before: today, yesterday, this week and earlier. Openly licensed or made up.
    fn library(&mut self) {
        let items: [(&str, u64, u64, &str, bool); 14] = [
            ("rust-1.92.0-aarch64-apple-darwin.tar.xz", 312_000_000, 34 * 60, "static.example.org", true),
            ("tiny-llm-8b-q4_k_m.gguf", 4_900_000_000, 95 * 60, "huggingface.co", true),
            ("earthrise-apollo-8-scan.tif", 58_000_000, 3 * 3600, "images.example.org", false),
            ("sprite-fright-1080p.mp4", 1_240_000_000, 4 * 3600, "studio.example.org", false),
            ("field-recordings-rain.flac", 212_000_000, DAY + 3600, "archive.org", false),
            ("lecture-11-distributed-systems.mp4", 880_000_000, DAY + 5 * 3600, "videos.example.org", false),
            ("photos-backup-2026-11-30.tar.gz", 6_300_000_000, DAY + 9 * 3600, "files.example.net", true),
            ("debian-13.1.0-amd64-netinst.iso", 754_000_000, 3 * DAY, "mirror.example.net", true),
            ("lecture-10-distributed-systems.mp4", 910_000_000, 3 * DAY + 3600, "videos.example.org", false),
            ("blender-5.0-manual.pdf", 96_000_000, 4 * DAY, "docs.example.org", false),
            ("solar-dynamics-timelapse.webm", 430_000_000, 5 * DAY, "commons.wikimedia.org", false),
            ("inkscape-1.5-arm64.dmg", 142_000_000, 9 * DAY, "media.example.org", true),
            ("wallpapers-open-pack.zip", 380_000_000, 16 * DAY, "files.example.net", false),
            ("survey-results-2026.csv", 4_000_000, 22 * DAY, "data.example.org", false),
        ];
        for (name, size, ago, host, verified) in items {
            let id = self.id();
            let mut view = view(id, name, Kind::Http, State::Done, size);
            let finished = now() - ago;
            view.finished_at = Some(finished);
            view.added_at = finished - 30 - size / 40_000_000;
            view.url = format!("https://{host}/files/{name}");
            view.verified = verified.then_some(true);
            view.origin.sha256 = Some(fake_sha256(name));
            if name.starts_with("lecture-") {
                view.group = Some(lectures());
                view.kind = Kind::Video;
                view.url = format!("https://{host}/w/{}", &name[..10]);
                view.origin.tool = Some("yt-dlp 2026.10.07".into());
            }
            match name {
                "sprite-fright-1080p.mp4" | "earthrise-apollo-8-scan.tif" | "field-recordings-rain.flac" => {
                    let stem = name.split('.').next().unwrap_or(name);
                    view.origin.page = Some(format!("https://{host}/details/{stem}"));
                    view.origin.via = Some(haul_ipc::Via::Browser);
                    view.url = format!("https://cdn.example.net/{name}");
                }
                "tiny-llm-8b-q4_k_m.gguf" => view.origin.via = Some(haul_ipc::Via::Cli),
                _ => {}
            }
            self.tasks.push(Fake { view, speed: 0, probe: 0 });
        }
    }

    fn run(mut self) {
        self.publish();
        loop {
            thread::sleep(TICK);
            let mut changed = false;
            while let Some(command) = self.server.try_recv() {
                self.apply(command);
                changed = true;
            }
            changed |= self.step();
            // An idle host publishes nothing, so the window can stay idle too.
            if changed {
                self.publish();
            }
        }
    }

    fn random(&mut self) -> u64 {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        self.seed
    }

    fn id(&mut self) -> TaskId {
        self.next_id += 1;
        TaskId(self.next_id - 1)
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "demo data"
    )]
    fn http(&mut self, name: &str, size: u64, start: f64, conns: u32, speed: u64, state: State) {
        let span = size / u64::from(conns);
        let live = matches!(state, State::Running | State::Throttled(_));
        let lanes = (0..conns)
            .map(|i| {
                let lo = u64::from(i) * span;
                let hi = if i + 1 == conns { size } else { lo + span };
                let jitter = (f64::from(i * 37 % 7) - 3.0) * 0.05;
                let fill = if start >= 1.0 { 1.0 } else { (start + jitter).clamp(0.0, 1.0) };
                let cursor = lo + ((hi - lo) as f64 * fill) as u64;
                Lane {
                    start: lo,
                    cursor,
                    end: hi,
                    conn: (live && cursor < hi).then_some(i),
                    rate: haul_types::Rate(0),
                }
            })
            .collect();
        let id = self.id();
        let mut view = view(id, name, Kind::Http, state, size);
        view.lanes = lanes;
        view.connections = u32::try_from(view.lanes.iter().filter(|l| l.conn.is_some()).count()).unwrap_or(0);
        sum_up(&mut view);
        self.tasks.push(Fake { view, speed, probe: 0 });
    }

    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "demo data")]
    fn torrent(&mut self, name: &str, size: u64, have: f64) {
        let mut pieces = vec![0u8; PIECES.div_ceil(8) as usize];
        for i in 0..PIECES {
            if self.random() % 1000 < (have * 1000.0) as u64 {
                pieces[(i / 8) as usize] |= 1 << (i % 8);
            }
        }
        let id = self.id();
        let mut view = view(id, name, Kind::Torrent, State::Running, size);
        view.url = format!("magnet:?xt=urn:btih:5f2b8c&dn={name}");
        view.torrent = Some(TorrentStats {
            up: Rate(2_100_000),
            uploaded: 1_000_000_000,
            seeds: 142,
            peers: 38,
            pieces,
            piece_count: PIECES,
            seeding: false,
            files: Vec::new(),
        });
        self.tasks.push(Fake { view, speed: 18_000_000, probe: 0 });
    }

    /// A finished torrent uploading to others.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "demo data"
    )]
    fn seeding(&mut self, name: &str, size: u64) {
        let id = self.id();
        let mut view = view(id, name, Kind::Torrent, State::Done, size);
        view.url = format!("magnet:?xt=urn:btih:9a1c4e&dn={name}");
        let files =
            [("x86_64/archlinux.iso", 0.86), ("x86_64/archlinux.iso.sig", 0.0001), ("README.txt", 0.0002)];
        view.torrent = Some(TorrentStats {
            up: Rate(1_300_000),
            uploaded: 980_000_000,
            seeds: 61,
            peers: 9,
            pieces: vec![0xFF; PIECES.div_ceil(8) as usize],
            piece_count: PIECES,
            seeding: true,
            files: files
                .iter()
                .map(|&(path, share)| {
                    let size = (size as f64 * share) as u64;
                    TorrentFile { path: path.into(), size, done: size }
                })
                .collect(),
        });
        self.tasks.push(Fake { view, speed: 0, probe: 0 });
    }

    fn video(&mut self, name: &str, size: u64, start: f64) {
        self.http(name, size, start, 1, 3_000_000, State::Running);
        if let Some(task) = self.tasks.last_mut() {
            task.view.kind = Kind::Video;
            task.view.url = "https://stream.example.com/keynote/master.m3u8".into();
        }
    }

    /// A live stream being recorded for an hour.
    fn live(&mut self, name: &str) {
        self.http(name, 0, 0.0, 1, 600_000, State::Running);
        if let Some(task) = self.tasks.last_mut() {
            task.view.kind = Kind::Video;
            task.view.size = None;
            task.view.url = "https://live.example.com/news/live.mpd".into();
            task.view.recording = Some(LiveRecording { secs: 754, limit: Some(3600) });
        }
    }

    fn apply(&mut self, command: Command) {
        match command {
            Command::Add(AddRequest { url, .. }) => self.add(url),
            Command::AddReviewed(requests) => {
                for request in requests {
                    self.add(request.url);
                }
            }
            Command::Pause(id) => self.with(id, pause),
            Command::Resume(id) | Command::Login { id, .. } | Command::RefreshLink { id, .. } => {
                self.with(id, resume);
            }
            Command::Remove { id, .. } => self.tasks.retain(|t| t.view.id != id),
            Command::PauseAll => self.tasks.iter_mut().for_each(pause),
            Command::ResumeAll => {
                self.paused_until = None;
                self.tasks.iter_mut().for_each(resume);
            }
            Command::PauseUntil(until) => {
                self.paused_until = Some(until);
                self.tasks.iter_mut().for_each(pause);
            }
            Command::SetLimit(limit) => self.limit = limit,
            Command::FinishBy(at) => self.finish_by = at,
            Command::SleepWhenDone(on) => self.sleep_when_done = on,
            Command::Configure(settings) => self.settings = settings,
            Command::Move { id, index } => {
                if let Some(from) = self.tasks.iter().position(|t| t.view.id == id) {
                    let task = self.tasks.remove(from);
                    self.tasks.insert(index.min(self.tasks.len()), task);
                }
            }
            Command::SetPriority { ids, priority } => {
                self.tasks
                    .iter_mut()
                    .filter(|t| ids.contains(&t.view.id))
                    .for_each(|t| t.view.priority = priority);
            }
            Command::SetQueue { ids, queue } => {
                self.tasks
                    .iter_mut()
                    .filter(|t| ids.contains(&t.view.id))
                    .for_each(|t| t.view.queue.clone_from(&queue));
            }
            Command::SetTaskLimit { id, limit } => {
                if let Some(t) = self.tasks.iter_mut().find(|t| t.view.id == id) {
                    t.view.speed_limit = limit;
                }
            }
            Command::AllowDuplicate(id) => {
                self.with(id, |t| t.view.duplicate = None);
                self.with(id, resume);
            }
            Command::Passphrase { id, .. } => self.with(id, resume),
            Command::Reorder { ids, to } => {
                let (moved, mut rest): (Vec<Fake>, Vec<Fake>) =
                    std::mem::take(&mut self.tasks).into_iter().partition(|t| ids.contains(&t.view.id));
                let at = match to {
                    haul_ipc::Position::Top => 0,
                    _ => rest.len(),
                };
                rest.splice(at..at, moved);
                self.tasks = rest;
            }
            Command::ResolveMedia { url, .. } => self.pages.push((url, self.tick)),
            Command::InstallYtdlp => {
                self.ytdlp.job = Some(haul_ipc::YtdlpJob::Downloading { done: 0, total: Some(3_000_000) });
            }
            // The demo has no saved logins, players or vault.
            _ => {}
        }
    }

    fn with(&mut self, id: TaskId, f: fn(&mut Fake)) {
        if let Some(task) = self.tasks.iter_mut().find(|t| t.view.id == id) {
            f(task);
        }
    }

    fn add(&mut self, url: String) {
        let name = url.trim_end_matches('/').rsplit('/').next().unwrap_or("download").to_owned();
        let size = 200_000_000 + self.random() % 1_800_000_000;
        let speed = 2_000_000 + self.random() % 6_000_000;
        self.http(&name, size, 0.0, 4, speed, State::Probing);
        if let Some(task) = self.tasks.last_mut() {
            task.view.url = url;
            task.probe = 6;
        }
    }

    /// Advances live tasks; returns whether anything moved.
    fn step(&mut self) -> bool {
        self.tick += 1;
        let tick = self.tick;
        let mut changed = self.pages.iter().any(|p| p.1 + 6 == tick);
        if let Some(haul_ipc::YtdlpJob::Downloading { done, total }) = &mut self.ytdlp.job {
            *done += 300_000;
            if total.is_some_and(|t| *done >= t) {
                self.ytdlp.job = None;
                self.ytdlp.active = Some(YtdlpCopy {
                    path: "haul/yt-dlp".into(),
                    version: Some("2026.10.07".into()),
                    source: YtdlpSource::Managed,
                });
                self.ytdlp.managed = self.ytdlp.active.clone();
            }
            changed = true;
        }
        let mut noise = Vec::with_capacity(self.tasks.len() * 8);
        for _ in 0..self.tasks.len() * 8 {
            noise.push(self.random() % 1000);
        }
        let now = now();
        for (n, task) in self.tasks.iter_mut().enumerate() {
            if task.view.retry.as_ref().is_some_and(|r| r.at <= now) {
                task.view.retry = None;
                resume(task);
                changed = true;
            }
            let view = &mut task.view;
            match view.state {
                State::Probing if task.probe > 0 => {
                    task.probe -= 1;
                    if task.probe == 0 {
                        resume(task);
                    }
                    changed = true;
                }
                State::Running if view.recording.is_some() => {
                    // Recording live: a second of video per tick, at a steady rate.
                    if let Some(r) = &mut view.recording {
                        r.secs += 1;
                    }
                    view.rate = Rate(task.speed);
                    view.done += task.speed / 2;
                    changed = true;
                }
                State::Running | State::Throttled(_) if view.kind == Kind::Torrent => {
                    advance_torrent(view, task.speed, noise[n * 8]);
                    changed = true;
                }
                State::Running | State::Throttled(_) => {
                    advance_http(view, task.speed, &noise[n * 8..n * 8 + 8], tick);
                    changed = true;
                }
                _ => {}
            }
        }
        changed
    }

    fn publish(&self) {
        let tasks: Vec<TaskView> = self.tasks.iter().map(|t| t.view.clone()).collect();
        let live = |t: &&TaskView| matches!(t.state, State::Running | State::Probing | State::Throttled(_));
        let totals = Totals {
            undo_added_batch: Vec::new(),
            browser_contact: None,
            down: Rate(tasks.iter().filter(live).map(|t| t.rate.0).sum()),
            up: Rate(tasks.iter().filter(live).filter_map(|t| t.torrent.as_ref()).map(|t| t.up.0).sum()),
            active: u32::try_from(tasks.iter().filter(live).count()).unwrap_or(u32::MAX),
            queued: u32::try_from(tasks.iter().filter(|t| t.state == State::Queued).count())
                .unwrap_or(u32::MAX),
            limit: self.limit,
            paused_until: self.paused_until,
            finish_by: self.finish_by,
            sleep_when_done: self.sleep_when_done,
            sleep_unavailable: false,
            link_capacity: Some(Rate(117_500_000)),
            settings: self.settings.clone(),
            logins: vec!["files.example.net".into(), "intranet.example.com".into()],
            hosts: vec![
                HostInfo {
                    host: "mirror.example.net".into(),
                    best_connections: Some(8),
                    server_cap: None,
                    best_rate: Some(Rate(58_000_000)),
                    downloads: 14,
                    profile: self.settings.host_profiles.first().cloned(),
                },
                HostInfo {
                    host: "data.example.org".into(),
                    best_connections: Some(4),
                    server_cap: Some(4),
                    best_rate: Some(Rate(21_000_000)),
                    downloads: 3,
                    profile: None,
                },
            ],
            polite: PoliteState {
                cap: None,
                baseline_ms: Some(14),
                latest_ms: Some(19),
                user_active: Some(false),
            },
            next_wake: self.settings.schedule.iter().find(|s| s.wake).map(|s| s.at),
            lan: LanView {
                enabled: self.settings.lan_sharing,
                fingerprint: Some("7F3A-91C2-55D0".into()),
                addr: Some("192.168.1.12:47900".into()),
                pairing_code: Some("482913".into()),
                pairing_expires: Some(now() + 103),
                peers: vec![
                    LanPeer {
                        name: "Living-room PC".into(),
                        fingerprint: "a1".into(),
                        short: "A1B2-C3D4-E5F6".into(),
                        addr: Some("192.168.1.20:47900".into()),
                        online: true,
                    },
                    LanPeer {
                        name: "Old laptop".into(),
                        fingerprint: "b2".into(),
                        short: "0F9E-8D7C-6B5A".into(),
                        addr: None,
                        online: false,
                    },
                ],
                discovered: vec![
                    LanFound {
                        name: "Living-room PC".into(),
                        fingerprint: "a1".into(),
                        short: "A1B2-C3D4-E5F6".into(),
                        addrs: vec!["192.168.1.20:47900".into()],
                        paired: true,
                    },
                    LanFound {
                        name: "Mia's MacBook".into(),
                        fingerprint: "c3".into(),
                        short: "C3C3-1234-ABCD".into(),
                        addrs: vec!["192.168.1.31:47900".into()],
                        paired: false,
                    },
                ],
                served_bytes: 7_400_000_000,
                error: None,
            },
            pages: self
                .pages
                .iter()
                .map(|(url, at)| PageMedia {
                    url: url.clone(),
                    result: (self.tick >= at + 6).then(|| self.page_result(url)),
                    pick: false,
                })
                .collect(),
            ytdlp: self.ytdlp.clone(),
            active_limit: 4,
            baler: haul_ipc::BalerStatus { cli: true, gui: true, ..haul_ipc::BalerStatus::default() },
            playlists: watched(),
        };
        self.server.publish(Snapshot { tasks, totals });
    }
}

impl Host {
    fn page_result(&self, url: &str) -> Result<PageInfo, haul_ipc::Msg> {
        if url.contains(".m3u8") {
            let variant = |bandwidth: u64, h: u32| PageFormat {
                id: bandwidth.to_string(),
                ext: "mp4".into(),
                note: Some(format!("{h}p")),
                height: Some(h),
                bitrate: Some(bandwidth / 1000),
                video: true,
                audio: true,
                ..PageFormat::default()
            };
            return Ok(PageInfo {
                live: true,
                stream: Some(haul_ipc::StreamFormat::Hls),
                formats: vec![variant(800_000, 360), variant(2_500_000, 720), variant(5_000_000, 1080)],
                ..PageInfo::default()
            });
        }
        if self.ytdlp.active.is_none() {
            return Err(haul_ipc::Msg::new("ytdlp-missing"));
        }
        let format = |id: &str, h: u32, kbit: u64, size: u64, audio: bool| PageFormat {
            id: id.into(),
            ext: "mp4".into(),
            note: Some(format!("{h}p")),
            width: Some(h * 16 / 9),
            height: Some(h),
            bitrate: Some(kbit),
            size: Some(size),
            video: true,
            audio,
        };
        Ok(PageInfo {
            title: Some("Keynote 2026: what's new".into()),
            duration: Some(3_725),
            formats: vec![
                PageFormat {
                    id: "140".into(),
                    ext: "m4a".into(),
                    note: Some("medium".into()),
                    bitrate: Some(129),
                    size: Some(60_000_000),
                    audio: true,
                    ..PageFormat::default()
                },
                format("18", 360, 600, 280_000_000, true),
                format("22", 720, 2_400, 1_100_000_000, true),
                format("137", 1080, 4_300, 2_000_000_000, false),
            ],
            best: Some("137+140".into()),
            ..PageInfo::default()
        })
    }
}

fn downloads() -> PathBuf {
    std::env::var_os("HOME").map_or_else(std::env::temp_dir, |h| PathBuf::from(h).join("Downloads"))
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The followed playlist, checked daily.
fn watched() -> Vec<haul_ipc::WatchedPlaylist> {
    vec![haul_ipc::WatchedPlaylist {
        group: LECTURES,
        title: lectures().title,
        url: "https://videos.example.org/c/systems-course".into(),
        site: "videos.example.org".into(),
        watch: Some(haul_ipc::Watch { every: DAY, max: Some(5) }),
        checked: Some(now() - 2 * 3600),
        runs: 6,
        found: 1,
        ..haul_ipc::WatchedPlaylist::default()
    }]
}

fn lectures() -> haul_ipc::TaskGroup {
    haul_ipc::TaskGroup { id: LECTURES, title: "Systems course".into() }
}

/// A made-up SHA-256 for a demo file.
fn fake_sha256(name: &str) -> String {
    use std::{
        fmt::Write as _,
        hash::{Hash, Hasher},
    };
    (0..4u8).fold(String::with_capacity(64), |mut hex, i| {
        let mut h = std::hash::DefaultHasher::new();
        (name, i).hash(&mut h);
        let _ = write!(hex, "{:016x}", h.finish());
        hex
    })
}

fn view(id: TaskId, name: &str, kind: Kind, state: State, size: u64) -> TaskView {
    let done_all = state == State::Done;
    let added_at = now() - if done_all { 600 } else { 0 };
    let dir = std::env::var_os("HAUL_DEMO_FILES").map_or_else(downloads, PathBuf::from);
    let http = kind == Kind::Http;
    TaskView {
        id,
        url: format!("https://mirror.example.net/pub/{name}"),
        name: Some(name.into()),
        kind,
        state,
        size: Some(size),
        done: if done_all { size } else { 0 },
        rate: Rate(0),
        connections: 0,
        lanes: Vec::new(),
        added_at,
        path: Some(dir.join(name)),
        torrent: None,
        protocol: http.then(|| if size > 1_000_000_000 { "HTTP/2" } else { "HTTP/1.1" }.into()),
        finished_at: done_all.then(|| added_at + 170),
        verified: None,
        retry: None,
        ..Default::default()
    }
}

fn pause(task: &mut Fake) {
    let v = &mut task.view;
    if let Some(t) = v.torrent.as_mut().filter(|t| t.seeding) {
        t.seeding = false;
        t.up = Rate(0);
    }
    if matches!(v.state, State::Running | State::Probing | State::Throttled(_) | State::Queued) {
        v.state = State::Paused;
        v.rate = Rate(0);
        v.connections = 0;
        v.lanes.iter_mut().for_each(|l| l.conn = None);
        if let Some(t) = v.torrent.as_mut() {
            t.up = Rate(0);
        }
    }
}

fn resume(task: &mut Fake) {
    let v = &mut task.view;
    if !matches!(v.state, State::Paused | State::Failed(_) | State::Queued | State::Probing) {
        return;
    }
    v.state = State::Running;
    let mut conn = 0;
    for lane in v.lanes.iter_mut().filter(|l| l.cursor < l.end) {
        lane.conn = Some(conn);
        conn += 1;
    }
    v.connections = conn;
    if let Some(t) = v.torrent.as_mut() {
        t.up = Rate(2_100_000);
    }
    sum_up(v);
}

fn advance_http(v: &mut TaskView, speed: u64, noise: &[u64], tick: u64) {
    let mut rate = 0;
    for (i, lane) in v.lanes.iter_mut().enumerate() {
        if lane.conn.is_none() {
            continue;
        }
        // Each lane wobbles between 60 % and 140 % of the target speed.
        let wobble = 600 + (noise[i % noise.len()] + tick * 37 + i as u64 * 101) % 800;
        let lane_rate = speed * wobble / 1000;
        lane.cursor = (lane.cursor + lane_rate / TICKS_PER_SEC).min(lane.end);
        lane.rate = Rate(lane_rate);
        rate += lane_rate;
        if lane.cursor >= lane.end {
            lane.conn = None;
            lane.rate = Rate(0);
        }
    }
    v.rate = Rate(rate);
    v.connections = u32::try_from(v.lanes.iter().filter(|l| l.conn.is_some()).count()).unwrap_or(0);
    sum_up(v);
    if v.lanes.iter().all(|l| l.cursor >= l.end) {
        v.state = State::Done;
        v.rate = Rate(0);
        v.finished_at = Some(now());
    }
}

fn advance_torrent(v: &mut TaskView, speed: u64, noise: u64) {
    let size = v.size.unwrap_or(0);
    let Some(t) = v.torrent.as_mut() else { return };
    let missing: Vec<u32> =
        (0..t.piece_count).filter(|&i| t.pieces[(i / 8) as usize] >> (i % 8) & 1 == 0).collect();
    if let Some(&piece) = missing.get(usize::try_from(noise).unwrap_or(0) % missing.len().max(1)) {
        t.pieces[(piece / 8) as usize] |= 1 << (piece % 8);
    }
    let have: u64 = t.pieces.iter().map(|b| u64::from(b.count_ones())).sum();
    t.uploaded += t.up.0 / TICKS_PER_SEC;
    t.peers = 30 + u32::try_from(noise % 15).unwrap_or(0);
    v.done = size / u64::from(t.piece_count) * have;
    v.rate = Rate(speed * (900 + noise % 200) / 1000);
    if missing.len() <= 1 {
        v.state = State::Done;
        v.rate = Rate(0);
        v.done = size;
        v.finished_at = Some(now());
    }
}

fn sum_up(v: &mut TaskView) {
    if v.kind == Kind::Http {
        v.done = v.lanes.iter().map(|l| l.cursor - l.start).sum();
    }
}

/// Updates found but not downloaded; start at login off.
struct FakeSystem;

impl haul_ui::System for FakeSystem {
    fn setup_browser(&self) -> Result<haul_ui::BrowserSetup, String> {
        Ok(haul_ui::BrowserSetup::Ready)
    }

    fn autostart(&self) -> Result<bool, String> {
        Ok(false)
    }

    fn set_autostart(&self, _: bool) -> Result<(), String> {
        Ok(())
    }

    fn update_status(&self) -> haul_ui::UpdateStatus {
        haul_ui::UpdateStatus::Available { version: "0.4.0".into() }
    }

    fn set_automatic_updates(&self, _: bool) {}

    fn check_updates(&self, _: bool) -> haul_ui::UpdateStatus {
        self.update_status()
    }

    fn restart_after_quit(&self) {}
}
