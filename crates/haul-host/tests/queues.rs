//! Queue order, priority, named queues, weighted shares and per-task limits.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::time::{Duration, Instant};

use common::*;
use haul_ipc::{
    AddRequest, Bottleneck, Command, HostSettings, Position, Priority, PriorityMode, QueueConfig, Snapshot,
    State, TaskView,
};
use haul_testkit::{Load, QuirkServer, Quirks};
use haul_types::{Rate, TaskId};

fn slow(rate: u64) -> Quirks {
    Quirks { conn_rate: Some(rate), ..Quirks::default() }
}

fn task(s: &Snapshot, id: TaskId) -> &TaskView {
    s.tasks.iter().find(|t| t.id == id).unwrap()
}

async fn settings(client: &mut haul_ipc::Client) -> HostSettings {
    wait(client, |s| s.totals.settings.max_active > 0).await.totals.settings
}

#[tokio::test(flavor = "multi_thread")]
async fn moving_to_the_top_takes_the_slot_within_a_second() {
    let load = Load::watch();
    let srv = QuirkServer::start(16 * MIB, slow(500_000)).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(1);
    add(&client, url(&srv, "a.bin"), false);
    add(&client, url(&srv, "b.bin"), false);
    let snap = wait(&mut client, |s| s.tasks.len() == 2 && s.tasks[0].done > 0).await;
    let (a, b) = (snap.tasks[0].id, snap.tasks[1].id);

    let moved = Instant::now();
    client.send(Command::Reorder { ids: vec![b], to: Position::Top }).unwrap();
    let snap = wait(&mut client, |s| task(s, b).connections > 0 && task(s, a).state == State::Queued).await;
    // Within a second on a quiet machine; a busy one stretches it by its load.
    let took = moved.elapsed();
    assert!(took < load.allow(Duration::from_secs(1)), "took {took:?} at {:.1}× load", load.stretch());
    assert_eq!(snap.tasks[0].id, b);
    assert!(task(&snap, a).done > 0, "progress is kept");

    client.send(Command::Reorder { ids: vec![b], to: Position::After(a) }).unwrap();
    wait(&mut client, |s| s.tasks[0].id == a && running(&s.tasks[0]) && task(s, b).state == State::Queued)
        .await;
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn priority_comes_before_order() {
    let srv = QuirkServer::start(8 * MIB, slow(500_000)).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(1);
    for name in ["a.bin", "b.bin", "c.bin"] {
        add(&client, url(&srv, name), false);
    }
    let snap = wait(&mut client, |s| s.tasks.len() == 3 && running(&s.tasks[0])).await;
    let ids: Vec<_> = snap.tasks.iter().map(|t| t.id).collect();
    client.send(Command::SetPriority { ids: vec![ids[2]], priority: Priority::High }).unwrap();
    let snap =
        wait(&mut client, |s| running(task(s, ids[2])) && task(s, ids[0]).state == State::Queued).await;
    assert_eq!(task(&snap, ids[2]).priority, Priority::High);
    client.send(Command::SetPriority { ids: vec![ids[0]], priority: Priority::Low }).unwrap();
    client.send(Command::SetPriority { ids: vec![ids[2]], priority: Priority::Normal }).unwrap();
    wait(&mut client, |s| running(task(s, ids[1]))).await;
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn named_queues_have_their_own_slots() {
    let srv = QuirkServer::start(8 * MIB, slow(500_000)).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(1);
    let defaults = wait(&mut client, |s| s.totals.settings.max_active == 1).await.totals.settings;
    let overnight = QueueConfig { name: "Overnight".into(), max_active: 1, limit: None };
    client.send(Command::Configure(HostSettings { queues: vec![overnight], ..defaults })).unwrap();
    for (name, queue) in
        [("a.bin", None), ("b.bin", None), ("c.bin", Some("Overnight")), ("d.bin", Some("Overnight"))]
    {
        let request =
            AddRequest { url: url(&srv, name), queue: queue.map(Into::into), ..AddRequest::default() };
        client.send(Command::Add(request)).unwrap();
    }
    let snap = wait(&mut client, |s| s.tasks.len() == 4 && s.totals.active == 2).await;
    let running_names: Vec<_> =
        snap.tasks.iter().filter(|t| running(t)).map(|t| t.display_name().to_owned()).collect();
    assert_eq!(running_names, ["a.bin", "c.bin"]);
    assert_eq!(snap.tasks[2].queue.as_deref(), Some("Overnight"));

    // Moving one into the busy main queue leaves it waiting there.
    client.send(Command::SetQueue { ids: vec![snap.tasks[3].id], queue: None }).unwrap();
    let snap = wait(&mut client, |s| s.tasks[3].queue.is_none()).await;
    assert_eq!(snap.totals.active, 2);
    shut_down(client, host).await;
}

/// The task limit in [`a_task_limit_holds_one_download`], in bytes per second.
const LIMIT: u64 = 1_000_000;
/// Long enough that a one-time lead is a small share of what's measured.
const WINDOW: Duration = Duration::from_secs(12);
/// The most one connection reads before the limiter charges it.
const READ_AHEAD: u64 = 512 << 10;

/// The task's bytes done and connections in a snapshot newer than the call, and when it was seen.
async fn fresh(client: &mut haul_ipc::Client) -> (u64, u32, Instant) {
    client.changed().await.unwrap();
    let t = client.latest().tasks[0].clone();
    (t.done, t.connections, Instant::now())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_limit_holds_one_download() {
    let srv = QuirkServer::start(32 * MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    add(&client, url(&srv, "a.bin"), true);
    let id = wait(&mut client, |s| s.tasks.len() == 1).await.tasks[0].id;
    client.send(Command::SetTaskLimit { id, limit: Some(Rate(LIMIT)) }).unwrap();
    client.send(Command::Resume(id)).unwrap();
    let snap = wait(&mut client, |s| {
        s.tasks[0].diagnosis.as_ref().is_some_and(|d| d.bottleneck == Bottleneck::OurLimit)
    })
    .await;
    assert_eq!(snap.tasks[0].speed_limit, Some(Rate(LIMIT)));
    // The limiter charges a read after it's counted, so `done` runs ahead of what has been paid
    // for by up to one read per connection (hyper reads ~400 KiB at once when the socket has
    // piled up, as it does while a connection waits) plus the bucket's 100 ms burst. That lead
    // is bounded, not a rate: it's allowed once, and the window is long enough that the rate
    // itself is held to 5%. A busy machine only delays the waits, which lowers the rate.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (first, conns_first, started) = fresh(&mut client).await;
    tokio::time::sleep(WINDOW).await;
    let (done, conns, ended) = fresh(&mut client).await;
    let secs = ended.duration_since(started).as_secs_f64();
    let lead = u64::from(conns.max(conns_first)) * READ_AHEAD + LIMIT / 10;
    #[expect(clippy::cast_precision_loss)]
    let (allowed, got) = (LIMIT as f64 * 1.05 * secs + lead as f64, (done - first) as f64);
    assert!(
        got <= allowed,
        "over the task's limit: {got:.0} B in {secs:.1} s ({:.0} B/s), allowed {allowed:.0} B",
        got / secs
    );
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn weighted_priority_shares_by_position() {
    let load = Load::watch();
    let srv = QuirkServer::start(64 * MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    let defaults = settings(&mut client).await;
    client
        .send(Command::Configure(HostSettings { priority_mode: PriorityMode::Weighted, ..defaults }))
        .unwrap();
    client.send(Command::SetLimit(Some(Rate(3_000_000)))).unwrap();
    add(&client, url(&srv, "a.bin"), false);
    add(&client, url(&srv, "b.bin"), false);
    let snap = wait(&mut client, |s| s.tasks.len() == 2 && s.tasks.iter().all(running)).await;
    let (a, b) = (snap.tasks[0].id, snap.tasks[1].id);

    let ratio = |s: &Snapshot, top: TaskId, other: TaskId| {
        #[expect(clippy::cast_precision_loss)]
        let r = task(s, top).rate.0 as f64 / task(s, other).rate.0.max(1) as f64;
        r
    };
    let shared = wait(&mut client, |s| {
        task(s, b).diagnosis.as_ref().is_some_and(|d| d.bottleneck == Bottleneck::Queue)
            && ratio(s, a, b) > 1.4
    })
    .await;
    assert!(ratio(&shared, a, b) > 1.4);

    let moved = Instant::now();
    client.send(Command::Reorder { ids: vec![b], to: Position::Top }).unwrap();
    // The task moved down is held to its share at once; measured rates follow as they average.
    wait(&mut client, |s| task(s, a).diagnosis.as_ref().is_some_and(|d| d.bottleneck == Bottleneck::Queue))
        .await;
    let took = moved.elapsed();
    assert!(
        took < load.allow(Duration::from_secs(2)),
        "shares followed the move in {took:?} at {:.1}× load",
        load.stretch()
    );
    wait(&mut client, |s| ratio(s, b, a) > 1.4).await;
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn undo_restores_a_selection_with_its_checkpoints_options_and_order() {
    let server = QuirkServer::start(8 * MIB, slow(500_000)).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(1);
    for name in ["first.bin", "middle.bin", "last.bin"] {
        add(&client, url(&server, name), false);
    }
    let snapshot = wait(&mut client, |s| s.tasks.len() == 3 && s.tasks[0].done > 0).await;
    let ids: Vec<_> = snapshot.tasks.iter().map(|t| t.id).collect();
    client.send(Command::PauseAll).unwrap();
    client.send(Command::SetTaskLimit { id: ids[0], limit: Some(Rate(900_000)) }).unwrap();
    client.send(Command::SetQueue { ids: vec![ids[0]], queue: Some("Night".into()) }).unwrap();
    let snapshot = wait(&mut client, |s| s.tasks[0].queue.as_deref() == Some("Night")).await;
    let done = snapshot.tasks[0].done;
    let pair = vec![ids[0], ids[2]];
    client.send(Command::Archive(pair.clone())).unwrap();
    assert_eq!(wait(&mut client, |s| s.tasks.len() == 1).await.tasks[0].id, ids[1]);
    shut_down(client, host).await;
    let (mut client, host) = setup.start(1);
    assert_eq!(wait(&mut client, |s| s.tasks.len() == 1).await.tasks[0].id, ids[1]);
    client.send(Command::UndoQueue { expected: Some(haul_ipc::QueueChange::Removed(pair)) }).unwrap();
    let restored = wait(&mut client, |s| s.tasks.len() == 3).await;
    assert_eq!(restored.tasks.iter().map(|t| t.id).collect::<Vec<_>>(), ids);
    assert!(restored.tasks[0].done >= done && done > 0);
    assert_eq!(restored.tasks[0].speed_limit, Some(Rate(900_000)));
    assert_eq!(restored.tasks[0].queue.as_deref(), Some("Night"));
    assert!(restored.tasks.iter().all(|t| t.state == State::Paused));
    client.send(Command::RedoQueue).unwrap();
    assert_eq!(wait(&mut client, |s| s.tasks.len() == 1).await.tasks[0].id, ids[1]);
    client.send(Command::UndoQueue { expected: None }).unwrap();
    wait(&mut client, |s| s.tasks.len() == 3).await;
    client.send(Command::Reorder { ids: vec![ids[2]], to: Position::Top }).unwrap();
    wait(&mut client, |s| s.tasks[0].id == ids[2]).await;
    client.send(Command::UndoQueue { expected: None }).unwrap();
    assert_eq!(wait(&mut client, |s| s.tasks[0].id == ids[0]).await.tasks[2].id, ids[2]);
    shut_down(client, host).await;
}
