//! The real binary as one instance: `--headless` serves, other `haul` commands drive it.

#![allow(clippy::unwrap_used, clippy::print_stderr)]

use std::{
    path::Path,
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

use haul_testkit::{QuirkServer, Quirks};

fn haul(home: &Path, args: &[&str]) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_haul")).args(args).env("HAUL_HOME", home).output().unwrap();
    eprintln!(
        "haul {args:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(120);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn a_store_that_cannot_open_stops_the_instance() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("state.redb")).unwrap();
    let failed = haul(dir.path(), &["--headless"]);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("opening state database"));
    assert!(!haul(dir.path(), &["list"]).status.success());
}

#[tokio::test(flavor = "multi_thread")]
async fn headless_instance_serves_the_cli() {
    let srv = QuirkServer::start(1 << 20, Quirks::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("state");
    let downloads = dir.path().join("downloads");

    let mut app = Command::new(env!("CARGO_BIN_EXE_haul"))
        .arg("--headless")
        .env("HAUL_HOME", &home)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the socket", || haul(&home, &["list"]).status.success());

    let second = haul(&home, &["--headless"]);
    assert!(second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("already running"));

    let url = srv.url();
    assert!(haul(&home, &["add", &url, "--dir", downloads.to_str().unwrap()]).status.success());
    wait_for("the download", || {
        let list = String::from_utf8_lossy(&haul(&home, &["list"]).stdout).into_owned();
        list.contains("done")
    });
    let list = String::from_utf8_lossy(&haul(&home, &["list"]).stdout).into_owned();
    assert!(list.starts_with('#'), "{list}");
    // The summary a bare `haul` shows in a terminal.
    let summary = haul(&home, &["--cli"]);
    assert!(summary.status.success());
    let summary = String::from_utf8_lossy(&summary.stdout).into_owned();
    assert!(summary.starts_with("Haul is running"), "{summary}");
    assert!(summary.ends_with("Run `haul --gui` to open the window, or `haul --help` for all commands.\n"));

    // `haul get` while the app runs (and holds the database): the app downloads it to where
    // `get` would save it, and the command follows it to the end.
    let other = QuirkServer::start(3 << 20, Quirks::default()).await.unwrap();
    let saved = dir.path().join("got").join("other.bin");
    std::fs::create_dir_all(saved.parent().unwrap()).unwrap();
    let got = haul(&home, &["get", &other.url(), "-o", saved.to_str().unwrap()]);
    assert!(got.status.success());
    assert!(String::from_utf8_lossy(&got.stdout).contains("other.bin"));
    assert_eq!(std::fs::metadata(&saved).unwrap().len(), 3 << 20);
    // The same link again: the app adds nothing (it's in the list), so `get` must not pass
    // the earlier download off as this one when it was asked to save somewhere else...
    let again = dir.path().join("got").join("again.bin");
    let twice = haul(&home, &["get", &other.url(), "-o", again.to_str().unwrap()]);
    assert!(!twice.status.success(), "reported another task's file");
    let said = String::from_utf8_lossy(&twice.stderr);
    assert!(said.contains("already in Haul's list") && said.contains("other.bin"), "{said}");
    assert!(!String::from_utf8_lossy(&twice.stdout).contains("other.bin"));
    assert!(!again.exists());
    // ...but asked for the same place, that download is the one asked for.
    let same = haul(&home, &["get", &other.url(), "-o", saved.to_str().unwrap()]);
    assert!(same.status.success());
    assert!(String::from_utf8_lossy(&same.stdout).contains("other.bin"));
    // What only `get` itself can do is refused, saying why.
    let refused = haul(&home, &["get", &other.url(), "--discard"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--discard"));
    assert!(!haul(&home, &["pause", "#999"]).status.success());
    assert!(haul(&home, &["resume", "all"]).status.success());

    #[cfg(unix)]
    {
        let pid = app.id().to_string();
        assert!(Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
        assert!(app.wait().unwrap().success());
        assert!(!haul(&home, &["list"]).status.success(), "stopped");
    }
    #[cfg(not(unix))]
    {
        app.kill().unwrap();
        app.wait().unwrap();
    }
}
