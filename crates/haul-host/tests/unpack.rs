//! Tests archive unpacking with a fake Baler runner and an isolated Trash.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::{ffi::OsString, path::Path};

use common::*;
use haul_ipc::{
    Actions, Command, HostSettings, Match, Rule, Snapshot, State, TaskView, UnpackMode, UnpackSettings,
    UnpackState,
};
use haul_testkit::{QuirkServer, Quirks};

fn touch(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"").unwrap();
}

/// A baler on the fake `PATH` (and its window, with `gui`); found, never run.
fn install_baler(setup: &Setup, gui: bool) {
    touch(&setup.places().join("bin/baler"));
    if gui {
        touch(&setup.places().join("bin/baler-gui"));
    }
}

fn unpack_state(t: &TaskView) -> Option<&UnpackState> {
    t.unpack.as_ref().map(|u| &u.state)
}

fn configure(client: &haul_ipc::Client, snap: &Snapshot, unpack: UnpackSettings, rules: Vec<Rule>) {
    let settings = HostSettings { unpack, rules, ..snap.totals.settings.clone() };
    client.send(Command::Configure(settings)).unwrap();
}

fn args(call: &haul_unpack::Invocation) -> Vec<String> {
    call.args.iter().map(|a| a.to_string_lossy().into_owned()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_single_baler_binary_opens_archives_with_its_gui_option() {
    let srv = QuirkServer::start(4096, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    install_baler(&setup, false);
    *setup.runner.integrated_baler_gui.lock().unwrap() = true;
    let (mut client, host) = setup.start(3);
    wait(&mut client, |s| s.totals.baler.gui).await;
    assert_eq!(args(&setup.runner.gui_checks.lock().unwrap()[0]), ["--gui", "--help"]);
    add(&client, url(&srv, "course.zip"), false);
    let snap =
        wait(&mut client, |s| s.tasks.first().and_then(unpack_state) == Some(&UnpackState::Offered)).await;
    let task = &snap.tasks[0];
    client.send(Command::OpenInBaler(task.id)).unwrap();
    assert!(
        eventually(std::time::Duration::from_secs(5), || !setup.runner.spawned.lock().unwrap().is_empty())
            .await
    );
    let open = setup.runner.spawned.lock().unwrap()[0].clone();
    assert_eq!(open.program, setup.places().join("bin/baler"));
    assert_eq!(args(&open), ["--gui", task.path.as_ref().unwrap().to_str().unwrap()]);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finished_archive_is_offered_and_unpacked_on_request() {
    let srv = QuirkServer::start(4096, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    install_baler(&setup, true);
    let (mut client, host) = setup.start(3);
    let snap = wait(&mut client, |s| s.totals.baler.cli).await;
    assert!(snap.totals.baler.gui && !snap.totals.baler.suite);

    add(&client, url(&srv, "photos.zip"), false);
    let snap =
        wait(&mut client, |s| s.tasks.first().and_then(unpack_state) == Some(&UnpackState::Offered)).await;
    let task = &snap.tasks[0];
    let path = task.path.clone().unwrap();
    assert_eq!(task.unpack.as_ref().unwrap().archive, path);
    assert_eq!(setup.runner.calls(), [], "asked, not started");

    let into = path.with_extension("");
    setup.runner.reply(
        true,
        &format!("{} -> {}  [zip]  3 files, 0 dirs, 0 links, 4 KiB\n", path.display(), into.display()),
    );
    client.send(Command::Unpack { id: task.id, password: None, remember: false }).unwrap();
    let snap =
        wait(&mut client, |s| matches!(unpack_state(&s.tasks[0]), Some(UnpackState::Done { .. }))).await;
    assert_eq!(
        unpack_state(&snap.tasks[0]),
        Some(&UnpackState::Done {
            into: Some(into),
            trashed: false,
            partly: false,
            seeding: false,
            trash_later: false
        })
    );
    let calls = setup.runner.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(args(&calls[0]), ["x", "--here", "--", path.to_str().unwrap()]);
    assert_eq!(calls[0].program, setup.places().join("bin/baler"));
    assert_eq!(*setup.trash.trashed.lock().unwrap(), Vec::<std::path::PathBuf>::new(), "kept unless asked");

    client.send(Command::OpenInBaler(task.id)).unwrap();
    assert!(
        eventually(std::time::Duration::from_secs(5), || !setup.runner.spawned.lock().unwrap().is_empty())
            .await
    );
    let opened = setup.runner.spawned.lock().unwrap()[0].clone();
    assert_eq!(opened.args, [OsString::from(&path)]);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn automatic_unpacking_trashes_the_archive_when_asked() {
    let srv = QuirkServer::start(4096, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    install_baler(&setup, false);
    let (mut client, host) = setup.start(3);
    let snap = wait(&mut client, |s| s.totals.baler.cli).await;
    let unpack = UnpackSettings {
        mode: UnpackMode::Auto,
        trash_archive: true,
        nested: true,
        ..UnpackSettings::default()
    };
    configure(&client, &snap, unpack, Vec::new());
    wait(&mut client, |s| s.totals.settings.unpack.mode == UnpackMode::Auto).await;

    add(&client, url(&srv, "src.tar.gz"), false);
    let snap = wait(&mut client, |s| {
        matches!(s.tasks.first().and_then(unpack_state), Some(UnpackState::Done { trashed: true, .. }))
    })
    .await;
    let path = snap.tasks[0].path.clone().unwrap();
    assert_eq!(*setup.trash.trashed.lock().unwrap(), std::slice::from_ref(&path));
    assert_eq!(args(&setup.runner.calls()[0]), ["x", "--here", "-r", "--", path.to_str().unwrap()]);

    // Not an archive: nothing to offer.
    add(&client, url(&srv, "movie.mp4"), false);
    let snap = wait(&mut client, |s| all_done(s, 2)).await;
    assert_eq!(snap.tasks[1].unpack, None);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn passwords_are_asked_for_remembered_and_never_on_the_command_line() {
    let srv = QuirkServer::start(4096, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    install_baler(&setup, false);
    let (mut client, host) = setup.start(3);
    wait(&mut client, |s| s.totals.baler.cli).await;
    add(&client, url(&srv, "locked.7z"), false);
    let snap =
        wait(&mut client, |s| s.tasks.first().and_then(unpack_state) == Some(&UnpackState::Offered)).await;
    let id = snap.tasks[0].id;

    setup.runner.reply(false, "baler: extracting `x`: locked.7z is encrypted; a password is needed\nbaler: give it with --password (or set BALER_PASSWORD)\n");
    client.send(Command::Unpack { id, password: None, remember: false }).unwrap();
    wait(&mut client, |s| unpack_state(&s.tasks[0]) == Some(&UnpackState::PasswordNeeded)).await;

    setup.runner.reply(false, "baler: wrong password for a.txt\nbaler: check the password given with --password or BALER_PASSWORD\n");
    client.send(Command::Unpack { id, password: Some("nope".into()), remember: true }).unwrap();
    wait(&mut client, |s| unpack_state(&s.tasks[0]) == Some(&UnpackState::WrongPassword)).await;

    client.send(Command::Unpack { id, password: Some("open sesame".into()), remember: true }).unwrap();
    wait(&mut client, |s| matches!(unpack_state(&s.tasks[0]), Some(UnpackState::Done { .. }))).await;
    let calls = setup.runner.calls();
    assert_eq!(calls.len(), 3);
    for call in &calls {
        assert!(!args(call).iter().any(|a| a.contains("sesame") || a.contains("nope")));
        assert!(!format!("{call:?}").contains("sesame"), "the password stays out of logs");
    }
    assert_eq!(calls[2].env[0].0, "BALER_PASSWORD");
    assert_eq!(calls[2].env[0].1.reveal(), "open sesame");
    // Not remembered as a site login.
    assert!(!snap_logins(&mut client).iter().any(|h| h.contains("archive")));

    // The next archive from that site tries the remembered password first.
    add(&client, url(&srv, "second.7z"), false);
    let snap =
        wait(&mut client, |s| s.tasks.len() == 2 && unpack_state(&s.tasks[1]) == Some(&UnpackState::Offered))
            .await;
    client.send(Command::Unpack { id: snap.tasks[1].id, password: None, remember: false }).unwrap();
    wait(&mut client, |s| matches!(unpack_state(&s.tasks[1]), Some(UnpackState::Done { .. }))).await;
    assert_eq!(setup.runner.calls()[3].env[0].1.reveal(), "open sesame");
    shut_down(client, host).await;
}

fn snap_logins(client: &mut haul_ipc::Client) -> Vec<String> {
    client.latest().totals.logins
}

#[tokio::test(flavor = "multi_thread")]
async fn a_split_set_waits_for_every_volume() {
    let srv = QuirkServer::start(4096, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    install_baler(&setup, false);
    let (mut client, host) = setup.start(1);
    let snap = wait(&mut client, |s| s.totals.baler.cli).await;
    configure(
        &client,
        &snap,
        UnpackSettings { mode: UnpackMode::Auto, ..UnpackSettings::default() },
        Vec::new(),
    );
    wait(&mut client, |s| s.totals.settings.unpack.mode == UnpackMode::Auto).await;

    // One at a time, the second paused: the first volume finishes alone.
    add(&client, url(&srv, "big.7z.001"), false);
    add(&client, url(&srv, "big.7z.002"), true);
    let snap = wait(&mut client, |s| {
        s.tasks.len() == 2 && unpack_state(&s.tasks[0]) == Some(&UnpackState::WaitingForParts(1))
    })
    .await;
    assert_eq!(setup.runner.calls(), []);
    client.send(Command::Resume(snap.tasks[1].id)).unwrap();
    let snap = wait(&mut client, |s| {
        matches!(s.tasks.get(1).and_then(unpack_state), Some(UnpackState::Done { .. }))
    })
    .await;
    assert_eq!(snap.tasks[0].unpack, None, "the last volume speaks for the set");
    let first = snap.tasks[0].path.clone().unwrap();
    assert_eq!(snap.tasks[1].unpack.as_ref().unwrap().archive, first);
    let calls = setup.runner.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(args(&calls[0]).last().map(String::as_str), first.to_str());
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rules_override_the_setting() {
    let srv = QuirkServer::start(4096, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    install_baler(&setup, false);
    let (mut client, host) = setup.start(3);
    let snap = wait(&mut client, |s| s.totals.baler.cli).await;
    let rule = |name: &str, ext: &str, unpack| Rule {
        name: name.into(),
        enabled: true,
        when: Match { extensions: vec![ext.into()], ..Match::default() },
        then: Actions { unpack: Some(unpack), ..Actions::default() },
    };
    let off = UnpackSettings { mode: UnpackMode::Off, ..UnpackSettings::default() };
    configure(&client, &snap, off, vec![rule("unpack zips", "zip", true), rule("keep rars", "rar", false)]);
    wait(&mut client, |s| s.totals.settings.rules.len() == 2).await;
    add(&client, url(&srv, "a.zip"), false);
    add(&client, url(&srv, "b.rar"), false);
    add(&client, url(&srv, "c.7z"), false);
    let snap = wait(&mut client, |s| {
        all_done(s, 3) && matches!(s.tasks.first().and_then(unpack_state), Some(UnpackState::Done { .. }))
    })
    .await;
    assert_eq!(snap.tasks[1].unpack, None, "off, and the rule doesn't turn it on");
    assert_eq!(snap.tasks[2].unpack, None, "off");
    assert_eq!(setup.runner.calls().len(), 1);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_baler_the_suite_installer_can_get_it() {
    let srv = QuirkServer::start(4096, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    touch(&setup.places().join("bin/suite"));
    let (mut client, host) = setup.start(3);
    wait(&mut client, |s| s.totals.baler.suite).await;
    add(&client, url(&srv, "a.zip"), false);
    let snap =
        wait(&mut client, |s| s.tasks.first().and_then(unpack_state) == Some(&UnpackState::Offered)).await;
    assert!(!snap.totals.baler.cli);

    // The fake installer "installs" baler where the Suite puts it.
    touch(&setup.places().join("data/suite/apps/baler/current/baler"));
    client.send(Command::GetBaler).unwrap();
    let snap = wait(&mut client, |s| s.totals.baler.cli && !s.totals.baler.installing).await;
    assert_eq!(snap.totals.baler.error, None);
    let calls = setup.runner.calls();
    assert_eq!(args(&calls[0]), ["install", "baler", "--ui"]);
    assert_eq!(calls[0].program, setup.places().join("bin/suite"));
    assert_eq!(snap.tasks[0].state, State::Done);
    shut_down(client, host).await;
}

/// A Flatpak Haul allowed to start programs on the computer (`flatpak-spawn --host`, an opt-in
/// permission) offers a baler there only once one answered; it's then run through
/// `flatpak-spawn --host`, and never handed a password.
#[tokio::test(flavor = "multi_thread")]
async fn a_baler_outside_the_flatpak_is_used_once_it_answers() {
    let srv = QuirkServer::start(4096, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let spawn = setup.places().join("bin/flatpak-spawn");
    touch(&spawn);
    let mut config = setup.config(3);
    config.baler_places.host_spawn = Some(spawn.clone());
    *setup.runner.integrated_baler_gui.lock().unwrap() = true;
    setup.runner.reply(true, "baler 1.4.0\n");
    let (mut client, host) = setup.start_with(config);
    let snap = wait(&mut client, |s| s.totals.baler.cli).await;
    assert!(snap.totals.baler.gui && !snap.totals.baler.flatpak);
    let check = &setup.runner.calls()[0];
    assert_eq!(
        (check.program.as_path(), args(check)),
        (spawn.as_path(), vec!["--host".into(), "baler".into(), "--version".into()])
    );

    add(&client, url(&srv, "photos.zip"), false);
    let snap =
        wait(&mut client, |s| s.tasks.first().and_then(unpack_state) == Some(&UnpackState::Offered)).await;
    let (id, path) = (snap.tasks[0].id, snap.tasks[0].path.clone().unwrap());
    setup.runner.reply(
        true,
        &format!("{} -> {}  [zip]  1 file\n", path.display(), path.with_extension("").display()),
    );
    client.send(Command::Unpack { id, password: None, remember: false }).unwrap();
    wait(&mut client, |s| matches!(unpack_state(&s.tasks[0]), Some(UnpackState::Done { .. }))).await;
    let calls = setup.runner.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].program, spawn);
    assert_eq!(args(&calls[1]), ["--host", "baler", "x", "--here", "--", path.to_str().unwrap()]);

    // A password can't reach it safely: the archive opens in baler's window instead.
    client.send(Command::Unpack { id, password: Some("secret".into()), remember: false }).unwrap();
    let snap = wait(&mut client, |s| matches!(unpack_state(&s.tasks[0]), Some(UnpackState::Failed(_)))).await;
    let Some(UnpackState::Failed(why)) = unpack_state(&snap.tasks[0]) else { unreachable!() };
    assert_eq!(why.id, "unpack-host-password");
    assert_eq!(setup.runner.calls().len(), 2, "not run with a password");
    shut_down(client, host).await;
}

/// A password remembered for the site isn't tried with a baler outside the Flatpak (which
/// can't be given one): its archives, mostly unencrypted, still unpack.
#[tokio::test(flavor = "multi_thread")]
async fn a_remembered_password_doesnt_stop_a_baler_outside_the_flatpak() {
    use haul_store::Vault as _;

    let srv = QuirkServer::start(4096, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let site = url::Url::parse(&srv.url()).unwrap().host_str().unwrap().to_owned();
    let remembered = haul_types::Credentials::new("", "open sesame");
    setup.store().save_login(&format!("{}{site}", haul_store::ARCHIVE_PREFIX), &remembered).unwrap();
    let spawn = setup.places().join("bin/flatpak-spawn");
    touch(&spawn);
    let mut config = setup.config(3);
    config.baler_places.host_spawn = Some(spawn.clone());
    *setup.runner.integrated_baler_gui.lock().unwrap() = true;
    setup.runner.reply(true, "baler 1.4.0\n");
    let (mut client, host) = setup.start_with(config);
    wait(&mut client, |s| s.totals.baler.cli).await;

    add(&client, url(&srv, "photos.zip"), false);
    let snap =
        wait(&mut client, |s| s.tasks.first().and_then(unpack_state) == Some(&UnpackState::Offered)).await;
    let (id, path) = (snap.tasks[0].id, snap.tasks[0].path.clone().unwrap());
    setup.runner.reply(
        true,
        &format!("{} -> {}  [zip]  1 file\n", path.display(), path.with_extension("").display()),
    );
    client.send(Command::Unpack { id, password: None, remember: false }).unwrap();
    let snap = wait(&mut client, |s| {
        matches!(unpack_state(&s.tasks[0]), Some(UnpackState::Done { .. } | UnpackState::Failed(_)))
    })
    .await;
    assert!(
        matches!(unpack_state(&snap.tasks[0]), Some(UnpackState::Done { .. })),
        "{:?}",
        snap.tasks[0].unpack
    );
    let calls = setup.runner.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].env.is_empty(), "no password");
    shut_down(client, host).await;
}

/// No baler answered outside the Flatpak: nothing is offered.
#[tokio::test(flavor = "multi_thread")]
async fn no_baler_outside_the_flatpak_offers_nothing() {
    let setup = Setup::new();
    let spawn = setup.places().join("bin/flatpak-spawn");
    touch(&spawn);
    let mut config = setup.config(3);
    config.baler_places.host_spawn = Some(spawn);
    setup.runner.reply(false, "flatpak-spawn: baler: No such file or directory\n");
    let (mut client, host) = setup.start_with(config);
    wait(&mut client, |s| s.totals.settings.max_active > 0).await;
    assert!(eventually(std::time::Duration::from_secs(30), || setup.runner.calls().len() == 1).await);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let snap = client.latest();
    assert!(!snap.totals.baler.cli && !snap.totals.baler.gui);
    assert_eq!(setup.runner.calls().len(), 1, "asked once, not again at every look");
    shut_down(client, host).await;
}
