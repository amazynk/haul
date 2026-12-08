//! Haul's own yt-dlp: installed from a local stand-in for the release (a script that prints a
//! version, and its `SHA2-256SUMS`), refused when the checksum is wrong, updated, removed, and
//! preferred over PATH but not over a configured copy.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::{os::unix::fs::PermissionsExt as _, path::Path};

use bytes::Bytes;
use common::*;
use haul_ipc::{Command, Snapshot, YtdlpSource};
use haul_testkit::{Document, QuirkServer, Quirks};
use haul_types::{Checksum, HashAlgo};
use sha2::{Digest as _, Sha256};

const FAKE: &str = "#!/bin/sh\ncase \"$1\" in -U) echo update >> \"$(dirname \"$0\")/updates.log\" ;; esac\necho 2099.01.01\n";

/// Serves `binary` as this platform's release asset, with `SHA2-256SUMS` listing `sum` for it.
async fn release(binary: &[u8], sum: &str) -> (QuirkServer, String) {
    let asset = haul_media::managed::asset().unwrap();
    let doc = |name: &str, body: Bytes| Document {
        path: format!("/rel/{name}"),
        content_type: "application/octet-stream".into(),
        body,
    };
    let sums = format!("{}  yt-dlp\n{sum}  {asset}\n", "0".repeat(64));
    let quirks = Quirks {
        documents: vec![doc(asset, Bytes::copy_from_slice(binary)), doc("SHA2-256SUMS", Bytes::from(sums))],
        ..Quirks::default()
    };
    let server = QuirkServer::start(1, quirks).await.unwrap();
    let base = format!("{}/rel/", server.url().rsplit_once('/').unwrap().0);
    (server, base)
}

fn sha256(data: &[u8]) -> String {
    Checksum::from_bytes(HashAlgo::Sha256, &Sha256::digest(data)).unwrap().hex
}

/// Executable files must live where they may run (`/tmp` may be `noexec`).
fn exec_dir() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

fn idle(s: &Snapshot) -> bool {
    s.totals.ytdlp.job.is_none()
}

fn leftovers(tools: &Path) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(tools) else { return Vec::new() };
    dir.flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".yt-dlp-"))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn installs_updates_and_removes_its_own_copy() {
    let (_server, base) = release(FAKE.as_bytes(), &sha256(FAKE.as_bytes())).await;
    let exec = exec_dir();
    let tools = exec.path().join("tools");
    let setup = Setup::new();
    let mut config = setup.config(3);
    config.tools = Some(tools.clone());
    config.ytdlp_releases = base;
    config.ytdlp = None;
    let (mut client, host) = setup.start_with(config);
    let before = wait(&mut client, idle).await;
    assert!(before.totals.ytdlp.managed.is_none());
    assert!(before.totals.ytdlp.active.as_ref().is_none_or(|a| a.source == YtdlpSource::System));

    client.send(Command::InstallYtdlp).unwrap();
    let snap = wait(&mut client, |s| {
        idle(s) && s.totals.ytdlp.managed.as_ref().is_some_and(|m| m.version.is_some())
            || s.totals.ytdlp.error.is_some()
    })
    .await;
    let status = &snap.totals.ytdlp;
    assert_eq!(status.error, None);
    let own = status.managed.clone().unwrap();
    let path = haul_media::managed::path(&tools);
    assert_eq!(
        (&own.path, own.version.as_deref(), own.source),
        (&path, Some("2099.01.01"), YtdlpSource::Managed)
    );
    // Haul's own copy wins over PATH.
    assert_eq!(status.active, Some(own));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), FAKE);
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(leftovers(&tools), Vec::<String>::new());

    // Installed already: it updates itself.
    client.send(Command::InstallYtdlp).unwrap();
    let log = tools.join("updates.log");
    assert!(eventually(std::time::Duration::from_secs(10), || log.exists()).await);
    let snap = wait(&mut client, idle).await;
    assert_eq!(snap.totals.ytdlp.error, None);
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "update\n");

    client.send(Command::RemoveYtdlp).unwrap();
    let snap = wait(&mut client, |s| s.totals.ytdlp.managed.is_none()).await;
    assert!(!path.exists());
    assert!(snap.totals.ytdlp.active.as_ref().is_none_or(|a| a.source == YtdlpSource::System));
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_checksum_mismatch_installs_nothing() {
    let (_server, base) = release(FAKE.as_bytes(), &sha256(b"something else")).await;
    let exec = exec_dir();
    let tools = exec.path().join("tools");
    let setup = Setup::new();
    let mut config = setup.config(3);
    config.tools = Some(tools.clone());
    config.ytdlp_releases = base;
    config.ytdlp = None;
    let (mut client, host) = setup.start_with(config);
    client.send(Command::InstallYtdlp).unwrap();
    let snap = wait(&mut client, |s| s.totals.ytdlp.error.is_some()).await;
    let error = snap.totals.ytdlp.error.clone().unwrap();
    assert_eq!(error.id, "ytdlp-checksum", "{error}");
    assert!(snap.totals.ytdlp.job.is_none());
    assert!(snap.totals.ytdlp.managed.is_none());
    assert!(!haul_media::managed::path(&tools).exists());
    assert_eq!(leftovers(&tools), Vec::<String>::new());
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_configured_copy_comes_first() {
    let exec = exec_dir();
    let tools = exec.path().join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let write = |path: &Path, version: &str| {
        std::fs::write(path, format!("#!/bin/sh\necho {version}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let own = haul_media::managed::path(&tools);
    write(&own, "1.0-own");
    let mine = exec.path().join("my-yt-dlp");
    write(&mine, "1.0-mine");

    let setup = Setup::new();
    let mut config = setup.config(3);
    config.tools = Some(tools.clone());
    config.ytdlp = Some(mine.clone());
    let (mut client, host) = setup.start_with(config.clone());
    let snap = wait(&mut client, |s| {
        let y = &s.totals.ytdlp;
        y.active.as_ref().is_some_and(|a| a.version.is_some())
            && y.managed.as_ref().is_some_and(|m| m.version.is_some())
    })
    .await;
    let status = &snap.totals.ytdlp;
    let active = status.active.clone().unwrap();
    assert_eq!(
        (active.path, active.version.as_deref(), active.source),
        (mine, Some("1.0-mine"), YtdlpSource::Configured)
    );
    assert_eq!(status.managed.as_ref().unwrap().version.as_deref(), Some("1.0-own"));
    shut_down(client, host).await;

    config.ytdlp = None;
    let (mut client, host) = setup.start_with(config);
    let snap =
        wait(&mut client, |s| s.totals.ytdlp.active.as_ref().is_some_and(|a| a.version.is_some())).await;
    let active = snap.totals.ytdlp.active.unwrap();
    assert_eq!((active.path, active.source), (own, YtdlpSource::Managed));
    shut_down(client, host).await;
}
