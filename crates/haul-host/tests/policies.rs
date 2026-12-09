//! Limits, pacing, "pause until", sleep and keep-awake, queue order and settings.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use common::*;
use haul_ipc::{Command, HostSettings, State, Until};
use haul_platform::{Metered, PowerSource};
use haul_testkit::{Load, QuirkServer, Quirks};
use haul_types::Rate;

#[tokio::test(flavor = "multi_thread")]
async fn set_limit_caps_total_rate() {
    let load = Load::watch();
    let srv = QuirkServer::start(6 * MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    client.send(Command::SetLimit(Some(Rate(2_000_000)))).unwrap();
    wait(&mut client, |s| s.totals.limit == Some(Rate(2_000_000))).await;
    add(&client, url(&srv, "a.bin"), false);
    add(&client, url(&srv, "b.bin"), false);

    // Timed from the first byte: the probe and TLS setup aren't transfer time.
    let first = wait(&mut client, |s| s.tasks.iter().any(|t| t.done > 0)).await;
    let (started, from) = (Instant::now(), first.tasks.iter().map(|t| t.done).sum::<u64>());
    wait(&mut client, |s| all_done(s, 2)).await;
    #[expect(clippy::cast_precision_loss)]
    let rate = (12 * MIB - from) as f64 / started.elapsed().as_secs_f64();
    // The cap is strict; the floor allows for fsync and scheduling, and for the load.
    assert!(rate <= 2e6 * 1.15, "over the limit: {rate:.0} B/s");
    let floor = load.floor(2e6 * 0.6);
    assert!(
        rate >= floor,
        "far under the limit: {rate:.0} B/s (floor {floor:.0} at {:.1}× load)",
        load.stretch()
    );
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn finish_by_paces_to_the_deadline() {
    let load = Load::watch();
    // Pace a source faster than the requested rate, but slow enough to report its size before
    // the entire loopback response arrives. Unknown-size transfers intentionally run uncapped.
    let srv = QuirkServer::start(24 * MIB, Quirks { conn_rate: Some(16 * MIB), ..Quirks::default() })
        .await
        .unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    add(&client, url(&srv, "a.bin"), true);
    let id = wait(&mut client, |s| s.tasks.len() == 1).await.tasks[0].id;
    let deadline = unix_now() + 7;
    client.send(Command::FinishBy(Some(deadline))).unwrap();
    wait(&mut client, |s| s.totals.finish_by == Some(deadline)).await;
    // The user need not resume in the same scheduler tick that set the deadline.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(client.latest().totals.finish_by, Some(deadline));
    let in_time = (UNIX_EPOCH + Duration::from_secs(deadline)).duration_since(SystemTime::now()).unwrap();
    let started = Instant::now();
    client.send(Command::Resume(id)).unwrap();

    let snap = wait(&mut client, |s| {
        let t = &s.tasks[0];
        eprintln!("DIAG {:?} done {} size {:?} rate {} conns {}", started.elapsed(), t.done, t.size, t.rate.0, t.connections);
        s.totals.finish_by.is_none()
    })
    .await;
    let took = started.elapsed();
    eprintln!("DIAG took {took:?} with {in_time:?} left");
    assert!(all_done(&snap, 1), "cleared once done");
    // By the deadline on a quiet machine; a busy one stretches it by its load.
    let allowed = load.allow(in_time);
    assert!(took <= allowed, "finished in time: took {took:?}, allowed {allowed:?}");
    assert!(took >= in_time / 2, "paced: took {took:?} with {in_time:?} left");
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_until_time_then_resumes() {
    let srv = QuirkServer::start(4 * MIB, Quirks { conn_rate: Some(1_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    add(&client, url(&srv, "a.bin"), false);
    add(&client, url(&srv, "b.bin"), true);
    wait(&mut client, |s| s.tasks.first().is_some_and(running)).await;

    let at = unix_now() + 2;
    client.send(Command::PauseUntil(Until::Time(at))).unwrap();
    let paused = wait(&mut client, |s| s.totals.paused_until.is_some() && s.totals.active == 0).await;
    assert_eq!(paused.totals.paused_until, Some(Until::Time(at)));
    assert!(paused.tasks.iter().all(|t| t.state == State::Paused));

    let resumed = wait(&mut client, |s| s.totals.paused_until.is_none()).await;
    assert!(unix_now() >= at);
    assert_ne!(resumed.tasks[0].state, State::Paused, "resumed what it paused");
    assert_eq!(resumed.tasks[1].state, State::Paused, "left the user's own pause alone");
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_until_ac_power_waits_for_it() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    *setup.system.power.lock().unwrap() = PowerSource::Battery;
    let (mut client, host) = setup.start(3);
    client.send(Command::PauseUntil(Until::AcPower)).unwrap();
    add(&client, url(&srv, "a.bin"), false);
    wait(&mut client, |s| s.tasks.len() == 1 && s.tasks[0].state == State::Paused).await;

    // Unknown never counts as met.
    *setup.system.power.lock().unwrap() = PowerSource::Unknown;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let snap = client.latest();
    assert_eq!(snap.tasks[0].state, State::Paused);
    assert_eq!(snap.totals.paused_until, Some(Until::AcPower));

    *setup.system.power.lock().unwrap() = PowerSource::Ac;
    wait(&mut client, |s| s.totals.paused_until.is_none() && all_done(s, 1)).await;
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_all_ends_pause_until() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    *setup.system.metered.lock().unwrap() = Metered::Yes;
    let (mut client, host) = setup.start(3);
    add(&client, url(&srv, "a.bin"), true);
    client.send(Command::PauseUntil(Until::Unmetered)).unwrap();
    wait(&mut client, |s| s.totals.paused_until == Some(Until::Unmetered)).await;
    client.send(Command::ResumeAll).unwrap();
    wait(&mut client, |s| s.totals.paused_until.is_none() && all_done(s, 1)).await;
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_until_restart_survives_then_resumes() {
    let srv = QuirkServer::start(2 * MIB, Quirks { conn_rate: Some(1_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    add(&client, url(&srv, "a.bin"), false);
    client.send(Command::PauseUntil(Until::Restart)).unwrap();
    wait(&mut client, |s| s.totals.paused_until == Some(Until::Restart) && s.totals.active == 0).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(client.latest().tasks[0].state, State::Paused);
    shut_down(client, host).await;

    let (mut client, host) = setup.start(3);
    let snap = wait(&mut client, |s| s.tasks.len() == 1).await;
    assert_eq!(snap.totals.paused_until, None);
    wait(&mut client, |s| all_done(s, 1)).await;
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_until_is_persisted() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    *setup.system.power.lock().unwrap() = PowerSource::Battery;
    let (mut client, host) = setup.start(3);
    add(&client, url(&srv, "a.bin"), false);
    wait(&mut client, |s| all_done(s, 1)).await;
    add(&client, url(&srv, "b.bin"), true);
    client.send(Command::PauseUntil(Until::AcPower)).unwrap();
    wait(&mut client, |s| s.totals.paused_until.is_some()).await;
    shut_down(client, host).await;

    let (mut client, host) = setup.start(3);
    let snap = wait(&mut client, |s| s.tasks.len() == 2).await;
    assert_eq!(snap.totals.paused_until, Some(Until::AcPower));
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sleeps_once_the_queue_drains() {
    let srv = QuirkServer::start(2 * MIB, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    client.send(Command::SleepWhenDone(true)).unwrap();
    add(&client, url(&srv, "a.bin"), false);
    wait(&mut client, |s| s.totals.sleep_when_done && s.tasks.first().is_some_and(running)).await;
    assert_eq!(setup.system.sleeps.load(Ordering::SeqCst), 0, "not while downloading");

    wait(&mut client, |s| all_done(s, 1)).await;
    let snap = wait(&mut client, |s| !s.totals.sleep_when_done).await;
    assert!(all_done(&snap, 1));
    assert!(eventually(Duration::from_secs(30), || setup.system.sleeps.load(Ordering::SeqCst) == 1).await);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(setup.system.sleeps.load(Ordering::SeqCst), 1, "only once");
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_sleep_when_done_where_the_computer_cant_sleep() {
    let setup = Setup::new();
    setup.system.sleep_forbidden.store(true, Ordering::SeqCst);
    let (mut client, host) = setup.start(3);
    let snap = wait(&mut client, |s| s.totals.sleep_unavailable).await;
    assert!(!snap.totals.sleep_when_done);
    client.send(Command::SleepWhenDone(true)).unwrap();
    // Commands are handled in order: once the deadline shows, the sleep request was handled.
    client.send(Command::FinishBy(Some(4_000_000_000))).unwrap();
    let snap = wait(&mut client, |s| s.totals.finish_by.is_some()).await;
    assert!(!snap.totals.sleep_when_done, "refused, not kept for later");
    assert_eq!(setup.system.sleeps.load(Ordering::SeqCst), 0);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_sleep_if_work_arrives_in_the_grace_period() {
    let srv = QuirkServer::start(4 * MIB, Quirks { conn_rate: Some(1_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let setup = Setup::new();
    let mut config = setup.config(3);
    config.sleep_grace = Duration::from_secs(1);
    let (mut client, host) = setup.start_with(config);
    client.send(Command::SleepWhenDone(true)).unwrap();
    wait(&mut client, |s| s.totals.sleep_when_done).await;
    add(&client, url(&srv, "a.bin"), false);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(setup.system.sleeps.load(Ordering::SeqCst), 0);
    assert!(client.latest().totals.sleep_when_done);
    client.send(Command::SleepWhenDone(false)).unwrap();
    wait(&mut client, |s| all_done(s, 1)).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(setup.system.sleeps.load(Ordering::SeqCst), 0);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn keeps_awake_only_while_downloading() {
    let srv = QuirkServer::start(2 * MIB, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    let awake = || setup.system.awake.load(Ordering::SeqCst);
    assert_eq!(awake(), 0);
    add(&client, url(&srv, "a.bin"), false);
    wait(&mut client, |s| s.tasks.first().is_some_and(running)).await;
    assert!(eventually(Duration::from_secs(30), || awake() == 1).await, "held while downloading");
    wait(&mut client, |s| all_done(s, 1)).await;
    assert!(eventually(Duration::from_secs(30), || awake() == 0).await, "released when idle");

    let off = HostSettings { keep_awake: false, ..client.latest().totals.settings };
    client.send(Command::Configure(off)).unwrap();
    add(&client, url(&srv, "b.bin"), false);
    wait(&mut client, |s| all_done(s, 2)).await;
    assert_eq!(setup.system.awake_taken.load(Ordering::SeqCst), 1, "not taken when turned off");
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn move_sets_start_order_and_persists() {
    let srv =
        QuirkServer::start(MIB, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() }).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(1);
    for name in ["a.bin", "b.bin", "c.bin"] {
        add(&client, url(&srv, name), false);
    }
    let snap = wait(&mut client, |s| s.tasks.len() == 3 && running(&s.tasks[0])).await;
    let ids: Vec<_> = snap.tasks.iter().map(|t| t.id).collect();
    client.send(Command::Move { id: ids[2], index: 0 }).unwrap();
    // The task moved below gives way, keeping its progress.
    let moved = wait(&mut client, |s| {
        s.tasks[0].id == ids[2] && running(&s.tasks[0]) && s.tasks[1].state == State::Queued
    })
    .await;
    assert_eq!(moved.tasks.iter().map(|t| t.id).collect::<Vec<_>>(), [ids[2], ids[0], ids[1]]);

    let mut order = Vec::new();
    until(
        &mut client,
        |s| all_done(s, 3),
        |s| {
            for t in s.tasks.iter().filter(|t| running(t)) {
                if !order.contains(&t.id) {
                    order.push(t.id);
                }
            }
        },
    )
    .await;
    assert_eq!(order.last(), Some(&ids[1]), "c started before b: {order:?}");
    shut_down(client, host).await;

    let (mut client, host) = setup.start(1);
    let snap = wait(&mut client, |s| s.tasks.len() == 3).await;
    assert_eq!(snap.tasks.iter().map(|t| t.id).collect::<Vec<_>>(), [ids[2], ids[0], ids[1]]);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn configure_applies_live_and_persists() {
    let srv = QuirkServer::start(4 * MIB, Quirks { conn_rate: Some(1_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(1);
    let defaults = wait(&mut client, |s| s.totals.settings.max_active == 1).await.totals.settings;
    assert_eq!(defaults.max_active, 1);
    assert_eq!(defaults.download_dir, setup.downloads(), "a fresh install says where files go");
    for name in ["a.bin", "b.bin", "c.bin"] {
        add(&client, url(&srv, name), false);
    }
    wait(&mut client, |s| s.totals.active == 1 && s.totals.queued == 2).await;

    let wide = HostSettings { max_active: 3, ..defaults.clone() };
    client.send(Command::Configure(wide.clone())).unwrap();
    let snap = wait(&mut client, |s| s.totals.active == 3).await;
    assert_eq!(snap.totals.settings, wide);

    let narrow = HostSettings { max_active: 1, ..wide };
    client.send(Command::Configure(narrow.clone())).unwrap();
    let snap = wait(&mut client, |s| s.totals.active == 1 && s.totals.queued == 2).await;
    assert!(running(&snap.tasks[0]), "the first in the queue keeps going");
    client.send(Command::PauseAll).unwrap();
    wait(&mut client, |s| s.totals.active == 0).await;
    shut_down(client, host).await;

    let (mut client, host) = setup.start(3);
    let snap = wait(&mut client, |s| s.tasks.len() == 3).await;
    assert_eq!(snap.totals.settings, narrow, "persisted settings win over the config");
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn download_dir_and_categories() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    let elsewhere = setup.dir.path().join("elsewhere");
    let settings =
        HostSettings { download_dir: elsewhere.clone(), categorise: true, ..client.latest().totals.settings };
    client.send(Command::Configure(settings)).unwrap();
    add(&client, url(&srv, "disc.iso"), false);
    add(&client, url(&srv, "data.bin"), false);

    let snap = wait(&mut client, |s| all_done(s, 2)).await;
    let iso = elsewhere.join("Programs/disc.iso");
    assert_eq!(snap.tasks[0].path.as_deref(), Some(iso.as_path()));
    assert_eq!(snap.tasks[1].path.as_deref(), Some(elsewhere.join("Other/data.bin").as_path()));
    assert_pattern(&iso, MIB);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn same_name_gets_its_own_file() {
    let srv = QuirkServer::start(4 * MIB, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    add(&client, url(&srv, "one/a.bin"), false);
    add(&client, url(&srv, "two/a.bin"), false);

    let snap = wait(&mut client, |s| all_done(s, 2)).await;
    let mut names: Vec<_> = snap.tasks.iter().map(|t| t.name.clone().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["a (1).bin", "a.bin"]);
    for t in &snap.tasks {
        assert_pattern(t.path.as_deref().unwrap(), 4 * MIB);
    }
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn views_carry_rates_protocol_and_times() {
    let srv = QuirkServer::start(8 * MIB, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let setup = Setup::new();
    setup.store().set_link_capacity(haul_store::NETWORK, Rate(50_000_000)).unwrap();
    let (mut client, host) = setup.start(3);
    wait(&mut client, |s| s.totals.link_capacity == Some(Rate(50_000_000))).await;
    add(&client, url(&srv, "a.bin"), false);

    let snap =
        wait(&mut client, |s| s.tasks.first().is_some_and(|t| t.lanes.iter().any(|l| l.rate.0 > 0))).await;
    assert_eq!(snap.tasks[0].protocol.as_deref(), Some("HTTP/1.1"));
    assert_eq!(snap.tasks[0].finished_at, None);
    let before = unix_now();
    let snap = wait(&mut client, |s| all_done(s, 1)).await;
    assert!(snap.tasks[0].finished_at.is_some_and(|t| t >= before && t <= unix_now()));
    shut_down(client, host).await;
}
