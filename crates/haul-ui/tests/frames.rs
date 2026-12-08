//! Checks first-frame time and idle redraws using Slint’s offscreen software renderer.

#![allow(clippy::unwrap_used, reason = "tests")]

use std::{
    rc::Rc,
    thread,
    time::{Duration, Instant},
};

use haul_ipc::{Kind, Server, Snapshot, State, TaskView};
use haul_types::{Rate, TaskId};
use haul_ui::MainWindow;
use slint::{
    PhysicalSize, PlatformError,
    platform::{
        Platform, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
    },
};

const SIZE: PhysicalSize = PhysicalSize::new(1440, 900);
/// CPU time the main window may take from construction to its first frame. Debug builds run
/// the generated UI code unoptimised.
const FIRST_FRAME: Duration =
    if cfg!(debug_assertions) { Duration::from_millis(400) } else { Duration::from_millis(100) };

/// One window, drawn on demand into memory.
struct Headless(Rc<MinimalSoftwareWindow>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(Rc::clone(&self.0) as Rc<dyn WindowAdapter>)
    }
}

/// Slint's platform is per thread, so each test sets up its own.
fn headless() -> Rc<MinimalSoftwareWindow> {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    window.set_size(SIZE);
    slint::platform::set_platform(Box::new(Headless(Rc::clone(&window)))).unwrap();
    window
}

/// Draws if anything asked for a frame; true if it did.
fn frame(window: &MinimalSoftwareWindow, pixels: &mut [PremultipliedRgbaColor]) -> bool {
    slint::platform::update_timers_and_animations();
    window.draw_if_needed(|renderer| {
        renderer.render(pixels, SIZE.width as usize);
    })
}

fn task(id: u64, state: State) -> TaskView {
    TaskView {
        id: TaskId(id),
        url: format!("https://example.org/file{id}.iso"),
        name: Some(format!("file{id}.iso")),
        kind: Kind::Http,
        state,
        size: Some(1 << 30),
        done: 1 << 29,
        rate: Rate(0),
        connections: 0,
        lanes: Vec::new(),
        added_at: 1_700_000_000,
        path: None,
        torrent: None,
        protocol: None,
        finished_at: None,
        verified: None,
        retry: None,
        ..Default::default()
    }
}

/// A host with a few downloads that are all at rest.
fn idle_host() -> (haul_ipc::Client, Server) {
    let (client, server) = haul_ipc::channel();
    server.publish(Snapshot {
        tasks: vec![
            task(1, State::Paused),
            task(2, State::Done),
            task(3, State::Queued),
            task(4, State::Failed(haul_ipc::Msg::text("x"))),
        ],
        ..Snapshot::default()
    });
    (client, server)
}

/// Thread CPU time where the platform reports it, which machine load doesn't inflate.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn cpu() -> Option<Duration> {
    use rustix::time::{ClockId, clock_gettime};
    clock_gettime(ClockId::ThreadCPUTime).try_into().ok()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn cpu() -> Option<Duration> {
    None
}

#[test]
fn first_frame_is_quick() {
    let window = headless();
    let mut pixels = vec![PremultipliedRgbaColor::default(); (SIZE.width * SIZE.height) as usize];
    let (client, _server) = idle_host();
    let (wall, cpu_at) = (Instant::now(), cpu());
    let main = MainWindow::new(client).unwrap();
    main.show().unwrap();
    assert!(frame(&window, &mut pixels), "no first frame");
    let used_cpu = cpu_at.zip(cpu()).map(|(a, b)| b.saturating_sub(a));
    let took = used_cpu.unwrap_or_else(|| wall.elapsed());
    eprintln!("first frame: {used_cpu:?} CPU, {:?} wall", wall.elapsed());
    assert!(took < FIRST_FRAME, "first frame took {took:?}, over {FIRST_FRAME:?}");
}

#[test]
fn idle_window_draws_nothing() {
    let window = headless();
    let mut pixels = vec![PremultipliedRgbaColor::default(); (SIZE.width * SIZE.height) as usize];
    let (client, server) = idle_host();
    let main = MainWindow::new(client).unwrap();
    main.show().unwrap();
    assert!(frame(&window, &mut pixels), "no first frame");
    // Long enough for the snapshot pump, the progress pump and toast timers to come round.
    let until = Instant::now() + Duration::from_secs(3);
    let mut frames = 0;
    while Instant::now() < until {
        frames += u32::from(frame(&window, &mut pixels));
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(frames, 0, "an idle window drew {frames} frames in 3 s");

    // The check can see frames: a download starting is drawn.
    server.publish(Snapshot { tasks: vec![task(1, State::Running)], ..Snapshot::default() });
    let until = Instant::now() + Duration::from_secs(1);
    while Instant::now() < until && !frame(&window, &mut pixels) {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(Instant::now() < until, "a change wasn't drawn");
}
