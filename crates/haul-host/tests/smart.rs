//! Rules, duplicates, batch adds, host profiles, polite mode, post-download safety and hooks,
//! and scheduled starts with wake-ups (all faked: nothing here touches the real machine).

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::{sync::atomic::Ordering, time::Duration};

use common::*;
use haul_ipc::{
    Actions, AddRequest, Bottleneck, Command, DUPLICATE, DuplicateAction, DuplicateReason, Hook, HookEvent,
    HookOutcome, HostProfile, HostSettings, INFECTED, Match, Polite, Priority, QueueConfig, Rule, Safety,
    ScanResult, Scanner, ScheduledStart, Snapshot, State,
};
use haul_testkit::{QuirkServer, Quirks};
use haul_types::Rate;

async fn configure(client: &mut haul_ipc::Client, change: impl FnOnce(&mut HostSettings)) -> HostSettings {
    // The host's own snapshot, which names its download folder; the one before it doesn't.
    let from_host = |s: &Snapshot| !s.totals.settings.download_dir.as_os_str().is_empty();
    let mut settings = wait(client, from_host).await.totals.settings;
    change(&mut settings);
    client.send(Command::Configure(settings.clone())).unwrap();
    wait(client, |s| s.totals.settings == settings).await;
    settings
}

fn rule(name: &str, when: Match, then: Actions) -> Rule {
    Rule { name: name.into(), enabled: true, when, then }
}

#[tokio::test(flavor = "multi_thread")]
async fn rules_choose_queue_priority_folder_and_pause() {
    let srv = QuirkServer::start(2 * MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    let sorted = setup.dir.path().join("sorted");
    configure(&mut client, |s| {
        s.queues = vec![QueueConfig { name: "Bulk".into(), max_active: 2, limit: None }];
        s.rules = vec![
            rule(
                "bins",
                Match { extensions: vec!["bin".into()], ..Match::default() },
                Actions {
                    queue: Some("Bulk".into()),
                    priority: Some(Priority::High),
                    folder: Some(sorted.clone()),
                    category: Some("Data".into()),
                    start_paused: Some(true),
                    ..Actions::default()
                },
            ),
            // Needs the size, so it applies once the server has answered.
            rule(
                "big",
                Match { min_size: Some(MIB), ..Match::default() },
                Actions { speed_limit: Some(Rate(50_000_000)), ..Actions::default() },
            ),
        ];
    })
    .await;
    add(&client, url(&srv, "a.bin"), false);
    let snap = wait(&mut client, |s| s.tasks.len() == 1).await;
    let t = &snap.tasks[0];
    assert_eq!(t.state, State::Paused, "the rule adds it paused");
    assert_eq!((t.queue.as_deref(), t.priority), (Some("Bulk"), Priority::High));
    assert_eq!(t.rules, ["bins"]);
    client.send(Command::Resume(t.id)).unwrap();
    let snap = wait(&mut client, |s| all_done(s, 1)).await;
    let t = &snap.tasks[0];
    assert_eq!(t.rules, ["bins", "big"]);
    assert_eq!(t.speed_limit, Some(Rate(50_000_000)));
    assert_pattern(&sorted.join("Data/a.bin"), 2 * MIB);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rules_can_move_by_size_once_known() {
    let srv = QuirkServer::start(2 * MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    let big = setup.dir.path().join("big");
    configure(&mut client, |s| {
        let when = Match { min_size: Some(MIB), ..Match::default() };
        s.rules = vec![rule("big", when, Actions { folder: Some(big.clone()), ..Actions::default() })];
    })
    .await;
    add(&client, url(&srv, "a.bin"), false);
    let snap = wait(&mut client, |s| all_done(s, 1)).await;
    assert_eq!(snap.tasks[0].path.as_deref(), Some(big.join("a.bin").as_path()));
    assert_pattern(&big.join("a.bin"), 2 * MIB);
    shut_down(client, host).await;
}

/// Folders can be typed, so they can be relative. None of them may land in the folder Haul was
/// started in: a rule's or a request's folder sits inside the download folder, and the download
/// folder itself is taken from the home folder.
#[tokio::test(flavor = "multi_thread")]
async fn typed_folders_never_follow_the_working_directory() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    let downloads = setup.dir.path().join("dl");
    configure(&mut client, |s| {
        s.download_dir.clone_from(&downloads);
        s.rules = vec![rule(
            "all",
            Match::default(),
            Actions { folder: Some("sorted".into()), ..Actions::default() },
        )];
    })
    .await;
    add(&client, url(&srv, "a.bin"), false);
    let picked = AddRequest { url: url(&srv, "b.bin"), dir: Some("picked".into()), ..AddRequest::default() };
    client.send(Command::Add(picked)).unwrap();
    let snap = wait(&mut client, |s| all_done(s, 2)).await;
    assert_eq!(snap.tasks[0].path.as_deref(), Some(downloads.join("sorted/a.bin").as_path()));
    assert_eq!(snap.tasks[1].path.as_deref(), Some(downloads.join("picked/b.bin").as_path()));
    assert!(!std::path::Path::new("sorted").exists() && !std::path::Path::new("picked").exists());

    let typed = HostSettings { download_dir: "typed".into(), ..snap.totals.settings };
    client.send(Command::Configure(typed)).unwrap();
    let snap = wait(&mut client, |s| s.totals.settings.download_dir != downloads).await;
    let home = std::env::home_dir().unwrap();
    assert_eq!(snap.totals.settings.download_dir, home.join("typed"));
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn duplicates_by_name_and_size_are_skipped_then_allowed() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    add(&client, url(&srv, "one/a.bin"), false);
    wait(&mut client, |s| all_done(s, 1)).await;
    // Same link again: skipped outright.
    add(&client, url(&srv, "one/a.bin?utm_source=feed"), false);
    // Another link to a file with the same name and size: stopped as a duplicate.
    add(&client, url(&srv, "two/a.bin"), false);
    let snap = wait(&mut client, |s| s.tasks.len() == 2 && s.tasks[1].state.failed_with(DUPLICATE)).await;
    let dup = snap.tasks[1].duplicate.clone().unwrap();
    assert_eq!((dup.reason, dup.of), (DuplicateReason::SameNameAndSize, Some(snap.tasks[0].id)));
    assert!(!setup.downloads().join("a (1).bin").exists());

    client.send(Command::AllowDuplicate(snap.tasks[1].id)).unwrap();
    let snap = wait(&mut client, |s| all_done(s, 2)).await;
    assert_pattern(snap.tasks[1].path.as_deref().unwrap(), MIB);
    assert_ne!(snap.tasks[0].path, snap.tasks[1].path);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn duplicates_can_warn_instead() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    configure(&mut client, |s| s.duplicates = DuplicateAction::Warn).await;
    add(&client, url(&srv, "a.bin"), false);
    wait(&mut client, |s| all_done(s, 1)).await;
    add(&client, url(&srv, "a.bin"), false);
    let snap = wait(&mut client, |s| all_done(s, 2)).await;
    assert_eq!(snap.tasks[1].duplicate.as_ref().map(|d| d.reason), Some(DuplicateReason::SameLink));
    assert!(setup.downloads().join("a (1).bin").is_file(), "saved under a new name");
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reviewed_batch_restores_a_deleted_file_in_the_selected_folder() {
    let srv = QuirkServer::start(64 << 10, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    let link = url(&srv, "workbook.pdf");
    add(&client, link.clone(), false);
    // Checked as well as done, so the host has let go of the file.
    let snap = wait(&mut client, |s| all_done(s, 1) && s.tasks[0].safety.is_some()).await;
    std::fs::remove_file(snap.tasks[0].path.as_ref().unwrap()).unwrap();
    let dir = setup.dir.path().join("Workshop");
    configure(&mut client, |s| s.categorise = true).await;
    let req = AddRequest { url: link, dir: Some(dir.clone()), ..AddRequest::default() };
    client.send(Command::AddReviewed(vec![req.clone(), req.clone()])).unwrap();
    let snap = wait(&mut client, |s| all_done(s, 2)).await;
    assert_eq!(snap.tasks[1].path, Some(dir.join("workbook.pdf")));
    assert_pattern(&dir.join("workbook.pdf"), 64 << 10);
    configure(&mut client, |s| s.duplicates = DuplicateAction::Warn).await;
    client.send(Command::AddReviewed(vec![req])).unwrap();
    // A later acknowledged command on the same channel covers processing the second review.
    configure(&mut client, |s| s.max_active = 7).await;
    assert_eq!(client.latest().tasks.len(), 2);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn patterns_and_lists_add_many() {
    let srv = QuirkServer::start(64 << 10, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    let pattern = url(&srv, "f[01-03].bin");
    let request = AddRequest { paused: true, ..AddRequest::default() };
    client.send(Command::AddPattern { pattern, request: request.clone() }).unwrap();
    let list = format!("# mine\n{}\n{} {}\n", url(&srv, "x.bin"), url(&srv, "y.bin"), url(&srv, "f01.bin"));
    client.send(Command::AddList { text: list, request }).unwrap();
    let snap = wait(&mut client, |s| s.tasks.len() == 5).await;
    let names: Vec<_> = snap.tasks.iter().map(|t| t.display_name().to_owned()).collect();
    assert_eq!(names, ["f01.bin", "f02.bin", "f03.bin", "x.bin", "y.bin"]);
    assert!(snap.tasks.iter().all(|t| t.state == State::Paused));
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_profiles_cap_connections_and_are_learned() {
    let srv = QuirkServer::start(16 * MIB, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    configure(&mut client, |s| {
        s.host_profiles = vec![HostProfile {
            host: "127.0.0.1".into(),
            max_connections: Some(2),
            headers: vec![("X-From".into(), "profile".into())],
            ..HostProfile::default()
        }];
    })
    .await;
    add(&client, url(&srv, "a.bin"), false);
    let snap = wait(&mut client, |s| all_done(s, 1) && !s.totals.hosts.is_empty()).await;
    assert!(srv.stats().peak_concurrent <= 2, "peak {}", srv.stats().peak_concurrent);
    let learned = &snap.totals.hosts[0];
    assert_eq!((learned.host.as_str(), learned.downloads), ("127.0.0.1", 1));
    assert!(learned.best_connections.is_some_and(|c| c <= 2) && learned.profile.is_some());
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn polite_mode_backs_off_while_latency_is_high() {
    let srv = QuirkServer::start(512 * MIB, Quirks { conn_rate: Some(1_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    configure(&mut client, |s| s.polite = Polite { enabled: true, ..Polite::default() }).await;
    add(&client, url(&srv, "a.bin"), false);
    wait(&mut client, |s| {
        s.tasks.first().is_some_and(|t| t.rate.0 > 1_000_000) && s.totals.polite.baseline_ms == Some(20)
    })
    .await;

    setup.probe.set(300);
    let snap = wait(&mut client, |s| {
        s.totals.polite.cap.is_some()
            && s.tasks[0].diagnosis.as_ref().is_some_and(|d| d.bottleneck == Bottleneck::Polite)
    })
    .await;
    assert_eq!(snap.totals.polite.latest_ms, Some(300));

    setup.probe.set(20);
    tokio::time::timeout(Duration::from_secs(40), wait(&mut client, |s| s.totals.polite.cap.is_none()))
        .await
        .unwrap();
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn polite_mode_backs_off_while_the_user_is_active() {
    let srv = QuirkServer::start(512 * MIB, Quirks { conn_rate: Some(1_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let setup = Setup::new();
    *setup.system.idle.lock().unwrap() = Some(Duration::from_secs(600));
    let (mut client, host) = setup.start(3);
    configure(&mut client, |s| s.polite = Polite { enabled: true, idle_after_s: 60, ..Polite::default() })
        .await;
    add(&client, url(&srv, "a.bin"), false);
    wait(&mut client, |s| {
        s.tasks.first().is_some_and(|t| t.rate.0 > 1_000_000) && s.totals.polite.user_active == Some(false)
    })
    .await;
    assert_eq!(client.latest().totals.polite.cap, None, "away: full speed");

    *setup.system.idle.lock().unwrap() = Some(Duration::from_secs(2));
    let snap = wait(&mut client, |s| {
        s.totals.polite.user_active == Some(true)
            && s.tasks[0].diagnosis.as_ref().is_some_and(|d| d.bottleneck == Bottleneck::Polite)
    })
    .await;
    assert!(snap.totals.polite.cap.is_some());

    // The desktop stops answering: back to latency alone, which is quiet.
    *setup.system.idle.lock().unwrap() = None;
    let snap = wait(&mut client, |s| s.totals.polite.user_active.is_none()).await;
    assert_eq!(snap.totals.polite.cap, None);

    // Turning the switch off stops watching.
    *setup.system.idle.lock().unwrap() = Some(Duration::ZERO);
    wait(&mut client, |s| s.totals.polite.user_active == Some(true)).await;
    configure(&mut client, |s| s.polite.when_active = false).await;
    wait(&mut client, |s| s.totals.polite.user_active.is_none() && s.totals.polite.cap.is_none()).await;
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn finished_files_are_checked_and_hooks_run() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    let out = setup.dir.path().join("hook-out");
    configure(&mut client, |s| {
        s.safety = Safety { mark_origin: true, warn_executables: true, scanner: Scanner::None };
        s.hooks = vec![Hook {
            on: HookEvent::Done,
            program: "sh".into(),
            args: vec![
                "-c".into(),
                "printf '%s|%s' \"$1\" \"$2\" > \"$3\"".into(),
                "hook".into(),
                "{name}".into(),
                "{url}".into(),
                out.to_string_lossy().into(),
            ],
            timeout_secs: 10,
        }];
    })
    .await;
    // A name that would be dangerous in a shell string stays one argument.
    let request = AddRequest {
        url: url(&srv, "a.sh"),
        name: Some("x; touch pwned.sh".into()),
        ..AddRequest::default()
    };
    client.send(Command::Add(request)).unwrap();
    let snap = wait(&mut client, |s| {
        all_done(s, 1) && s.tasks[0].hooks.first().is_some_and(|h| h.outcome != HookOutcome::Running)
    })
    .await;
    let t = &snap.tasks[0];
    assert_eq!(t.hooks[0].outcome, HookOutcome::Exited(Some(0)));
    assert!(t.safety.as_ref().unwrap().executable, "a .sh is flagged");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), format!("x; touch pwned.sh|{}", t.url));
    assert!(!setup.dir.path().join("pwned.sh").exists() && !std::path::Path::new("pwned.sh").exists());
    #[cfg(target_os = "linux")]
    if t.safety.as_ref().unwrap().marked {
        let mark = haul_platform::safety::read_mark(t.path.as_deref().unwrap()).unwrap();
        assert_eq!(mark.as_deref(), Some(t.url.as_str()));
    }
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_flagged_file_fails_and_slow_hooks_time_out() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    configure(&mut client, |s| {
        let scanner =
            vec!["sh".into(), "-c".into(), "echo \"$1: Test.Sig FOUND\"; exit 1".into(), "scan".into()];
        s.safety = Safety { scanner: Scanner::Command(scanner), ..Safety::default() };
        s.hooks = vec![Hook {
            on: HookEvent::Failed,
            program: "sleep".into(),
            args: vec!["30".into()],
            timeout_secs: 1,
        }];
    })
    .await;
    add(&client, url(&srv, "a.bin"), false);
    let snap = wait(&mut client, |s| {
        s.tasks.len() == 1 && s.tasks[0].hooks.first().is_some_and(|h| h.outcome != HookOutcome::Running)
    })
    .await;
    let t = &snap.tasks[0];
    assert!(t.state.failed_with(INFECTED), "{:?}", t.state);
    assert!(matches!(&t.safety.as_ref().unwrap().scan, Some(ScanResult::Infected(m)) if m.contains("FOUND")));
    assert_eq!(t.hooks[0].outcome, HookOutcome::TimedOut);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scheduled_starts_resume_and_arm_a_fake_wake() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    add(&client, url(&srv, "a.bin"), true);
    wait(&mut client, |s| s.tasks.len() == 1).await;
    let at = unix_now() + 2;
    configure(&mut client, |s| {
        s.schedule = vec![ScheduledStart { at, daily: false, queue: None, wake: true }];
    })
    .await;
    let snap = wait(&mut client, |s: &Snapshot| s.totals.next_wake == Some(at)).await;
    assert_eq!(snap.tasks[0].state, State::Paused);
    assert_eq!(*setup.system.wakes.lock().unwrap(), [at], "armed through the fake only");

    wait(&mut client, |s| all_done(s, 1)).await;
    assert!(unix_now() >= at);
    let snap = wait(&mut client, |s| s.totals.next_wake.is_none()).await;
    assert!(all_done(&snap, 1));
    assert_eq!(*setup.system.cancelled_wakes.lock().unwrap(), [at]);
    assert_eq!(setup.system.sleeps.load(Ordering::SeqCst), 0);
    shut_down(client, host).await;
}
