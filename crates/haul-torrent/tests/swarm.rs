//! Two sessions on localhost, introduced by a local tracker: no DHT, no internet.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use haul_torrent::{Config, Phase, Status, Torrent, Torrents, testing::Tracker};
use haul_types::Rate;

const SIZE: usize = 3 << 20;

fn data() -> Vec<u8> {
    (0..SIZE).map(|i| u8::try_from((i * 7 + i / 4093) % 251).unwrap()).collect()
}

fn config(dir: &Path, tracker: &Tracker) -> Config {
    Config { extra_trackers: vec![tracker.url().to_owned()], ..Config::isolated(dir) }
}

/// A seeder for a 3 MiB file; returns its session and the magnet link.
async fn seeder(root: &Path, tracker: &Tracker) -> (Torrents, String) {
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let file = src.join("data.bin");
    std::fs::write(&file, data()).unwrap();
    let bytes = haul_torrent::make_torrent(&file, vec![tracker.url().to_owned()]).await.unwrap();
    let seeder = Torrents::new(config(&root.join("seed-state"), tracker));
    let magnet = seeder.save_file(&bytes).unwrap();
    seeder.adopt(&magnet, &src).unwrap();
    let torrent = seeder.start(&magnet, &src).await.unwrap();
    wait("seeding", &torrent, |s| s.phase == Phase::Seeding).await;
    (seeder, magnet)
}

async fn wait(what: &str, torrent: &Torrent, ok: impl Fn(&Status) -> bool) -> Status {
    let check = async {
        loop {
            let status = torrent.status();
            if ok(&status) {
                return status;
            }
            assert!(!matches!(status.phase, Phase::Failed(_)), "{status:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let Ok(status) = tokio::time::timeout(Duration::from_secs(60), check).await else {
        panic!("{what}: timed out at {:?}", torrent.status());
    };
    status
}

#[tokio::test(flavor = "multi_thread")]
async fn magnet_downloads_pauses_and_resumes_after_restart() {
    let root = tempfile::tempdir().unwrap();
    let tracker = Tracker::start().await.unwrap();
    let (seeder, magnet) = seeder(root.path(), &tracker).await;
    let downloads: PathBuf = root.path().join("downloads");
    let state = root.path().join("dl-state");

    let leecher = Torrents::new(config(&state, &tracker));
    leecher.set_limits(Some(Rate(512 << 10)), None);
    let torrent = leecher.start(&magnet, &downloads).await.unwrap();
    let status = wait("started", &torrent, |s| s.phase == Phase::Downloading).await;
    assert_eq!(status.name.as_deref(), Some("data.bin"));
    assert_eq!(status.size, SIZE as u64);
    assert_eq!(status.path, Some(downloads.join("data.bin")));
    assert_eq!(status.files.len(), 1);

    leecher.pause(&torrent).await.unwrap();
    let paused = wait("paused", &torrent, |s| s.phase == Phase::Paused).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(torrent.status().done, paused.done, "nothing arrives while paused");
    assert!(paused.done < SIZE as u64, "the limit holds it back");
    let torrent = leecher.start(&magnet, &downloads).await.unwrap();
    wait("unpaused", &torrent, |s| s.phase == Phase::Downloading && s.done >= paused.done).await;
    leecher.pause(&torrent).await.unwrap();
    leecher.shutdown().await;
    drop(leecher);

    // A new session picks it up from librqbit's saved state: no metadata lookup. (Its piece
    // bitfield is only flushed every 16 MiB, so pieces since then are fetched again.)
    let leecher = Torrents::new(config(&state, &tracker));
    assert!(leecher.knows(&magnet));
    assert!(leecher.get(&magnet).await.is_some(), "restored from the session");
    let torrent = leecher.start(&magnet, &downloads).await.unwrap();
    wait("resumed", &torrent, |s| s.phase == Phase::Downloading || s.phase == Phase::Seeding).await;
    leecher.set_limits(None, None);
    let done = wait("finished", &torrent, |s| s.phase == Phase::Seeding).await;
    assert_eq!(done.done, SIZE as u64);
    assert_eq!(done.pieces.iter().map(|b| b.count_ones()).sum::<u32>(), done.piece_count);
    assert!(std::fs::read(downloads.join("data.bin")).unwrap() == data(), "content differs");

    leecher.remove(&magnet).await.unwrap();
    assert!(!leecher.knows(&magnet));
    assert!(!downloads.join("data.bin").exists());
    leecher.shutdown().await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rejects_bad_files_and_existing_targets() {
    let root = tempfile::tempdir().unwrap();
    let tracker = Tracker::start().await.unwrap();
    let torrents = Torrents::new(config(&root.path().join("state"), &tracker));
    assert!(torrents.save_file(b"not bencode").is_err());

    let file = root.path().join("data.bin");
    std::fs::write(&file, b"someone else's file").unwrap();
    let bytes = haul_torrent::make_torrent(&file, Vec::new()).await.unwrap();
    let magnet = torrents.save_file(&bytes).unwrap();
    assert!(magnet.contains("dn=data.bin"), "{magnet}");
    // Never written over without asking.
    let err = torrents.start(&magnet, root.path()).await.unwrap_err();
    assert!(format!("{err:#}").contains("already exists"), "{err:#}");
    assert_eq!(std::fs::read(&file).unwrap(), b"someone else's file");
    torrents.shutdown().await;
}
