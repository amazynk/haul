#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::{fmt::Write as _, time::Duration};

use bytes::Bytes;
use common::*;
use haul_host::RetryPolicy;
use haul_ipc::{
    AddRequest, CHECKSUM_MISMATCH, Command, HostSettings, LOGIN_NEEDED, Proxy, Snapshot, State, TaskView,
};
use haul_testkit::{Document, Login, Proxy as TestProxy, QuirkServer, Quirks, Scheme, pattern};
use haul_types::{Checksum, Credentials, HashAlgo};
use sha2::Digest as _;

fn sha256(size: u64) -> Checksum {
    let mut data = vec![0; usize::try_from(size).unwrap()];
    pattern::fill(0, &mut data);
    Checksum::from_bytes(HashAlgo::Sha256, &sha2::Sha256::digest(&data)).unwrap()
}

fn request(url: String) -> AddRequest {
    AddRequest { url, ..AddRequest::default() }
}

fn only(snap: &Snapshot) -> &TaskView {
    &snap.tasks[0]
}

fn failed(snap: &Snapshot) -> bool {
    snap.tasks.first().is_some_and(|t| matches!(t.state, State::Failed(_)))
}

fn quick_retries(setup: &Setup) -> haul_host::HostConfig {
    let mut config = setup.config(3);
    config.retry = RetryPolicy {
        first: Duration::from_millis(100),
        max_delay: Duration::from_millis(400),
        max_attempts: 3,
        give_up_after: Duration::from_secs(60),
    };
    config
}

#[tokio::test(flavor = "multi_thread")]
async fn retries_temporary_failures() {
    let srv = QuirkServer::start(MIB, Quirks { fail_first: 2, ..Quirks::default() }).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start_with(quick_retries(&setup));
    add(&client, url(&srv, "a.bin"), false);

    let mut retries = Vec::new();
    let snap = until(
        &mut client,
        |s| all_done(s, 1),
        |s| {
            if let Some(r) = &s.tasks.first().and_then(|t| t.retry.clone()) {
                assert_eq!(s.tasks[0].state, State::Queued);
                retries.push(r.attempt);
            }
        },
    )
    .await;
    assert!(retries.contains(&1), "{retries:?}");
    assert_eq!(only(&snap).retry, None);
    assert_pattern(&setup.downloads().join("a.bin"), MIB);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn gives_up_after_the_last_retry() {
    let srv = QuirkServer::start(MIB, Quirks { fail_first: 1000, ..Quirks::default() }).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start_with(quick_retries(&setup));
    add(&client, url(&srv, "a.bin"), false);
    let snap = wait(&mut client, failed).await;
    assert_eq!(
        only(&snap).state,
        State::Failed(haul_ipc::Failure::Server(500).msg().with("error", "server returned HTTP 500"))
    );
    assert_eq!(only(&snap).retry, None);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn asks_for_a_login_then_remembers_it() {
    let quirks = Quirks { login: Some(Login::new(Scheme::Digest, "ann", "pw")), ..Quirks::default() };
    let srv = QuirkServer::start(MIB, quirks).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    add(&client, url(&srv, "a.bin"), false);
    let snap = wait(&mut client, failed).await;
    let task = only(&snap);
    assert_eq!(task.state, State::Failed(haul_ipc::Msg::new(LOGIN_NEEDED)));
    assert!(task.state.needs_login());

    let credentials = Credentials::new("ann", "pw");
    client.send(Command::Login { id: task.id, credentials, remember: true }).unwrap();
    let snap = wait(&mut client, |s| all_done(s, 1)).await;
    assert_eq!(snap.totals.logins, ["127.0.0.1"]);
    assert_pattern(&setup.downloads().join("a.bin"), MIB);

    // Another file from the same site uses the saved login.
    add(&client, url(&srv, "b.bin"), false);
    wait(&mut client, |s| all_done(s, 2)).await;
    client.send(Command::ForgetLogin("127.0.0.1".into())).unwrap();
    wait(&mut client, |s| s.totals.logins.is_empty()).await;
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_login_is_reported() {
    let quirks = Quirks { login: Some(Login::new(Scheme::Basic, "ann", "pw")), ..Quirks::default() };
    let srv = QuirkServer::start(MIB, quirks).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    let request =
        AddRequest { credentials: Some(Credentials::new("ann", "nope")), ..request(url(&srv, "a.bin")) };
    client.send(Command::Add(request)).unwrap();
    let snap = wait(&mut client, failed).await;
    assert_eq!(only(&snap).state, State::Failed(haul_ipc::Msg::new(haul_ipc::LOGIN_FAILED)));
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mirrors_and_checksum_from_the_request() {
    let quirks = Quirks { conn_rate: Some(8_000_000), ..Quirks::default() };
    let a = QuirkServer::start(4 * MIB, quirks.clone()).await.unwrap();
    let b = QuirkServer::start(4 * MIB, quirks).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    let request = AddRequest {
        mirrors: vec![url(&b, "a.bin")],
        checksum: Some(sha256(4 * MIB)),
        ..request(url(&a, "a.bin"))
    };
    client.send(Command::Add(request)).unwrap();
    let snap = wait(&mut client, |s| all_done(s, 1)).await;
    assert_eq!(only(&snap).verified, Some(true));
    // The checksum it matched is its hash: the file isn't read again for it.
    assert_eq!(only(&snap).origin.sha256, Some(sha256(4 * MIB).hex));
    assert_pattern(&setup.downloads().join("a.bin"), 4 * MIB);
    assert!(b.stats().connections >= 1, "{:?}", b.stats());
    shut_down(client, host).await;
}

/// The library learns where a file came from: the page (from the browser's `Referer`), who sent
/// it, and the finished file's hash, taken by Haul when no checksum was given.
#[tokio::test(flavor = "multi_thread")]
async fn finished_files_keep_where_they_came_from() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    let request = AddRequest {
        headers: vec![("Referer".into(), "https://example.com/downloads".into())],
        via: Some(haul_ipc::Via::Browser),
        ..request(url(&srv, "a.bin"))
    };
    client.send(Command::Add(request)).unwrap();
    let snap = wait(&mut client, |s| all_done(s, 1) && s.tasks[0].origin.sha256.is_some()).await;
    let origin = &only(&snap).origin;
    assert_eq!(origin.page.as_deref(), Some("https://example.com/downloads"));
    assert_eq!(origin.via, Some(haul_ipc::Via::Browser));
    assert_eq!(origin.sha256.as_deref(), Some(sha256(MIB).hex.as_str()));
    assert_eq!(origin.tool, None);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_checksum_fails() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    let wrong = Checksum::new(HashAlgo::Sha1, &"0".repeat(40)).unwrap();
    client.send(Command::Add(AddRequest { checksum: Some(wrong), ..request(url(&srv, "a.bin")) })).unwrap();
    let snap = wait(&mut client, failed).await;
    assert_eq!(only(&snap).state, State::Failed(haul_ipc::Msg::new(CHECKSUM_MISMATCH)));
    assert_eq!(only(&snap).verified, Some(false));
    assert!(!setup.downloads().join("a.bin").exists());
    shut_down(client, host).await;
}

fn metalink(urls: &[String], sum: &Checksum) -> Bytes {
    let urls: String = urls.iter().enumerate().fold(String::new(), |mut out, (i, u)| {
        let _ = write!(out, "<url priority=\"{}\">{u}</url>", i + 1);
        out
    });
    Bytes::from(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<metalink xmlns="urn:ietf:params:xml:ns:metalink">
  <file name="named.bin"><size>{}</size><hash type="sha-256">{}</hash>{urls}</file>
</metalink>"#,
        2 * MIB,
        sum.hex
    ))
}

/// Two mirrors and a server publishing a Metalink for them at `path`.
async fn published(path: &str, content_type: &str) -> [QuirkServer; 3] {
    let a = QuirkServer::start(2 * MIB, Quirks::default()).await.unwrap();
    let b = QuirkServer::start(2 * MIB, Quirks::default()).await.unwrap();
    let body = metalink(&[url(&a, "file.bin"), url(&b, "file.bin")], &sha256(2 * MIB));
    let doc = Document { path: path.into(), content_type: content_type.into(), body };
    let docs = QuirkServer::start(1, Quirks { documents: vec![doc], ..Quirks::default() }).await.unwrap();
    [docs, a, b]
}

#[tokio::test(flavor = "multi_thread")]
async fn expands_a_metalink() {
    let [docs, a, b] = published("/x.meta4", "text/xml").await;
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    add(&client, url(&docs, "x.meta4"), false);
    let snap = wait(&mut client, |s| all_done(s, 1)).await;
    assert_eq!(only(&snap).name.as_deref(), Some("named.bin"));
    assert_eq!(only(&snap).verified, Some(true));
    assert_pattern(&setup.downloads().join("named.bin"), 2 * MIB);
    assert!(a.stats().connections >= 1 && b.stats().connections >= 1);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_a_metalink_found_by_content_type() {
    let [docs, _a, _b] = published("/get", "application/metalink4+xml").await;
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    add(&client, url(&docs, "get"), false);
    let snap = wait(&mut client, |s| all_done(s, 1)).await;
    assert_eq!(only(&snap).verified, Some(true));
    assert_pattern(&setup.downloads().join("named.bin"), 2 * MIB);
    let left: Vec<_> =
        std::fs::read_dir(setup.downloads()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, ["named.bin"], "the Metalink itself is removed");
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn uses_the_proxy_setting() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let proxy = TestProxy::http(None).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    let settings = HostSettings {
        proxy: Proxy::Url(format!("http://{}", proxy.addr())),
        ..client.latest().totals.settings
    };
    client.send(Command::Configure(settings)).unwrap();
    add(&client, url(&srv, "a.bin"), false);
    wait(&mut client, |s| all_done(s, 1)).await;
    assert!(proxy.stats().forwarded >= 1, "{:?}", proxy.stats());
    shut_down(client, host).await;
}

fn piece_hashes(size: u64, piece: u64) -> String {
    let mut data = vec![0; usize::try_from(size).unwrap()];
    pattern::fill(0, &mut data);
    data.chunks(usize::try_from(piece).unwrap()).fold(String::new(), |mut out, p| {
        let hex = Checksum::from_bytes(HashAlgo::Sha256, &sha2::Sha256::digest(p)).unwrap().hex;
        let _ = write!(out, "<hash>{hex}</hash>");
        out
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn each_file_of_a_metalink_is_a_task() {
    let srv = QuirkServer::start(2 * MIB, Quirks::default()).await.unwrap();
    let names = ["one.bin", "two.bin", "three.bin"];
    let files: String = names.iter().fold(String::new(), |mut out, name| {
        let _ = write!(
            out,
            r#"<file name="{name}"><hash type="sha-256">{}</hash>
               <pieces length="524288" type="sha-256">{}</pieces><url>{}</url></file>"#,
            sha256(2 * MIB).hex,
            piece_hashes(2 * MIB, 512 << 10),
            url(&srv, name),
        );
        out
    });
    let body =
        Bytes::from(format!(r#"<metalink xmlns="urn:ietf:params:xml:ns:metalink">{files}</metalink>"#));
    let doc = Document { path: "/set.meta4".into(), content_type: "text/xml".into(), body };
    let docs = QuirkServer::start(1, Quirks { documents: vec![doc], ..Quirks::default() }).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    add(&client, url(&docs, "set.meta4"), false);
    let snap = wait(&mut client, |s| all_done(s, 3)).await;
    let mut got: Vec<_> = snap.tasks.iter().map(|t| (t.name.clone().unwrap(), t.verified)).collect();
    got.sort();
    assert_eq!(
        got,
        [("one.bin".into(), Some(true)), ("three.bin".into(), Some(true)), ("two.bin".into(), Some(true))]
    );
    for name in names {
        assert_pattern(&setup.downloads().join(name), 2 * MIB);
    }
    shut_down(client, host).await;
    let mut files: Vec<_> = setup.store().tasks().unwrap().iter().map(|t| t.metalink_file).collect();
    files.sort();
    assert_eq!(files, [Some(0), Some(1), Some(2)], "a restart doesn't add them again");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_metalink_found_by_content_type_resumes_its_file() {
    let size = 4 * MIB;
    let mirror =
        QuirkServer::start(size, Quirks { conn_rate: Some(500_000), ..Quirks::default() }).await.unwrap();
    let body = metalink(&[url(&mirror, "file.bin")], &sha256(size));
    let doc = Document { path: "/get".into(), content_type: "application/metalink4+xml".into(), body };
    let docs = QuirkServer::start(1, Quirks { documents: vec![doc], ..Quirks::default() }).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    add(&client, url(&docs, "get"), false);
    let snap =
        wait(&mut client, |s| s.tasks.first().is_some_and(|t| t.size == Some(size) && t.done >= MIB * 3 / 2))
            .await;
    let id = only(&snap).id;
    client.send(Command::Pause(id)).unwrap();
    wait(&mut client, |s| only(s).state == State::Paused).await;
    let before = mirror.stats().bytes;
    client.send(Command::Resume(id)).unwrap();
    let snap = wait(&mut client, |s| all_done(s, 1)).await;
    assert_eq!(only(&snap).verified, Some(true));
    assert_pattern(&setup.downloads().join("named.bin"), size);
    let fetched_again = mirror.stats().bytes - before;
    assert!(fetched_again < size - MIB, "resumed, not fetched again: {fetched_again} bytes after resuming");
    let left: Vec<_> =
        std::fs::read_dir(setup.downloads()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, ["named.bin"]);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn task_logins_live_in_the_vault() {
    let quirks = Quirks { login: Some(Login::new(Scheme::Basic, "ann", "pw")), ..Quirks::default() };
    let srv = QuirkServer::start(MIB, quirks).await.unwrap();
    let setup = Setup::new();
    {
        // A record written by an older version, with its login in plain text.
        let json = serde_json::json!({
            "id": 7, "url": url(&srv, "a.bin"), "dir": setup.downloads(), "headers": [], "name": null,
            "status": "Paused", "size": null, "added_at": 1, "path": null,
            "credentials": { "user": "ann", "password": "pw" }
        });
        let mut value = vec![3_u8]; // haul-store's record format
        value.extend(serde_json::to_vec(&json).unwrap());
        let db = redb::Database::create(setup.dir.path().join("state.redb")).unwrap();
        let txn = db.begin_write().unwrap();
        let table: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("tasks");
        txn.open_table(table).unwrap().insert(format!("{:020}", 7).as_str(), value.as_slice()).unwrap();
        txn.commit().unwrap();
    }
    let (mut client, host) = setup.start(3);
    let snap = wait(&mut client, |s| s.tasks.len() == 1).await;
    client.send(Command::Resume(only(&snap).id)).unwrap();
    wait(&mut client, |s| all_done(s, 1)).await;
    assert!(snap.totals.logins.is_empty(), "a task's own login isn't listed as a site login");
    shut_down(client, host).await;
    let store = setup.store();
    let record = &store.tasks().unwrap()[0];
    assert!(record.login_saved && record.credentials.is_none());
    let saved = haul_store::Vault::login(&*store, &haul_store::task_login(record.id)).unwrap();
    assert_eq!(saved, Some(Credentials::new("ann", "pw")));
}
