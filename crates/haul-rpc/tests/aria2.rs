//! Drives a real host through the aria2 JSON-RPC endpoint the way `AriaNg` does: HTTP POST and
//! WebSocket, with a secret token, notifications and the methods its UI calls.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{io, path::PathBuf, sync::Arc, time::Duration};

use haul_host::HostConfig;
use haul_platform::{Inhibitor, Metered, PowerSource, System};
use haul_store::Store;
use haul_testkit::{QuirkServer, Quirks};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    task::JoinHandle,
};

const SECRET: &str = "s3cret";

/// Never sleeps or holds the real machine awake.
#[derive(Debug)]
struct Quiet;

impl System for Quiet {
    fn power_source(&self) -> PowerSource {
        PowerSource::Ac
    }
    fn metered(&self) -> Metered {
        Metered::No
    }
    fn sleep(&self) -> io::Result<()> {
        Ok(())
    }
    fn keep_awake(&self, _reason: &str) -> io::Result<Inhibitor> {
        Ok(Inhibitor::new(()))
    }
}

struct Rig {
    port: u16,
    srv: QuirkServer,
    dir: tempfile::TempDir,
    _host: JoinHandle<()>,
    _client: haul_ipc::Client,
}

impl Rig {
    async fn start(secret: &str) -> Self {
        let srv = QuirkServer::start(2 << 20, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() })
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("state.redb")).unwrap());
        let mut config = HostConfig::new(dir.path().join("downloads"));
        config.system = Arc::new(Quiet);
        config.options.boot_id = Some("test".into());
        let (client, server) = haul_ipc::channel();
        let host = tokio::spawn(haul_host::run(server, store, config));
        let listeners = haul_rpc::bind(0).await.unwrap();
        let port = listeners[0].local_addr().unwrap().port();
        tokio::spawn(haul_rpc::serve(listeners, client.clone(), secret.into()));
        Self { port, srv, dir, _host: host, _client: client }
    }

    fn url(&self, name: &str) -> String {
        self.srv.url().replace("file.bin", name)
    }

    /// One HTTP POST; returns the status line and the JSON body.
    async fn post(&self, body: &Value, origin: Option<&str>) -> (String, Value) {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        let body = body.to_string();
        let origin = origin.map_or_else(String::new, |o| format!("Origin: {o}\r\n"));
        let request = format!(
            "POST /jsonrpc HTTP/1.1\r\nHost: localhost\r\n{origin}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        (head.lines().next().unwrap().to_owned(), serde_json::from_str(body).unwrap_or(Value::Null))
    }

    async fn call(&self, method: &str, params: Value) -> Value {
        let mut params = params.as_array().cloned().unwrap_or_default();
        params.insert(0, json!(format!("token:{SECRET}")));
        let (status, reply) =
            self.post(&json!({"jsonrpc": "2.0", "id": "1", "method": method, "params": params}), None).await;
        assert!(status.contains("200"), "{status}");
        assert!(reply.get("error").is_none(), "{method}: {reply}");
        reply["result"].clone()
    }

    async fn until(&self, method: &str, params: Value, ok: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..300 {
            let result = self.call(method, params.clone()).await;
            if ok(&result) {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{method} never satisfied");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn http_calls_like_ariang() {
    let rig = Rig::start(SECRET).await;
    let version = rig.call("aria2.getVersion", json!([])).await;
    assert_eq!(version["version"], "1.37.0");
    let (_, denied) = rig
        .post(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "aria2.getVersion", "params": ["token:wrong"]}),
            None,
        )
        .await;
    assert_eq!(denied["error"]["message"], "Unauthorized");
    assert!(
        rig.call("system.listMethods", json!([])).await.as_array().unwrap().contains(&json!("aria2.addUri"))
    );

    let gid = rig.call("aria2.addUri", json!([[rig.url("a.bin")], {"out": "renamed.bin"}])).await;
    let gid = gid.as_str().unwrap().to_owned();
    assert_eq!(gid.len(), 16);
    let status = rig.call("aria2.tellStatus", json!([gid, ["gid", "status", "totalLength"]])).await;
    assert_eq!(status["gid"], gid.as_str());
    assert_eq!(status.as_object().unwrap().len(), 3);

    let stopped =
        rig.until("aria2.tellStopped", json!([0, 10]), |r| r.as_array().is_some_and(|a| !a.is_empty())).await;
    assert_eq!(stopped[0]["status"], "complete");
    assert_eq!(stopped[0]["completedLength"], (2 << 20).to_string());
    assert!(rig.dir.path().join("downloads/renamed.bin").is_file());

    let stat = rig.call("aria2.getGlobalStat", json!([])).await;
    assert_eq!((stat["numActive"].as_str(), stat["numStopped"].as_str()), (Some("0"), Some("1")));

    rig.call(
        "aria2.changeGlobalOption",
        json!([{"max-overall-download-limit": "1M", "max-concurrent-downloads": "2"}]),
    )
    .await;
    let options =
        rig.until("aria2.getGlobalOption", json!([]), |o| o["max-concurrent-downloads"] == "2").await;
    assert_eq!(options["max-overall-download-limit"], (1 << 20).to_string());

    let token = format!("token:{SECRET}");
    let multi = rig
        .call(
            "system.multicall",
            json!([[
                {"methodName": "aria2.getVersion", "params": [token]},
                {"methodName": "aria2.tellActive", "params": [token]},
                {"methodName": "aria2.tellStatus", "params": [token, "ffff"]},
            ]]),
        )
        .await;
    assert_eq!(multi[0][0]["version"], "1.37.0");
    assert_eq!(multi[1][0], json!([]));
    assert_eq!(multi[2]["code"], 1);

    rig.call("aria2.removeDownloadResult", json!([gid])).await;
    rig.until("aria2.tellStopped", json!([0, 10]), |r| r.as_array().is_some_and(Vec::is_empty)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn queue_control() {
    let rig = Rig::start(SECRET).await;
    let mut gids = Vec::new();
    for name in ["a.bin", "b.bin", "c.bin"] {
        let gid = rig.call("aria2.addUri", json!([[rig.url(name)], {"pause": "true"}])).await;
        gids.push(gid.as_str().unwrap().to_owned());
    }
    let waiting = rig
        .until("aria2.tellWaiting", json!([0, 10, ["gid", "status"]]), |w| w.as_array().unwrap().len() == 3)
        .await;
    assert!(waiting.as_array().unwrap().iter().all(|t| t["status"] == "paused"));

    assert_eq!(rig.call("aria2.changePosition", json!([gids[2], 0, "POS_SET"])).await, 0);
    let order = |w: &Value| {
        w.as_array().unwrap().iter().map(|t| t["gid"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
    };
    let moved = [gids[2].clone(), gids[0].clone(), gids[1].clone()];
    rig.until("aria2.tellWaiting", json!([0, 10, ["gid"]]), |w| order(w) == moved).await;
    let last_two = rig.call("aria2.tellWaiting", json!([-1, 2, ["gid"]])).await;
    assert_eq!(order(&last_two), [gids[1].clone(), gids[0].clone()]);

    rig.call("aria2.remove", json!([gids[1]])).await;
    rig.call("aria2.unpause", json!([gids[0]])).await;
    let done = rig.until("aria2.tellStatus", json!([gids[0]]), |s| s["status"] == "complete").await;
    assert_eq!(done["files"][0]["uris"][0]["uri"], rig.url("a.bin"));
    rig.call("aria2.unpauseAll", json!([])).await;
    rig.until("aria2.tellStopped", json!([0, 10]), |r| r.as_array().unwrap().len() == 2).await;
    let (_, gone) = rig.post(&json!({"jsonrpc": "2.0", "id": 1, "method": "aria2.tellStatus", "params": [format!("token:{SECRET}"), gids[1]]}), None).await;
    assert_eq!(gone["error"]["code"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn web_pages_need_a_secret() {
    let open = Rig::start("").await;
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "aria2.getVersion"});
    let (status, _) = open.post(&call, Some("https://evil.example")).await;
    assert!(status.contains("403"), "{status}");
    let (status, reply) = open.post(&call, None).await;
    assert!(status.contains("200"));
    assert_eq!(reply["result"]["version"], "1.37.0");
}

/// A minimal WebSocket client: masked text frames out, unmasked frames in.
struct Ws(TcpStream);

impl Ws {
    async fn connect(port: u16) -> Self {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let handshake = "GET /jsonrpc HTTP/1.1\r\nHost: localhost\r\nOrigin: http://ariang.local\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
        stream.write_all(handshake.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        let head = String::from_utf8(head).unwrap();
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        assert!(head.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
        Self(stream)
    }

    async fn send(&mut self, value: &Value) {
        let payload = value.to_string().into_bytes();
        let mask = [0x12, 0x34, 0x56, 0x78];
        let mut frame = vec![0x81];
        if payload.len() < 126 {
            frame.push(0x80 | u8::try_from(payload.len()).unwrap());
        } else {
            frame.push(0x80 | 0x7e);
            frame.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.0.write_all(&frame).await.unwrap();
    }

    async fn recv(&mut self) -> Value {
        let mut head = [0; 2];
        self.0.read_exact(&mut head).await.unwrap();
        let len = match head[1] & 0x7f {
            126 => usize::from(self.0.read_u16().await.unwrap()),
            127 => usize::try_from(self.0.read_u64().await.unwrap()).unwrap(),
            n => usize::from(n),
        };
        let mut payload = vec![0; len];
        self.0.read_exact(&mut payload).await.unwrap();
        serde_json::from_slice(&payload).unwrap()
    }

    /// Reads messages until one satisfies `ok`.
    async fn until(&mut self, ok: impl Fn(&Value) -> bool) -> Value {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let message = self.recv().await;
                if ok(&message) {
                    return message;
                }
            }
        })
        .await
        .expect("timed out on the WebSocket")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn websocket_calls_and_notifications() {
    let rig = Rig::start(SECRET).await;
    let mut ws = Ws::connect(rig.port).await;
    let token = format!("token:{SECRET}");
    ws.send(&json!({"jsonrpc": "2.0", "id": "add", "method": "aria2.addUri", "params": [token, [rig.url("w.bin")]]})).await;
    let reply = ws.until(|m| m["id"] == "add").await;
    let gid = reply["result"].as_str().unwrap().to_owned();
    let is = |method: &'static str, gid: String| {
        move |m: &Value| m["method"] == method && m["params"][0]["gid"] == gid.as_str()
    };
    ws.until(is("aria2.onDownloadStart", gid.clone())).await;
    ws.until(is("aria2.onDownloadComplete", gid.clone())).await;

    let batch = json!([
        {"jsonrpc": "2.0", "id": 1, "method": "aria2.tellStatus", "params": [token, gid, ["status"]]},
        {"jsonrpc": "2.0", "id": 2, "method": "aria2.getGlobalStat", "params": [token]},
    ]);
    ws.send(&batch).await;
    let replies = ws.until(Value::is_array).await;
    assert_eq!(replies[0]["result"]["status"], "complete");
    assert_eq!(replies[1]["result"]["numStopped"], "1");

    let path: PathBuf = rig.dir.path().join("downloads/w.bin");
    assert_eq!(std::fs::metadata(path).unwrap().len(), 2 << 20);
}
