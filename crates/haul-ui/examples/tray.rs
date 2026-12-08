//! The tray, its popover and the mini-mode settings on a fake host:
//! `cargo run -p haul-ui --example tray`.
//!
//! `HAUL_TRAY_FLOATING=strip|pill` starts with a floating window, `HAUL_TRAY_POPOVER=1` with
//! the popover open, `HAUL_TRAY_EVERYTHING=1` with every popover section, `HAUL_TRAY_SNAPSHOT=<dir>`
//! saves every open window there after 2 s. Settings opens on the mini-mode page.

use std::{path::Path, rc::Rc, thread, time::Duration};

use haul_ipc::{Command, HostSettings, Kind, Lane, Server, Snapshot, State, TaskView, Totals, Until};
use haul_types::{Rate, TaskId};
use haul_ui::{Floating, MiniModeSettings};

fn main() -> Result<(), slint::PlatformError> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("haul_ui::timing=info")),
        )
        .init();
    haul_ui::init()?;
    let (client, server) = haul_ipc::channel();
    thread::spawn(move || FakeHost::new(server).run());

    let app = Rc::new(haul_ui::App::with_prefs_file(client, None)?);
    let theme = match std::env::var("HAUL_DEMO_THEME").as_deref() {
        Ok("light") => haul_ui::ThemeChoice::Light,
        Ok("dark") => haul_ui::ThemeChoice::Dark,
        _ => haul_ui::ThemeChoice::System,
    };
    app.set_look(theme, std::env::var("HAUL_DEMO_LANG").ok().as_deref());
    let settings = MiniModeSettings {
        floating: match std::env::var("HAUL_TRAY_FLOATING").as_deref() {
            Ok("strip") => Floating::Strip,
            Ok("pill") => Floating::Pill,
            _ => Floating::Off,
        },
        ..MiniModeSettings::default()
    };
    let settings = if std::env::var_os("HAUL_TRAY_EVERYTHING").is_some() {
        MiniModeSettings { show_finish: true, show_limit: true, lane_colours: true, ..settings }
    } else {
        settings
    };
    app.tray()?.set_settings(settings)?;
    app.open_settings_page(2)?;
    // After the other windows are up, so its first frame is timed alone.
    if std::env::var_os("HAUL_TRAY_POPOVER").is_some() {
        let a = Rc::clone(&app);
        slint::Timer::single_shot(Duration::from_millis(1200), move || {
            drop(a.tray().map(|t| t.toggle_popover()));
        });
    }
    if let Some(dir) = std::env::var_os("HAUL_TRAY_SNAPSHOT") {
        let app = Rc::clone(&app);
        slint::Timer::single_shot(Duration::from_secs(2), move || {
            save_snapshots(&app, Path::new(&dir));
            let _ = slint::quit_event_loop();
        });
    }
    app.run()
}

/// Writes raw RGBA as `<name>-<w>x<h>.rgba`; `magick -size WxH -depth 8 rgba:F out.png` converts it.
fn save_snapshots(app: &haul_ui::App, dir: &Path) {
    for (name, pixels) in app.snapshots() {
        let file = dir.join(format!("{name}-{}x{}.rgba", pixels.width(), pixels.height()));
        let _ = std::fs::write(file, pixels.as_bytes());
    }
}

struct Fake {
    view: TaskView,
    /// Unthrottled speed in bytes per second.
    base: u64,
}

struct FakeHost {
    server: Server,
    tasks: Vec<Fake>,
    limit: Option<Rate>,
    paused_until: Option<Until>,
    finish_by: Option<u64>,
    sleep_when_done: bool,
    settings: HostSettings,
    seed: u64,
}

impl FakeHost {
    fn new(server: Server) -> Self {
        let tasks = vec![
            fake(1, "ubuntu-26.04-desktop-amd64.iso", 5_800_000_000, 0.48, 61_000_000, 4, Kind::Http),
            fake(2, "debian-13.2.0-amd64-DVD-1.iso", 3_900_000_000, 0.63, 18_000_000, 0, Kind::Torrent),
            fake(3, "lecture-12-distributed-systems.mp4", 900_000_000, 0.41, 21_000_000, 4, Kind::Http),
            fake(4, "climate-reanalysis-part-07.tar.zst", 9_000_000_000, 0.14, 9_200_000, 3, Kind::Http),
            fake(5, "blender-5.1-linux-x64.tar.xz", 412_000_000, 0.70, 23_000_000, 3, Kind::Http),
            fake(6, "fedora-44-workstation.iso", 2_300_000_000, 0.0, 0, 0, Kind::Http),
        ];
        Self {
            server,
            tasks,
            limit: None,
            paused_until: None,
            finish_by: None,
            sleep_when_done: false,
            settings: HostSettings::default(),
            seed: 7,
        }
    }

    fn run(mut self) {
        const TICK: Duration = Duration::from_millis(250);
        if let Some(t) = self.tasks.get_mut(3) {
            t.view.state = State::Throttled(503);
        }
        if let Some(t) = self.tasks.get_mut(5) {
            t.view.state = State::Queued;
        }
        loop {
            while let Some(command) = self.server.try_recv() {
                self.apply(&command);
            }
            self.step(TICK);
            self.server.publish(self.snapshot());
            thread::sleep(TICK);
        }
    }

    fn apply(&mut self, command: &Command) {
        let (from, to) = match command {
            Command::PauseAll => (running as fn(&TaskView) -> bool, State::Paused),
            Command::PauseUntil(until) => {
                self.paused_until = Some(*until);
                (running as fn(&TaskView) -> bool, State::Paused)
            }
            Command::ResumeAll => {
                self.paused_until = None;
                (paused as fn(&TaskView) -> bool, State::Running)
            }
            Command::SetLimit(limit) => {
                self.limit = *limit;
                return;
            }
            Command::FinishBy(at) => {
                self.finish_by = *at;
                return;
            }
            Command::SleepWhenDone(on) => {
                self.sleep_when_done = *on;
                return;
            }
            Command::Configure(settings) => {
                self.settings = settings.clone();
                return;
            }
            _ => return,
        };
        for t in self.tasks.iter_mut().filter(|t| from(&t.view)) {
            t.view.state = to.clone();
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "fake numbers"
    )]
    fn step(&mut self, tick: Duration) {
        let wanted: u64 = self.tasks.iter().filter(|t| running(&t.view)).map(|t| t.base).sum();
        let scale = match self.limit {
            Some(cap) if wanted > cap.0 => cap.0 as f64 / wanted as f64,
            _ => 1.0,
        };
        for i in 0..self.tasks.len() {
            let jitter = 0.9 + 0.2 * self.random();
            let t = &mut self.tasks[i];
            if !running(&t.view) {
                t.view.rate = Rate(0);
                continue;
            }
            let rate = (t.base as f64 * scale * jitter) as u64;
            t.view.rate = Rate(rate);
            let step = (rate as f64 * tick.as_secs_f64()) as u64;
            advance(&mut t.view, step);
        }
    }

    fn random(&mut self) -> f64 {
        self.seed = self.seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        f64::from(u32::try_from(self.seed >> 32).unwrap_or_default()) / f64::from(u32::MAX)
    }

    fn snapshot(&self) -> Snapshot {
        let tasks: Vec<TaskView> = self.tasks.iter().map(|t| t.view.clone()).collect();
        let active = tasks.iter().filter(|t| running(t)).count();
        Snapshot {
            totals: Totals {
                down: Rate(tasks.iter().map(|t| t.rate.0).sum()),
                up: Rate(0),
                active: u32::try_from(active).unwrap_or(u32::MAX),
                queued: u32::try_from(tasks.iter().filter(|t| t.state == State::Queued).count()).unwrap_or(0),
                limit: self.limit,
                paused_until: self.paused_until,
                finish_by: self.finish_by,
                sleep_when_done: self.sleep_when_done,
                link_capacity: Some(Rate(117_500_000)),
                settings: self.settings.clone(),
                ..Totals::default()
            },
            tasks,
        }
    }
}

fn running(t: &TaskView) -> bool {
    matches!(t.state, State::Running | State::Throttled(_))
}

fn paused(t: &TaskView) -> bool {
    t.state == State::Paused
}

/// Moves every lane forward, starting over when the file completes so the demo keeps going.
fn advance(view: &mut TaskView, bytes: u64) {
    let Some(size) = view.size else { return };
    if view.lanes.is_empty() {
        view.done = (view.done + bytes) % size;
        return;
    }
    let share = bytes / view.lanes.len() as u64;
    for lane in &mut view.lanes {
        lane.cursor = (lane.cursor + share).min(lane.end);
    }
    if view.lanes.iter().all(|l| l.cursor >= l.end) {
        for lane in &mut view.lanes {
            lane.cursor = lane.start;
        }
    }
    view.done = view.lanes.iter().map(|l| l.cursor - l.start).sum();
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "fake numbers"
)]
fn fake(id: u64, name: &str, size: u64, done: f64, base: u64, conns: u32, kind: Kind) -> Fake {
    let part = size / u64::from(conns.max(1));
    let lanes = (0..u64::from(conns))
        .map(|k| {
            // Lanes a little ahead or behind each other, like the mock.
            let skew = ((k * 37) % 7) as f64 - 3.0;
            let filled = ((done + skew * 0.04).clamp(0.0, 1.0) * part as f64) as u64;
            Lane {
                start: k * part,
                cursor: k * part + filled,
                end: (k + 1) * part,
                conn: u32::try_from(k).ok(),
                rate: haul_types::Rate(0),
            }
        })
        .collect::<Vec<_>>();
    let done_bytes = if lanes.is_empty() {
        (size as f64 * done) as u64
    } else {
        lanes.iter().map(|l| l.cursor - l.start).sum()
    };
    Fake {
        view: TaskView {
            id: TaskId(id),
            url: format!("https://mirror.example/{name}"),
            name: Some(name.into()),
            kind,
            state: State::Running,
            size: Some(size),
            done: done_bytes,
            rate: Rate(0),
            connections: conns,
            lanes,
            added_at: 0,
            path: None,
            torrent: None,
            protocol: None,
            finished_at: None,
            verified: None,
            retry: None,
            ..Default::default()
        },
        base,
    }
}
