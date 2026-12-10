//! Kills `haul get` without warning at random moments, then checks the finished file byte for byte.
//! `HAUL_CRASH_ROUNDS` sets the number of kills, `HAUL_CRASH_SEED` replays a run.

#![allow(clippy::unwrap_used, clippy::print_stderr)]

use std::{
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime},
};

use haul_testkit::{QuirkServer, Quirks, pattern};

const SIZE: u64 = 48 << 20;

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn interrupted_get_resumes_the_automatically_named_file() {
    let size = 8 << 20;
    let srv =
        QuirkServer::start(size, Quirks { conn_rate: Some(1_000_000), ..Quirks::default() }).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let get = |folder: &Path| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_haul"));
        cmd.args(["get", &srv.url(), "-c", "1"])
            .current_dir(folder)
            .env("HAUL_HOME", dir.path().join("state"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    };
    let first = get(dir.path()).spawn().unwrap();
    checkpointed(&dir.path().join("state/state.redb")).await;
    assert!(Command::new("kill").args(["-INT", &first.id().to_string()]).status().unwrap().success());
    assert!(first.wait_with_output().unwrap().status.success());

    // Saving the same link elsewhere must neither inherit nor clear the interrupted transfer's progress.
    let other = dir.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let separate = get(&other).spawn().unwrap();
    let name = other.join("file.bin");
    tokio::time::timeout(Duration::from_secs(15), async {
        while !other.join("file.bin.haulpart").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    std::fs::write(&name, b"user file").unwrap();
    let separate = separate.wait_with_output().unwrap();
    assert!(separate.status.success(), "{}", String::from_utf8_lossy(&separate.stderr));
    assert!(!String::from_utf8_lossy(&separate.stdout).contains("resumed"));
    assert_eq!(std::fs::read(name).unwrap(), b"user file");
    let check = |path| {
        let data = std::fs::read(path).unwrap();
        assert_eq!(data.len() as u64, size);
        assert_eq!(pattern::first_mismatch(0, &data), None);
    };
    check(other.join("file (1).bin"));
    let out = get(dir.path()).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("resumed"));
    check(dir.path().join("file.bin"));
    assert!(!dir.path().join("file.bin.haulpart").exists());
    assert!(!dir.path().join("file (1).bin").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn survives_kill_9() {
    let rounds: u32 = env("HAUL_CRASH_ROUNDS").unwrap_or(6);
    let seed = env("HAUL_CRASH_SEED").unwrap_or_else(|| {
        u64::from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().subsec_nanos())
    });
    eprintln!("HAUL_CRASH_SEED={seed}");
    let mut rng = Lcg(seed);

    // Slow enough that the download spans every kill; resets and stalls add recovery paths.
    let quirks = Quirks { conn_rate: Some(1_000_000), reset_after: Some(9 << 20), ..Quirks::default() };
    let srv = QuirkServer::start(SIZE, quirks).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");
    let haul = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_haul"));
        cmd.args(["get", &srv.url(), "-o"]).arg(&dest).env("HAUL_HOME", dir.path().join("state"));
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd
    };

    let mut finished = None;
    let mut killed_complete = false;
    for round in 0..rounds {
        let child = haul().spawn().unwrap();
        // Mostly mid-transfer, sometimes during the probe or the first writes. The first kill
        // comes after the first checkpoint (saved each second), however slow the machine, so
        // there is always something to resume.
        if round == 0 {
            checkpointed(&dir.path().join("state").join("state.redb")).await;
        }
        let first = if round == 0 { 100 } else { 30 };
        tokio::time::sleep(Duration::from_millis(first + rng.next() % 1500)).await;
        let mut child = child;
        child.kill().unwrap();
        let out = child.wait_with_output().unwrap();
        if out.status.success() {
            eprintln!("completed before kill {round}");
            finished = Some(out);
            break;
        }
        // The file gets its name only once it's complete: this kill came after that, before the
        // exit. Running again would refuse to replace it, so there is no report to read.
        if dest.exists() {
            eprintln!("completed as kill {round} came");
            killed_complete = true;
            break;
        }
    }
    // A run that ended by itself reports what it did.
    let report = (!killed_complete).then(|| {
        let out = finished.unwrap_or_else(|| haul().output().unwrap());
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "final run failed ({}): {stdout}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        stdout
    });
    let data = std::fs::read(&dest).unwrap();
    assert_eq!(data.len() as u64, SIZE);
    assert_eq!(pattern::first_mismatch(0, &data), None, "corrupt after kills; seed {seed}");
    if let Some(report) = report {
        assert!(report.contains("resumed"), "nothing was resumed: {report}");
    }
}

/// Waits until `haul get` has saved a checkpoint: its state database written at three moments
/// spread over at least 1.8 s. Setting up writes in a burst, then checkpoints come once a
/// second, so the last of those is a checkpoint. Gives up after two minutes.
async fn checkpointed(db: &Path) {
    let limit = Instant::now() + Duration::from_mins(2);
    let mut writes: Vec<(SystemTime, Instant)> = Vec::new();
    while Instant::now() < limit {
        if let Ok(modified) = std::fs::metadata(db).and_then(|m| m.modified())
            && writes.last().is_none_or(|(last, _)| *last != modified)
        {
            writes.push((modified, Instant::now()));
            let spread = writes.windows(2).filter(|w| w[1].1 - w[0].1 >= Duration::from_millis(900)).count();
            if spread >= 2 {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    eprintln!("no checkpoint seen in two minutes; killing anyway");
}

fn env<T: std::str::FromStr>(name: &str) -> Option<T> {
    std::env::var(name).ok()?.parse().ok()
}

/// Tiny deterministic generator, so a failing seed can be replayed.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
}
