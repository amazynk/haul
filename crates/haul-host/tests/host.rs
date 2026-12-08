#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::time::Duration;

use common::*;
use haul_engine::part_path;
use haul_ipc::{Command, Snapshot, State};
use haul_testkit::{QuirkServer, Quirks};

#[tokio::test(flavor = "multi_thread")]
async fn downloads_to_done() {
    let srv = QuirkServer::start(4 * MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    add(&client, url(&srv, "a.bin"), false);

    // Safety checks and the library hash finish independently and each publishes a snapshot.
    let snap = wait(&mut client, |s| {
        all_done(s, 1) && s.tasks[0].safety.is_some() && s.tasks[0].origin.sha256.is_some()
    })
    .await;
    let task = &snap.tasks[0];
    let path = setup.downloads().join("a.bin");
    assert_eq!(task.path.as_deref(), Some(path.as_path()));
    assert_eq!(task.name.as_deref(), Some("a.bin"));
    assert_eq!((task.size, task.done), (Some(4 * MIB), 4 * MIB));
    assert_eq!(snap.totals.active, 0);
    assert_pattern(&path, 4 * MIB);

    // Idle: nothing more is published.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!client.has_changed());
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn same_link_is_added_once() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    let link = url(&srv, "a.bin");
    add(&client, link.clone(), false);
    add(&client, format!(" {link}#again"), false);
    wait(&mut client, |s| all_done(s, 1)).await;
    add(&client, link, false);
    add(&client, url(&srv, "b.bin"), false);

    let snap = wait(&mut client, |s| all_done(s, 2)).await;
    let names: Vec<_> = snap.tasks.iter().map(|t| t.name.as_deref()).collect();
    assert_eq!(names, [Some("a.bin"), Some("b.bin")]);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn runs_at_most_max_active() {
    let srv =
        QuirkServer::start(MIB, Quirks { conn_rate: Some(4_000_000), ..Quirks::default() }).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(2);
    for name in ["a.bin", "b.bin", "c.bin", "d.bin"] {
        add(&client, url(&srv, name), false);
    }

    let mut peak = 0;
    let mut first_finished = None;
    let snap = until(
        &mut client,
        |s| all_done(s, 4),
        |s| {
            let active = s.tasks.iter().filter(|t| running(t)).count();
            assert!(active <= 2, "{active} running");
            assert_eq!(s.totals.active as usize, active);
            peak = peak.max(active);
            if first_finished.is_none() {
                first_finished = s.tasks.iter().position(|t| t.state == State::Done);
            }
        },
    )
    .await;
    assert_eq!(peak, 2);
    // Queue order: one of the first two finishes first.
    assert!(first_finished.is_some_and(|i| i < 2), "{first_finished:?}");
    for t in &snap.tasks {
        assert_pattern(t.path.as_deref().unwrap(), MIB);
    }
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_then_resume_completes() {
    let srv = QuirkServer::start(8 * MIB, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    add(&client, url(&srv, "a.bin"), false);

    let snap = wait(&mut client, |s| s.tasks.first().is_some_and(|t| t.done >= 2 * MIB)).await;
    let id = snap.tasks[0].id;
    client.send(Command::Pause(id)).unwrap();
    let paused = wait(&mut client, |s| s.tasks[0].state == State::Paused && s.totals.active == 0).await;
    let path = setup.downloads().join("a.bin");
    assert!(part_path(&path).exists());
    assert!(paused.tasks[0].done >= 2 * MIB && paused.tasks[0].done < 8 * MIB);
    assert_eq!(paused.tasks[0].lanes, []);

    client.send(Command::Resume(id)).unwrap();
    wait(&mut client, |s| all_done(s, 1)).await;
    assert_pattern(&path, 8 * MIB);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_saved_while_a_download_is_paused_survives_completion() {
    let srv = QuirkServer::start(8 * MIB, Quirks { conn_rate: Some(1_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(1);
    add(&client, url(&srv, "shared.bin"), false);
    let snap = wait(&mut client, |s| s.tasks.first().is_some_and(|t| t.done >= MIB)).await;
    let id = snap.tasks[0].id;
    client.send(Command::Pause(id)).unwrap();
    wait(&mut client, |s| s.tasks[0].state == State::Paused && s.totals.active == 0).await;
    let path = setup.downloads().join("shared.bin");
    std::fs::write(&path, b"saved by the user").unwrap();
    client.send(Command::Resume(id)).unwrap();
    let snap = wait(&mut client, |s| all_done(s, 1)).await;
    assert!(std::fs::read(&path).unwrap() == b"saved by the user");
    let saved = setup.downloads().join("shared (1).bin");
    assert_eq!(snap.tasks[0].path.as_deref(), Some(saved.as_path()));
    assert_pattern(&saved, 8 * MIB);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn remove_deletes_files() {
    let fast = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let slow = QuirkServer::start(8 * MIB, Quirks { conn_rate: Some(1_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    add(&client, url(&fast, "done.bin"), false);
    add(&client, url(&slow, "partial.bin"), false);

    // Once the finished one has been checked, nothing else touches its file.
    let snap = wait(&mut client, |s| {
        s.tasks.len() == 2
            && s.tasks[0].state == State::Done
            && s.tasks[0].safety.is_some()
            && s.tasks[1].state == State::Running
    })
    .await;
    let done = setup.downloads().join("done.bin");
    let partial = setup.downloads().join("partial.bin");
    assert!(done.exists() && part_path(&partial).exists());
    std::fs::write(&partial, b"someone else's final file").unwrap();
    std::fs::write(part_path(&done), b"a later transfer").unwrap();

    for t in &snap.tasks {
        client.send(Command::Remove { id: t.id, delete_file: true }).unwrap();
    }
    wait(&mut client, |s| s.tasks.is_empty()).await;
    // The running one is deleted once its download has stopped.
    let gone = async {
        while part_path(&partial).exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_mins(1), gone).await.unwrap();
    let len = std::fs::metadata(&done).map(|m| m.len());
    assert!(
        !done.exists(),
        "still there, {len:?} bytes; deleting it now gives {:?}",
        std::fs::remove_file(&done)
    );
    assert_eq!(std::fs::read(&partial).unwrap(), b"someone else's final file");
    assert_eq!(std::fs::read(part_path(&done)).unwrap(), b"a later transfer");
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_restores_the_queue() {
    let srv = QuirkServer::start(4 * MIB, Quirks { conn_rate: Some(1_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(1);
    add(&client, url(&srv, "a.bin"), false);
    add(&client, url(&srv, "b.bin"), false);
    add(&client, url(&srv, "c.bin"), true);
    let before = wait(&mut client, |s| s.tasks.first().is_some_and(|t| t.done >= MIB)).await;
    let shown = client.latest().tasks[0].done;
    shut_down(client, host).await;

    let (mut client, host) = setup.start(1);
    let after = wait(&mut client, |s| s.tasks.len() == 3).await;
    let ids = |s: &Snapshot| s.tasks.iter().map(|t| t.id).collect::<Vec<_>>();
    assert_eq!(ids(&after), ids(&before));
    assert!(running(&after.tasks[0]), "{:?}", after.tasks[0].state);
    // Stopping flushes buffered bytes: nothing shown is lost.
    assert!(after.tasks[0].done >= shown, "kept {} of {shown}", after.tasks[0].done);
    assert_eq!(after.tasks[1].state, State::Queued);
    assert_eq!(after.tasks[2].state, State::Paused);
    assert_eq!(after.tasks[0].name.as_deref(), Some("a.bin"));

    client.send(Command::PauseAll).unwrap();
    wait(&mut client, |s| s.tasks.iter().all(|t| t.state == State::Paused)).await;
    client.send(Command::ResumeAll).unwrap();
    let snap = wait(&mut client, |s| all_done(s, 3)).await;
    for t in &snap.tasks {
        assert_pattern(t.path.as_deref().unwrap(), 4 * MIB);
    }
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_download_folder_is_created() {
    let setup = Setup::new();
    assert!(!setup.downloads().exists());
    let (client, host) = setup.start(3);
    assert!(eventually(Duration::from_mins(1), || setup.downloads().is_dir()).await);
    shut_down(client, host).await;
}
