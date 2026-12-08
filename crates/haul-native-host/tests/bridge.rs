//! Drives the real binary the way a browser does, against an in-process app.

#![allow(clippy::unwrap_used)]

use std::{
    io::{Read, Write},
    process::{Command, Stdio},
    time::Duration,
};

use haul_ipc::{AddRequest, Command as AppCommand, Endpoint, Listener, channel, serve};
use haul_native_host::framing;
use serde_json::{Value, json};

fn exchange(stdin: &mut impl Write, stdout: &mut impl Read, message: &Value) -> Value {
    framing::write(stdin, message.to_string().as_bytes()).unwrap();
    serde_json::from_slice(&framing::read(stdout).unwrap().unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn forwards_adds_to_the_app() {
    let home = tempfile::tempdir().unwrap();
    let (client, mut server) = channel();
    client.enable_reviews();
    let desktop = client.clone();
    // As the real host does at once: clients wait for its first snapshot.
    server.publish(haul_ipc::Snapshot::default());
    let listener = Listener::bind(&Endpoint::new(home.path().join("ipc"))).unwrap();
    tokio::spawn(serve(listener, client, || {}));

    let mut child = Command::new(env!("CARGO_BIN_EXE_haul-native-host"))
        .arg("chrome-extension://bdifmjklihgfokpidagbfpbdjecidmhk/")
        .env("HAUL_HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    let browser = tokio::task::spawn_blocking(move || {
        let pong = exchange(&mut stdin, &mut stdout, &json!({ "type": "ping" }));
        assert_eq!(pong, json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }));
        let add = json!({
            "type": "add",
            "url": "https://example.com/a.iso",
            "cookies": "a=b",
            "referrer": "https://example.com/",
            "userAgent": "UA",
            "filename": "a.iso",
        });
        assert_eq!(exchange(&mut stdin, &mut stdout, &add), json!({ "ok": true }));
        let bad = exchange(&mut stdin, &mut stdout, &json!({ "type": "add", "url": "file:///x" }));
        assert_eq!(bad["ok"], false);
        assert!(bad["error"].as_str().unwrap().contains("scheme"));
        let review = json!({"type": "review", "links": [
            {"url": "https://files.example.org/notes.pdf", "size": 750, "cookies": "session=test"},
            {"url": "https://other.example.org/slides.pdf"}
        ]});
        assert_eq!(exchange(&mut stdin, &mut stdout, &review), json!({"ok": true}));
    });

    let expected = AppCommand::Add(AddRequest {
        url: "https://example.com/a.iso".into(),
        headers: vec![
            ("Referer".into(), "https://example.com/".into()),
            ("Cookie".into(), "a=b".into()),
            ("User-Agent".into(), "UA".into()),
        ],
        name: Some("a.iso".into()),
        via: Some(haul_ipc::Via::Browser),
        ..AddRequest::default()
    });
    let contact = tokio::time::timeout(Duration::from_secs(60), server.recv()).await.unwrap();
    assert_eq!(contact, Some(AppCommand::BrowserContact));
    let contact = tokio::time::timeout(Duration::from_secs(60), server.recv()).await.unwrap();
    assert_eq!(contact, Some(AppCommand::BrowserContact));
    let received = tokio::time::timeout(Duration::from_secs(60), server.recv()).await.unwrap();
    assert_eq!(received, Some(expected));
    browser.await.unwrap();
    assert_eq!(server.recv().await, Some(AppCommand::BrowserContact));
    assert_eq!(server.try_recv(), None, "opening a review must not add downloads");
    let review = desktop.take_review().unwrap();
    assert_eq!(review.len(), 2);
    assert_eq!(review[0].size, Some(750));
    assert_eq!(review[0].request.headers, [("Cookie".into(), "session=test".into())]);
    assert_eq!(review[1].request.headers, []);
    assert!(desktop.take_review().is_none());
    assert!(!home.path().join("spool").exists());
    // The browser closing stdin ends the host.
    assert!(child.wait().unwrap().success());
}

/// Inside a snap or Flatpak the host can't start the app: it answers at once, and the browser
/// keeps the download.
#[test]
fn sandboxed_host_without_app_says_so() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_haul-native-host"))
        .env("HAUL_HOME", home.path())
        .env("SNAP_NAME", "chromium")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let reply =
        exchange(&mut stdin, &mut stdout, &json!({ "type": "add", "url": "https://example.com/a.iso" }));
    assert_eq!(reply["ok"], false);
    assert!(reply["error"].as_str().unwrap().contains("sandboxed"), "{reply}");
    assert!(!home.path().join("spool").exists());
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

/// In Haul's own Flatpak the host spools the download for the app, which the wrapper outside
/// the sandbox starts once the host exits.
#[test]
fn own_flatpak_host_spools_for_the_app() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_haul-native-host"))
        .env("HAUL_HOME", home.path())
        .env("FLATPAK_ID", haul_native_host::FLATPAK_APP)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let reply = exchange(
        &mut stdin,
        &mut stdout,
        &json!({
            "type": "add", "url": "https://example.com/a.iso", "unknown": "private-extra"
        }),
    );
    assert_eq!(reply, json!({ "ok": true, "queued": true }));
    let spool = home.path().join("spool");
    let pending = haul_native_host::spool::pending(&spool);
    assert_eq!(pending.len(), 1);
    assert!(!String::from_utf8_lossy(&pending[0].1).contains("private-extra"));
    let private = json!({ "type": "add", "url": "https://example.com/b.iso", "cookies": "session=private" });
    let reply = exchange(&mut stdin, &mut stdout, &private);
    assert_eq!(reply["retry"], true);
    assert_eq!(reply["ok"], false);
    assert_eq!(std::fs::read_dir(&spool).unwrap().count(), 1);
    assert_eq!(haul_native_host::spool::pending(&spool), pending);
    drop(stdin);
    assert_eq!(child.wait().unwrap().code(), Some(i32::from(haul_native_host::START_FLATPAK)));
}
