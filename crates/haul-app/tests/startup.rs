//! Measures launch to first frame in a release build on a quiet desktop.
//! The target is under 150 ms across five runs (median). Run it with
//! `cargo test --release -p haul-app --test startup -- --ignored --nocapture`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout, reason = "test")]

use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

const RUNS: usize = 5;
const TARGET_MS: u32 = 150;

/// Launch to first frame, from the app's own timing log.
fn first_frame_ms() -> u32 {
    let home = tempfile::tempdir().unwrap();
    let mut app = Command::new(env!("CARGO_BIN_EXE_haul"))
        .arg("--gui")
        .env("HAUL_HOME", home.path())
        .env("HAUL_LOG", "haul_ui=info")
        .env("NO_COLOR", "1")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = app.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let _reader = thread::spawn(move || {
        let ms = BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
            // The software renderer can't report frames.
            .find(|l| l.contains("step=\"first frame\"") || l.contains("drawing in software"))
            .and_then(|l| l.split("ms=\"").nth(1)?.split('"').next()?.parse().ok());
        let _ = tx.send(ms);
    });
    let ms = rx.recv_timeout(Duration::from_secs(15));
    let _ = app.kill();
    let _ = app.wait();
    ms.expect("timed out waiting for the window")
        .expect("no first frame reported (no display, or drawing in software)")
}

#[test]
#[ignore = "needs a display and a quiet machine; run with --release -- --ignored"]
fn first_frame_within_target() {
    if !cfg!(any(target_os = "macos", windows))
        && std::env::var_os("WAYLAND_DISPLAY").is_none()
        && std::env::var_os("DISPLAY").is_none()
    {
        println!("skipped: no display");
        return;
    }
    let mut runs: Vec<u32> = (0..RUNS).map(|_| first_frame_ms()).collect();
    runs.sort_unstable();
    let median = runs[RUNS / 2];
    println!("first frame, ms: {runs:?}, median {median}");
    if cfg!(debug_assertions) {
        println!("debug build: not checked against {TARGET_MS} ms");
    } else {
        assert!(median < TARGET_MS, "median first frame {median} ms, target {TARGET_MS} ms");
    }
}
