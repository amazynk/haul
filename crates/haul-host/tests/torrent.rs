//! Torrent tasks through the host, swarming on localhost via a local tracker.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::{path::Path, time::Duration};

use common::*;
use haul_host::{HostConfig, TorrentConfig};
use haul_ipc::{AddRequest, Command, HostSettings, Kind, State};
use haul_torrent::{Phase, Torrents, testing::Tracker};
use haul_types::Rate;

const SIZE: usize = 2 << 20;

fn data() -> Vec<u8> {
    (0..SIZE).map(|i| u8::try_from((i * 13 + i / 1021) % 253).unwrap()).collect()
}

fn torrent_config(dir: &Path, tracker: Option<&Tracker>) -> TorrentConfig {
    TorrentConfig {
        extra_trackers: tracker.map_or_default(|t| vec![t.url().to_owned()]),
        ..TorrentConfig::isolated(dir)
    }
}

fn config(setup: &Setup, tracker: Option<&Tracker>) -> HostConfig {
    let mut config = setup.config(3);
    config.torrents = Some(torrent_config(&setup.dir.path().join("torrents"), tracker));
    config
}

/// Seeds `data.iso` from its own session; returns it with the `.torrent` file's bytes.
async fn seeder(root: &Path, tracker: &Tracker) -> (Torrents, Vec<u8>) {
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let file = src.join("data.iso");
    std::fs::write(&file, data()).unwrap();
    let bytes = haul_torrent::make_torrent(&file, vec![tracker.url().to_owned()]).await.unwrap();
    let seeder = Torrents::new(torrent_config(&root.join("seed-state"), Some(tracker)));
    let magnet = seeder.save_file(&bytes).unwrap();
    seeder.adopt(&magnet, &src).unwrap();
    let torrent = seeder.start(&magnet, &src).await.unwrap();
    let seeding = async {
        while torrent.status().phase != Phase::Seeding {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), seeding).await.unwrap();
    (seeder, bytes)
}

/// Seeds the folder `Show` (two archives, one of them split, and a picture) from its own session.
async fn folder_seeder(root: &Path, tracker: &Tracker) -> (Torrents, Vec<u8>) {
    let src = root.join("src");
    let show = src.join("Show");
    std::fs::create_dir_all(&show).unwrap();
    for (name, byte) in [("notes.zip", 1u8), ("s01.part1.rar", 2), ("s01.part2.rar", 3), ("cover.jpg", 4)] {
        std::fs::write(show.join(name), vec![byte; 64 << 10]).unwrap();
    }
    let bytes = haul_torrent::make_torrent(&show, vec![tracker.url().to_owned()]).await.unwrap();
    let seeder = Torrents::new(torrent_config(&root.join("seed-state"), Some(tracker)));
    let magnet = seeder.save_file(&bytes).unwrap();
    seeder.adopt(&magnet, &src).unwrap();
    let torrent = seeder.start(&magnet, &src).await.unwrap();
    let seeding = async {
        while torrent.status().phase != Phase::Seeding {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), seeding).await.unwrap();
    (seeder, bytes)
}

/// The `Show` torrent unpacked while it seeds, with what keeps it going.
struct Seeding {
    client: haul_ipc::Client,
    host: tokio::task::JoinHandle<()>,
    seeder: Torrents,
    _tracker: Tracker,
    task: haul_ipc::TaskView,
}

/// Adds the `Show` torrent with unpacking on its own and the Trash option on, and waits until
/// its archives are unpacked while it seeds.
async fn unpacked_while_seeding(setup: &Setup) -> Seeding {
    use haul_ipc::{UnpackMode, UnpackSettings, UnpackState};

    let bin = setup.places().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("baler"), b"").unwrap();
    let tracker = Tracker::start().await.unwrap();
    let (seeder, bytes) = folder_seeder(setup.dir.path(), &tracker).await;
    let (mut client, host) = setup.start_with(config(setup, Some(&tracker)));
    let snap = wait(&mut client, |s| s.totals.baler.cli).await;
    let unpack = UnpackSettings { mode: UnpackMode::Auto, trash_archive: true, ..UnpackSettings::default() };
    client.send(Command::Configure(HostSettings { unpack, ..snap.totals.settings })).unwrap();
    wait(&mut client, |s| s.totals.settings.unpack.mode == UnpackMode::Auto).await;
    let request = AddRequest { url: "Show.torrent".into(), torrent: Some(bytes), ..AddRequest::default() };
    client.send(Command::Add(request)).unwrap();
    let snap = wait(&mut client, |s| {
        s.tasks
            .first()
            .and_then(|t| t.unpack.as_ref())
            .is_some_and(|u| matches!(u.state, UnpackState::Done { .. }))
    })
    .await;
    Seeding { client, host, seeder, _tracker: tracker, task: snap.tasks[0].clone() }
}

fn trashed(setup: &Setup) -> Vec<std::path::PathBuf> {
    let mut trashed = setup.trash.trashed.lock().unwrap().clone();
    trashed.sort();
    trashed
}

/// A finished torrent's archives unpack one after another; while it seeds they're never put in
/// the Trash, and once seeding is over they go there by themselves.
#[tokio::test(flavor = "multi_thread")]
async fn archives_in_a_finished_torrent_unpack_but_stay_while_seeding() {
    use haul_ipc::UnpackState;

    let setup = Setup::new();
    let Seeding { mut client, host, seeder, _tracker, task } = unpacked_while_seeding(&setup).await;
    let show = setup.downloads().join("Show");
    let u = task.unpack.as_ref().unwrap();
    assert_eq!(
        u.state,
        UnpackState::Done {
            into: Some(show.clone()),
            trashed: false,
            partly: false,
            seeding: true,
            trash_later: true
        }
    );
    assert_eq!((u.count(), u.unpacked), (2, 1));
    let unpacked_archives: Vec<_> =
        setup.runner.calls().iter().map(|c| c.args.last().unwrap().clone()).collect();
    assert_eq!(
        unpacked_archives,
        [show.join("notes.zip").into_os_string(), show.join("s01.part1.rar").into_os_string()]
    );
    assert_eq!(trashed(&setup), Vec::<std::path::PathBuf>::new(), "still seeding");

    // Paused, seeding is over for good: the archives go to the Trash without unpacking again.
    client.send(Command::Pause(task.id)).unwrap();
    let snap = wait(&mut client, |s| {
        matches!(
            s.tasks[0].unpack.as_ref().map(|u| &u.state),
            Some(UnpackState::Done { trashed: true, seeding: false, trash_later: false, .. })
        )
    })
    .await;
    assert!(!snap.tasks[0].torrent.as_ref().unwrap().seeding);
    assert_eq!(setup.runner.calls().len(), 2, "not unpacked again");
    assert_eq!(
        trashed(&setup),
        [show.join("notes.zip"), show.join("s01.part1.rar"), show.join("s01.part2.rar")]
    );
    assert!(show.join("cover.jpg").exists());

    // Unpacking again after seeding still trashes what's left.
    client.send(Command::Unpack { id: task.id, password: None, remember: false }).unwrap();
    let again = eventually(Duration::from_secs(10), || setup.runner.calls().len() == 4);
    assert!(again.await, "both archives again");
    shut_down(client, host).await;
    seeder.shutdown().await;
}

/// An archive that changed (or went) while the torrent seeded stays; the rest still go.
#[tokio::test(flavor = "multi_thread")]
async fn changed_archives_stay_when_seeding_ends() {
    use haul_ipc::UnpackState;

    let setup = Setup::new();
    let Seeding { mut client, host, seeder, _tracker, task } = unpacked_while_seeding(&setup).await;
    let show = setup.downloads().join("Show");
    let mut zip = std::fs::OpenOptions::new().append(true).open(show.join("notes.zip")).unwrap();
    std::io::Write::write_all(&mut zip, b"edited").unwrap();
    drop(zip);

    client.send(Command::Pause(task.id)).unwrap();
    let gone = eventually(Duration::from_secs(10), || trashed(&setup).len() == 2);
    assert!(gone.await, "{:?}", trashed(&setup));
    assert_eq!(trashed(&setup), [show.join("s01.part1.rar"), show.join("s01.part2.rar")]);
    let snap = wait(&mut client, |s| {
        matches!(s.tasks[0].unpack.as_ref().map(|u| &u.state), Some(UnpackState::Done { seeding: false, .. }))
    })
    .await;
    let Some(UnpackState::Done { trashed: all, .. }) = snap.tasks[0].unpack.as_ref().map(|u| &u.state) else {
        unreachable!()
    };
    assert!(!all, "not every archive went");
    shut_down(client, host).await;
    seeder.shutdown().await;
}

/// Archives kept while a torrent seeds survive a restart; at the next start they stay while
/// seeding resumes, and go to the Trash once it can't (its session state is gone).
#[tokio::test(flavor = "multi_thread")]
async fn archives_go_at_a_start_where_seeding_cant_resume() {
    use haul_ipc::UnpackState;

    let setup = Setup::new();
    let Seeding { client, host, seeder, _tracker: tracker, task } = unpacked_while_seeding(&setup).await;
    let show = setup.downloads().join("Show");
    let tracker_url = Some(&tracker);
    shut_down(client, host).await;
    assert_eq!(trashed(&setup), Vec::<std::path::PathBuf>::new(), "quitting isn't the end of seeding");

    // Seeding resumes: the archives still wait.
    let (mut client, host) = setup.start_with(config(&setup, tracker_url));
    let snap =
        wait(&mut client, |s| s.tasks.first().and_then(|t| t.torrent.as_ref()).is_some_and(|t| t.seeding))
            .await;
    assert!(matches!(
        snap.tasks[0].unpack.as_ref().map(|u| &u.state),
        Some(UnpackState::Done { seeding: true, trash_later: true, trashed: false, .. })
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(trashed(&setup), Vec::<std::path::PathBuf>::new(), "still seeding");
    shut_down(client, host).await;

    // The BitTorrent session's state is lost: seeding can't resume, so the archives go now.
    let mut lost = config(&setup, tracker_url);
    lost.torrents = Some(torrent_config(&setup.dir.path().join("torrents-lost"), tracker_url));
    let (mut client, host) = setup.start_with(lost);
    let snap = wait(&mut client, |s| {
        matches!(
            s.tasks.first().and_then(|t| t.unpack.as_ref()).map(|u| &u.state),
            Some(UnpackState::Done { trashed: true, seeding: false, trash_later: false, .. })
        )
    })
    .await;
    assert_eq!(snap.tasks[0].id, task.id);
    assert!(snap.tasks[0].torrent.as_ref().is_none_or(|t| !t.seeding));
    assert_eq!(
        trashed(&setup),
        [show.join("notes.zip"), show.join("s01.part1.rar"), show.join("s01.part2.rar")]
    );
    assert!(show.join("cover.jpg").exists());
    assert_eq!(setup.runner.calls().len(), 2, "not unpacked again");
    shut_down(client, host).await;

    // Only once: the next start has nothing left to trash.
    setup.trash.trashed.lock().unwrap().clear();
    let (mut client, host) = setup.start_with(config(&setup, None));
    wait(&mut client, |s| s.tasks.len() == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(trashed(&setup), Vec::<std::path::PathBuf>::new());
    shut_down(client, host).await;
    seeder.shutdown().await;
}

/// A torrent index that can't be read at the start doesn't mean every torrent stopped seeding:
/// the archives kept for the Trash stay, and the broken index is kept aside.
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_torrent_index_trashes_nothing() {
    use haul_ipc::UnpackState;

    let setup = Setup::new();
    let Seeding { client, host, seeder, _tracker: tracker, task } = unpacked_while_seeding(&setup).await;
    shut_down(client, host).await;
    let index = setup.dir.path().join("torrents").join("index.json");
    assert!(index.is_file());
    std::fs::write(&index, b"{\"links\": {").unwrap();

    let (mut client, host) = setup.start_with(config(&setup, Some(&tracker)));
    let snap = wait(&mut client, |s| s.tasks.len() == 1).await;
    assert_eq!(snap.tasks[0].id, task.id);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(trashed(&setup), Vec::<std::path::PathBuf>::new(), "nothing trashed");
    let snap = client.latest();
    assert!(matches!(
        snap.tasks[0].unpack.as_ref().map(|u| &u.state),
        Some(UnpackState::Done { trash_later: true, trashed: false, .. })
    ));
    assert_eq!(std::fs::read(index.with_extension("json.bad")).unwrap(), b"{\"links\": {");
    shut_down(client, host).await;
    seeder.shutdown().await;
}

/// Seeding resumed quickly in tests: first retry after `first`, at most `tries`.
fn quick_retries(setup: &Setup, tracker: &Tracker, first: Duration, tries: u32) -> HostConfig {
    let mut config = config(setup, Some(tracker));
    config.seed_retry = haul_host::RetryPolicy {
        first,
        max_delay: first,
        max_attempts: tries,
        give_up_after: Duration::from_mins(10),
    };
    config
}

/// The session's own folder is a file, so the `BitTorrent` session can't open; `undo` puts it back.
struct Blocked {
    session: std::path::PathBuf,
    away: std::path::PathBuf,
}

impl Blocked {
    fn new(setup: &Setup) -> Self {
        let session = setup.dir.path().join("torrents").join("session");
        let away = session.with_extension("away");
        std::fs::rename(&session, &away).unwrap();
        std::fs::write(&session, b"").unwrap();
        Self { session, away }
    }

    fn undo(self) {
        std::fs::remove_file(&self.session).unwrap();
        std::fs::rename(&self.away, &self.session).unwrap();
    }
}

/// Seeding that can't start at the next run because the session won't open (an error that may
/// pass) is tried again with back-off, and the kept archives wait; once it opens, seeding
/// resumes and nothing went to the Trash.
#[tokio::test(flavor = "multi_thread")]
async fn seeding_that_cant_start_is_tried_again() {
    use haul_ipc::UnpackState;

    let setup = Setup::new();
    let Seeding { client, host, seeder, _tracker: tracker, task } = unpacked_while_seeding(&setup).await;
    shut_down(client, host).await;
    let blocked = Blocked::new(&setup);

    let (mut client, host) =
        setup.start_with(quick_retries(&setup, &tracker, Duration::from_millis(500), 1000));
    let snap = wait(&mut client, |s| s.tasks.first().is_some_and(|t| t.seed_retry.is_some())).await;
    let retry = snap.tasks[0].seed_retry.clone().unwrap();
    assert_eq!(retry.reason.id, "seed-failed", "{retry:?}");
    assert!(retry.reason.arg("error").unwrap().contains("BitTorrent session"), "{retry:?}");
    // It keeps trying, and the archives keep waiting.
    let snap = wait(&mut client, |s| s.tasks[0].seed_retry.as_ref().is_some_and(|r| r.attempt >= 3)).await;
    assert_eq!(trashed(&setup), Vec::<std::path::PathBuf>::new(), "seeding isn't over");
    assert!(matches!(
        snap.tasks[0].unpack.as_ref().map(|u| &u.state),
        Some(UnpackState::Done { seeding: true, trash_later: true, trashed: false, .. })
    ));

    blocked.undo();
    let snap = wait(&mut client, |s| {
        s.tasks[0].seed_retry.is_none() && s.tasks[0].torrent.as_ref().is_some_and(|t| t.seeding)
    })
    .await;
    assert_eq!(snap.tasks[0].id, task.id);
    assert!(matches!(
        snap.tasks[0].unpack.as_ref().map(|u| &u.state),
        Some(UnpackState::Done { seeding: true, trash_later: true, trashed: false, .. })
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(trashed(&setup), Vec::<std::path::PathBuf>::new());
    shut_down(client, host).await;
    seeder.shutdown().await;
}

/// Seeding ends for good, and the kept archives go to the Trash, when the error can't pass (the
/// saved `.torrent` is broken: not tried again) or the tries run out.
#[tokio::test(flavor = "multi_thread")]
async fn seeding_that_cant_start_ends_for_good() {
    use haul_ipc::UnpackState;

    let all_gone = |s: &haul_ipc::Snapshot| {
        matches!(
            s.tasks.first().and_then(|t| t.unpack.as_ref()).map(|u| &u.state),
            Some(UnpackState::Done { trashed: true, seeding: false, trash_later: false, .. })
        )
    };
    for permanent in [true, false] {
        let setup = Setup::new();
        let Seeding { client, host, seeder, _tracker: tracker, .. } = unpacked_while_seeding(&setup).await;
        let show = setup.downloads().join("Show");
        shut_down(client, host).await;
        let state = setup.dir.path().join("torrents");
        if permanent {
            // No resume data, and the saved .torrent is unreadable.
            std::fs::remove_dir_all(state.join("session")).unwrap();
            for file in std::fs::read_dir(state.join("files")).unwrap() {
                std::fs::write(file.unwrap().path(), b"not bencode").unwrap();
            }
        } else {
            let _blocked = Blocked::new(&setup);
        }

        let config = quick_retries(&setup, &tracker, Duration::from_millis(200), 3);
        let (mut client, host) = setup.start_with(config);
        let tries = std::cell::Cell::new(0);
        let snap = wait(&mut client, |s| {
            if let Some(r) = s.tasks.first().and_then(|t| t.seed_retry.as_ref()) {
                tries.set(tries.get().max(r.attempt));
            }
            all_gone(s)
        })
        .await;
        if permanent {
            assert_eq!(tries.get(), 0, "a broken file isn't tried again");
        } else {
            assert!((1..=3).contains(&tries.get()), "tried again, at most 3 times: {}", tries.get());
        }
        assert_eq!(snap.tasks[0].seed_retry, None);
        assert!(snap.tasks[0].torrent.as_ref().is_none_or(|t| !t.seeding));
        assert_eq!(
            trashed(&setup),
            [show.join("notes.zip"), show.join("s01.part1.rar"), show.join("s01.part2.rar")],
            "permanent: {permanent}"
        );
        shut_down(client, host).await;
        seeder.shutdown().await;
    }
}

/// With torrents off at the next start (no session at all), a finished torrent's kept archives
/// go to the Trash too, unless one changed meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn archives_go_at_a_start_without_bittorrent() {
    use haul_ipc::UnpackState;

    let setup = Setup::new();
    let Seeding { client, host, seeder, _tracker, .. } = unpacked_while_seeding(&setup).await;
    let show = setup.downloads().join("Show");
    shut_down(client, host).await;
    std::fs::write(show.join("s01.part2.rar"), b"changed while Haul was closed").unwrap();

    let mut off = setup.config(3);
    off.torrents = None;
    let (mut client, host) = setup.start_with(off);
    let snap = wait(&mut client, |s| {
        matches!(
            s.tasks.first().and_then(|t| t.unpack.as_ref()).map(|u| &u.state),
            Some(UnpackState::Done { seeding: false, trash_later: false, .. })
        )
    })
    .await;
    assert!(
        eventually(Duration::from_secs(10), || trashed(&setup).len() == 1).await,
        "{:?}",
        trashed(&setup)
    );
    assert_eq!(trashed(&setup), [show.join("notes.zip")], "the changed set stays");
    let Some(UnpackState::Done { trashed: all, .. }) = snap.tasks[0].unpack.as_ref().map(|u| &u.state) else {
        unreachable!()
    };
    assert!(!all);
    shut_down(client, host).await;
    seeder.shutdown().await;
}

/// Removed with its files, a seeding torrent's archives are deleted with them, never trashed;
/// removed without them, its seeding ends and the archives go to the Trash.
#[tokio::test(flavor = "multi_thread")]
async fn removing_a_seeding_torrent() {
    let setup = Setup::new();
    let Seeding { mut client, host, seeder, _tracker, task } = unpacked_while_seeding(&setup).await;
    let show = setup.downloads().join("Show");
    client.send(Command::Remove { id: task.id, delete_file: true }).unwrap();
    wait(&mut client, |s| s.tasks.is_empty()).await;
    assert!(eventually(Duration::from_secs(10), || !show.join("notes.zip").exists()).await);
    assert_eq!(trashed(&setup), Vec::<std::path::PathBuf>::new());
    shut_down(client, host).await;
    seeder.shutdown().await;

    let setup = Setup::new();
    let Seeding { mut client, host, seeder, _tracker, task } = unpacked_while_seeding(&setup).await;
    let show = setup.downloads().join("Show");
    client.send(Command::Remove { id: task.id, delete_file: false }).unwrap();
    wait(&mut client, |s| s.tasks.is_empty()).await;
    assert!(eventually(Duration::from_secs(10), || trashed(&setup).len() == 3).await);
    assert!(show.join("cover.jpg").exists());
    shut_down(client, host).await;
    seeder.shutdown().await;
}

fn magnet_of(bytes: &[u8], dir: &Path) -> String {
    Torrents::new(TorrentConfig::isolated(dir)).save_file(bytes).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn magnet_appears_as_a_torrent_task() {
    let setup = Setup::new();
    let (mut client, host) = setup.start_with(config(&setup, None));
    let hash = "a621779b5e3d486e127c3efbca9b6f8d135f52e5";
    add(&client, format!("magnet:?xt=urn:btih:{hash}&dn=Some%20Album"), true);
    // The same torrent under another name or with trackers is the same task.
    add(&client, format!("magnet:?xt=urn:btih:{}&tr=udp://x:1", hash.to_uppercase()), true);
    add(&client, "https://example.com/files/b.torrent".into(), true);

    let snap = wait(&mut client, |s| s.tasks.len() == 2).await;
    let task = &snap.tasks[0];
    assert_eq!(task.kind, Kind::Torrent);
    assert_eq!(task.state, State::Paused);
    assert_eq!(task.name.as_deref(), Some("Some Album"));
    assert_eq!(snap.tasks[1].kind, Kind::Torrent);

    // A broken .torrent file shows up as a failed task rather than vanishing.
    let request =
        AddRequest { url: "bad.torrent".into(), torrent: Some(b"nope".to_vec()), ..AddRequest::default() };
    client.send(Command::Add(request)).unwrap();
    let snap = wait(&mut client, |s| s.tasks.len() == 3).await;
    assert!(
        matches!(&snap.tasks[2].state, State::Failed(msg)
            if msg.id == "download-torrent-failed" && msg.arg("error").is_some_and(|e| e.contains(".torrent"))),
        "{:?}",
        snap.tasks[2]
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!setup.dir.path().join("torrents").join("session").exists(), "no session until one starts");
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn torrent_file_downloads_seeds_and_sorts() {
    let setup = Setup::new();
    let tracker = Tracker::start().await.unwrap();
    let (seeder, bytes) = seeder(setup.dir.path(), &tracker).await;
    let (mut client, host) = setup.start_with(config(&setup, Some(&tracker)));
    let settings = HostSettings { categorise: true, ..client.latest().totals.settings };
    assert_eq!(settings.seed_ratio, Some(1.0));
    client.send(Command::Configure(settings)).unwrap();
    let request =
        AddRequest { url: "data.iso.torrent".into(), torrent: Some(bytes), ..AddRequest::default() };
    client.send(Command::Add(request)).unwrap();

    // Nobody downloads from us, so it seeds until paused.
    let snap = wait(&mut client, |s| {
        s.tasks
            .first()
            .is_some_and(|t| t.state == State::Done && t.torrent.as_ref().is_some_and(|t| t.seeding))
    })
    .await;
    let task = &snap.tasks[0];
    assert!(task.url.starts_with("magnet:?xt=urn:btih:"), "{}", task.url);
    assert_eq!((task.kind.clone(), task.size, task.done), (Kind::Torrent, Some(SIZE as u64), SIZE as u64));
    assert_eq!(task.name.as_deref(), Some("data.iso"));
    let stats = task.torrent.as_ref().unwrap();
    assert_eq!(stats.files.len(), 1);
    assert_eq!(stats.files[0].done, SIZE as u64);

    client.send(Command::Pause(task.id)).unwrap();
    let sorted = setup.downloads().join("Programs").join("data.iso");
    let snap = wait(&mut client, |s| s.tasks[0].path.as_deref() == Some(sorted.as_path())).await;
    assert!(!snap.tasks[0].torrent.as_ref().unwrap().seeding);
    assert_eq!(snap.totals.up, Rate(0));
    assert!(std::fs::read(&sorted).unwrap() == data(), "content differs");

    client.send(Command::Remove { id: task.id, delete_file: true }).unwrap();
    wait(&mut client, |s| s.tasks.is_empty()).await;
    assert!(eventually(Duration::from_secs(10), || !sorted.exists()).await);
    shut_down(client, host).await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn torrent_pauses_resumes_and_survives_restart() {
    let setup = Setup::new();
    let tracker = Tracker::start().await.unwrap();
    let (seeder, bytes) = seeder(setup.dir.path(), &tracker).await;
    let magnet = magnet_of(&bytes, &setup.dir.path().join("scratch"));
    let (mut client, host) = setup.start_with(config(&setup, Some(&tracker)));
    client.send(Command::SetLimit(Some(Rate(256 << 10)))).unwrap();
    add(&client, magnet.clone(), false);

    let snap =
        wait(&mut client, |s| s.tasks.first().is_some_and(|t| t.done > 0 && t.state == State::Running)).await;
    let id = snap.tasks[0].id;
    assert_eq!(snap.tasks[0].protocol.as_deref(), Some("BitTorrent"));
    client.send(Command::Pause(id)).unwrap();
    wait(&mut client, |s| s.tasks[0].state == State::Paused).await;
    client.send(Command::Resume(id)).unwrap();
    let snap = wait(&mut client, |s| s.tasks[0].state == State::Running && s.tasks[0].done > 0).await;
    assert!(snap.tasks[0].done < SIZE as u64, "the limit holds it back");
    shut_down(client, host).await;

    // Restarted: the task is still there and finishes from the saved state.
    let (mut client, host) = setup.start_with(config(&setup, Some(&tracker)));
    let snap = wait(&mut client, |s| s.tasks.len() == 1).await;
    assert_eq!((snap.tasks[0].kind.clone(), snap.tasks[0].url.as_str()), (Kind::Torrent, magnet.as_str()));
    client.send(Command::SetLimit(None)).unwrap();
    let snap = wait(&mut client, |s| s.tasks[0].state == State::Done).await;
    let path = setup.downloads().join("data.iso");
    assert_eq!(snap.tasks[0].path.as_deref(), Some(path.as_path()));
    assert!(std::fs::read(&path).unwrap() == data(), "content differs");
    shut_down(client, host).await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_plays_from_its_stream_url() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let setup = Setup::new();
    let tracker = Tracker::start().await.unwrap();
    let (seeder, bytes) = seeder(setup.dir.path(), &tracker).await;
    let (mut client, host) = setup.start_with(config(&setup, Some(&tracker)));
    let request =
        AddRequest { url: "data.iso.torrent".into(), torrent: Some(bytes), ..AddRequest::default() };
    client.send(Command::Add(request)).unwrap();
    let snap = wait(&mut client, |s| {
        s.tasks.first().is_some_and(|t| t.torrent.as_ref().is_some_and(|t| !t.files.is_empty()))
    })
    .await;
    let id = snap.tasks[0].id;
    client.send(Command::Stream(id)).unwrap();
    let snap = wait(&mut client, |s| s.tasks[0].stream_url.is_some()).await;
    let url = snap.tasks[0].stream_url.clone().unwrap();

    // A ranged read in the middle, as a player seeking would make.
    let (addr, path) = url.strip_prefix("http://").unwrap().split_once('/').unwrap();
    let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (a, b) = (SIZE / 2, SIZE / 2 + 99_999);
    let req = format!("GET /{path} HTTP/1.1\r\nHost: x\r\nRange: bytes={a}-{b}\r\nConnection: close\r\n\r\n");
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut all = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), sock.read_to_end(&mut all)).await.unwrap().unwrap();
    let split = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let head = String::from_utf8_lossy(&all[..split]);
    assert!(head.starts_with("HTTP/1.1 206") && head.contains(&format!("bytes {a}-{b}/{SIZE}")), "{head}");
    assert!(all[split..] == data()[a..=b], "streamed bytes differ");
    shut_down(client, host).await;
    seeder.shutdown().await;
}
