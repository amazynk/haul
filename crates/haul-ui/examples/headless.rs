//! Window snapshots without a display or a window on screen: Slint's testing backend with its
//! software rasterizer. `cargo run -p haul-ui --example headless -- <dir>` writes raw RGBA
//! files named `<what>-<width>x<height>.rgba` there:
//! - `seed-retry`: the main window with a finished torrent whose seeding waits to start again;
//! - `schedule-sandboxed`: Settings › Scheduled starts as a Flatpak shows it (no wake option);
//! - `mini-sleep-sandboxed`: Settings › Mini mode in a Flatpak not given logind (the popover's
//!   preview has no "Sleep when done", the page says how to allow it).

#![allow(clippy::print_stderr)]

use std::{path::Path, rc::Rc};

use haul_ipc::{Kind, Msg, Retry, Snapshot, State, TaskView, TorrentStats, Totals};
use haul_types::{Rate, TaskId};
use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
use slint::ComponentHandle as _;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::args_os().nth(1).ok_or("usage: headless <dir>")?;
    let dir = Path::new(&dir);
    std::fs::create_dir_all(dir)?;
    let options =
        TestingBackendOptions { renderer_name: Some("software".into()), ..TestingBackendOptions::default() };
    slint::platform::set_platform(Box::new(TestingBackend::new(options))).map_err(|e| format!("{e:?}"))?;

    let (client, server) = haul_ipc::channel();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let torrent = |id, name: &str, seeding| TaskView {
        id: TaskId(id),
        url: format!("magnet:?xt=urn:btih:{id:040}"),
        name: Some(name.into()),
        kind: Kind::Torrent,
        state: State::Done,
        size: Some(4 << 30),
        done: 4 << 30,
        torrent: Some(TorrentStats {
            up: Rate(if seeding { 820_000 } else { 0 }),
            uploaded: 3 << 30,
            seeds: 0,
            peers: if seeding { 6 } else { 0 },
            pieces: vec![0xFF; 64],
            piece_count: 512,
            seeding,
            files: Vec::new(),
        }),
        ..TaskView::default()
    };
    let waiting = TaskView {
        torrent: None,
        seed_retry: Some(Retry {
            attempt: 2,
            at: now + 60,
            reason: Msg::new("seed-failed")
                .with("error", "starting the BitTorrent session: Address already in use"),
        }),
        ..torrent(2, "Show S01 (1080p)", false)
    };
    server.publish(Snapshot {
        tasks: vec![torrent(1, "debian-13.2.0-amd64-DVD-1.iso", true), waiting],
        totals: Totals::default(),
    });
    let main = Rc::new(haul_ui::MainWindow::new(client)?);
    main.show()?;
    save(dir, "seed-retry", &main.snapshot()?)?;
    main.hide()?;

    // Settings, open over a bare main window.
    let window = haul_ui_markup::main::AppWindow::new()?;
    let settings = window.global::<haul_ui_markup::main::SettingsUi<'_>>();
    window.global::<haul_ui_markup::main::More<'_>>().set_can_wake(false);
    settings.set_page(11);
    settings.set_open(true);
    window.show()?;
    save(dir, "schedule-sandboxed", &window.window().take_snapshot()?)?;
    settings.set_totals(haul_ui_markup::main::MiniTotals {
        sleep_unavailable: true,
        ..haul_ui_markup::main::MiniTotals::default()
    });
    settings.set_prefs(haul_ui_markup::main::MiniPrefs { show_sleep: true, ..settings.get_prefs() });
    settings.set_page(2);
    save(dir, "mini-sleep-sandboxed", &window.window().take_snapshot()?)?;
    drop(server);
    Ok(())
}

fn save(dir: &Path, what: &str, pixels: &slint::SharedPixelBuffer<slint::Rgba8Pixel>) -> std::io::Result<()> {
    let file = dir.join(format!("{what}-{}x{}.rgba", pixels.width(), pixels.height()));
    std::fs::write(&file, pixels.as_bytes())?;
    eprintln!("{}", file.display());
    Ok(())
}
