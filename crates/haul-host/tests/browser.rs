//! What the browser extension relies on: its file name, and refreshing an expired link.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use haul_ipc::{AddRequest, Command, State};
use haul_testkit::{QuirkServer, Quirks};

#[tokio::test(flavor = "multi_thread")]
async fn browser_contact_is_visible_for_the_current_session() {
    let setup = Setup::new();
    let (mut client, host) = setup.start(1);
    assert!(client.latest().totals.browser_contact.is_none());
    client.send(Command::BrowserContact).unwrap();
    let contacted = wait(&mut client, |s| s.totals.browser_contact.is_some()).await;
    assert_eq!(contacted.tasks, Vec::new());
    shut_down(client, host).await;
    let (mut client, host) = setup.start(1);
    client.ready().await.unwrap();
    assert!(client.latest().totals.browser_contact.is_none());
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn clicking_the_same_link_supplies_fresh_session_headers_without_storing_them() {
    let login = haul_testkit::Login::new(haul_testkit::Scheme::Basic, "a", "b");
    let srv = QuirkServer::start(MIB, Quirks { login: Some(login), ..Quirks::default() }).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(1);
    let mut request =
        AddRequest { url: srv.url(), via: Some(haul_ipc::Via::Browser), ..AddRequest::default() };
    client.send(Command::Add(request.clone())).unwrap();
    let failed =
        wait(&mut client, |s| s.tasks.first().is_some_and(|t| matches!(t.state, State::Failed(_)))).await;
    request.headers = vec![
        ("Authorization".into(), "Basic YTpi".into()),
        ("Cookie".into(), "session=test".into()),
        ("User-Agent".into(), "Haul browser test".into()),
    ];
    client.send(Command::Add(request)).unwrap();
    let done = wait(&mut client, |s| all_done(s, 1)).await;
    assert_eq!(done.tasks[0].id, failed.tasks[0].id);
    shut_down(client, host).await;
    assert_eq!(
        setup.store().tasks().unwrap()[0].headers,
        [("User-Agent".into(), "Haul browser test".into())]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn uses_the_browsers_file_name_safely() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    for (file, name) in [("a.bin", "Report 2026.pdf"), ("b.bin", "../../evil:name?.txt")] {
        let request = AddRequest { url: url(&srv, file), name: Some(name.into()), ..AddRequest::default() };
        client.send(Command::Add(request)).unwrap();
    }
    let snap = wait(&mut client, |s| all_done(s, 2)).await;
    let names: Vec<_> = snap.tasks.iter().map(|t| t.name.clone().unwrap()).collect();
    assert_eq!(names, ["Report 2026.pdf", "evil_name_.txt"]);
    assert_pattern(&setup.downloads().join("Report 2026.pdf"), MIB);
    assert_pattern(&setup.downloads().join("evil_name_.txt"), MIB);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_link_revives_a_failed_task() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    // Nothing listens on the discard port: the "expired" link fails.
    let dead = AddRequest {
        url: "http://127.0.0.1:9/a.bin".into(),
        name: Some("a.bin".into()),
        ..AddRequest::default()
    };
    client.send(Command::Add(dead)).unwrap();
    let snap = wait(&mut client, |s| {
        s.tasks.first().is_some_and(|t| matches!(t.state, State::Failed(_)) || t.retry.is_some())
    })
    .await;
    let id = snap.tasks[0].id;
    let headers = vec![("Cookie".to_owned(), "s=1".to_owned())];
    client.send(Command::RefreshLink { id, url: url(&srv, "a.bin"), headers }).unwrap();
    let snap = wait(&mut client, |s| all_done(s, 1)).await;
    assert_eq!(snap.tasks[0].id, id);
    assert_eq!(snap.tasks[0].url, url(&srv, "a.bin"));
    assert_pattern(&setup.downloads().join("a.bin"), MIB);
    shut_down(client, host).await;
}
