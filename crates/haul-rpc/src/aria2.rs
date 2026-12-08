//! aria2's RPC methods, as `AriaNg` and scripts call them, mapped onto Haul's commands.

use std::{collections::HashSet, path::PathBuf, time::Duration};

use base64::Engine as _;
use haul_ipc::{AddRequest, Client, Command, Credentials, HostSettings, Position, Snapshot, State, TaskView};
use haul_types::{Rate, TaskId};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::status::{self, gid, parse_gid, status_word};

/// What aria2 version `AriaNg` is told it talks to; it gates features by it.
const ARIA2_VERSION: &str = "1.37.0";
/// How long an add waits for the new task to show up.
const ADD_WAIT: Duration = Duration::from_secs(5);

pub(crate) const METHODS: &[&str] = &[
    "aria2.addUri",
    "aria2.addTorrent",
    "aria2.addMetalink",
    "aria2.remove",
    "aria2.forceRemove",
    "aria2.pause",
    "aria2.forcePause",
    "aria2.pauseAll",
    "aria2.forcePauseAll",
    "aria2.unpause",
    "aria2.unpauseAll",
    "aria2.tellStatus",
    "aria2.getUris",
    "aria2.getFiles",
    "aria2.getPeers",
    "aria2.getServers",
    "aria2.tellActive",
    "aria2.tellWaiting",
    "aria2.tellStopped",
    "aria2.changePosition",
    "aria2.changeOption",
    "aria2.getOption",
    "aria2.changeGlobalOption",
    "aria2.getGlobalOption",
    "aria2.getGlobalStat",
    "aria2.purgeDownloadResult",
    "aria2.removeDownloadResult",
    "aria2.getVersion",
    "aria2.getSessionInfo",
    "aria2.saveSession",
    "system.multicall",
    "system.listMethods",
    "system.listNotifications",
];

pub(crate) const NOTIFICATIONS: &[&str] = &[
    "aria2.onDownloadStart",
    "aria2.onDownloadPause",
    "aria2.onDownloadStop",
    "aria2.onDownloadComplete",
    "aria2.onDownloadError",
    "aria2.onBtDownloadComplete",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RpcError {
    pub(crate) code: i64,
    pub(crate) message: String,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    fn aria2(message: impl Into<String>) -> Self {
        Self::new(1, message)
    }

    fn params(message: impl Into<String>) -> Self {
        Self::new(-32602, message)
    }

    fn json(&self) -> Value {
        json!({ "code": self.code, "message": self.message })
    }
}

type Result<T> = std::result::Result<T, RpcError>;

/// Answers JSON-RPC requests for one Haul.
#[derive(Debug)]
pub(crate) struct Api {
    client: Client,
    secret: String,
    /// Adds wait in turn, so each finds its own new task.
    adding: Mutex<()>,
}

impl Api {
    pub(crate) fn new(client: Client, secret: String) -> Self {
        Self { client, secret, adding: Mutex::new(()) }
    }

    /// Answers a request body: one call or a batch.
    pub(crate) async fn handle(&self, body: &[u8]) -> Value {
        match serde_json::from_slice::<Value>(body) {
            Ok(Value::Array(calls)) => {
                let mut out = Vec::with_capacity(calls.len());
                for call in calls {
                    out.push(Box::pin(self.one(call)).await);
                }
                Value::Array(out)
            }
            Ok(call) => self.one(call).await,
            Err(_) => reply(&Value::Null, Err(RpcError::new(-32700, "Parse error"))),
        }
    }

    async fn one(&self, call: Value) -> Value {
        let id = call.get("id").cloned().unwrap_or(Value::Null);
        let Some(method) = call.get("method").and_then(Value::as_str) else {
            return reply(&id, Err(RpcError::new(-32600, "Invalid Request")));
        };
        let params = match call.get("params") {
            Some(Value::Array(p)) => p.clone(),
            None | Some(Value::Null) => Vec::new(),
            Some(_) => return reply(&id, Err(RpcError::params("params must be an array"))),
        };
        reply(&id, self.call(method, params).await)
    }

    async fn call(&self, method: &str, params: Vec<Value>) -> Result<Value> {
        match method {
            "system.multicall" => return Box::pin(self.multicall(params)).await,
            "system.listMethods" => return Ok(json!(METHODS)),
            "system.listNotifications" => return Ok(json!(NOTIFICATIONS)),
            _ => {}
        }
        let mut p = Params(self.authorize(params)?.into_iter());
        match method.strip_prefix("aria2.").unwrap_or_default() {
            "addUri" => self.add_uri(&mut p).await,
            "addTorrent" => self.add_torrent(&mut p).await,
            "addMetalink" => self.add_metalink(&mut p).await,
            "remove" | "forceRemove" | "removeDownloadResult" => {
                let id = self.task_id(&p.string()?)?;
                self.send(Command::Remove { id, delete_file: false })?;
                Ok(if method.ends_with("Result") { "OK".into() } else { gid(id).into() })
            }
            "pause" | "forcePause" => {
                let id = self.task_id(&p.string()?)?;
                self.send(Command::Pause(id))?;
                Ok(gid(id).into())
            }
            "unpause" => {
                let id = self.task_id(&p.string()?)?;
                self.send(Command::Resume(id))?;
                Ok(gid(id).into())
            }
            "pauseAll" | "forcePauseAll" => self.send(Command::PauseAll).map(|()| "OK".into()),
            "unpauseAll" => self.send(Command::ResumeAll).map(|()| "OK".into()),
            "tellStatus" => {
                let task = self.task(&p.string()?)?;
                let keys = p.keys();
                Ok(status::status(&task, keys.as_deref()))
            }
            "getUris" => {
                let task = self.task(&p.string()?)?;
                Ok(json!([{ "uri": task.url, "status": "used" }]))
            }
            "getFiles" => Ok(status::files(&self.task(&p.string()?)?)),
            "getPeers" | "getServers" => {
                self.task(&p.string()?)?;
                Ok(json!([]))
            }
            "tellActive" => {
                let keys = p.keys();
                Ok(self.list(|t| status_word(t) == "active", 0, i64::MAX, keys.as_deref()))
            }
            "tellWaiting" | "tellStopped" => {
                let (offset, num) = (p.int()?, p.int()?);
                let keys = p.keys();
                let wanted: &[&str] =
                    if method.ends_with("Waiting") { &["waiting", "paused"] } else { &["complete", "error"] };
                Ok(self.list(|t| wanted.contains(&status_word(t)), offset, num, keys.as_deref()))
            }
            "changePosition" => {
                let id = self.task_id(&p.string()?)?;
                let (pos, how) = (p.int()?, p.string()?);
                self.change_position(id, pos, &how)
            }
            "changeOption" => {
                let id = self.task_id(&p.string()?)?;
                let options = p.object();
                if let Some(limit) = options.get("max-download-limit") {
                    self.send(Command::SetTaskLimit { id, limit: speed(limit)? })?;
                }
                Ok("OK".into())
            }
            "getOption" => {
                let task = self.task(&p.string()?)?;
                let settings = self.client.peek(|s| s.totals.settings.clone());
                Ok(task_options(&task, &settings))
            }
            "changeGlobalOption" => self.change_global(&p.object()).map(|()| "OK".into()),
            "getGlobalOption" => Ok(self.client.peek(global_options)),
            "getGlobalStat" => Ok(self.client.peek(global_stat)),
            "purgeDownloadResult" => {
                let stopped: Vec<TaskId> = self.client.peek(|s| {
                    s.tasks
                        .iter()
                        .filter(|t| matches!(status_word(t), "complete" | "error"))
                        .map(|t| t.id)
                        .collect()
                });
                for id in stopped {
                    self.send(Command::Remove { id, delete_file: false })?;
                }
                Ok("OK".into())
            }
            "getVersion" => Ok(json!({
                "version": ARIA2_VERSION,
                "enabledFeatures": ["BitTorrent", "HTTPS", "Metalink", "Message Digest", "Async DNS"],
                "haul": env!("CARGO_PKG_VERSION"),
            })),
            "getSessionInfo" => Ok(json!({ "sessionId": format!("{:040x}", std::process::id()) })),
            "saveSession" => Ok("OK".into()),
            "shutdown" | "forceShutdown" => Err(RpcError::aria2("Haul can't be shut down over RPC")),
            _ => Err(RpcError::new(-32601, format!("Method not found: {method}"))),
        }
    }

    async fn add_uri(&self, p: &mut Params) -> Result<Value> {
        let uris = p.strings()?;
        let options = p.object();
        let position = p.position();
        let (first, mirrors) = uris.split_first().ok_or_else(|| RpcError::params("no URI"))?;
        let request = AddRequest { url: first.clone(), mirrors: mirrors.to_vec(), ..request(&options)? };
        let ids = self.add(vec![request], position, &options).await?;
        Ok(gid(ids[0]).into())
    }

    async fn add_torrent(&self, p: &mut Params) -> Result<Value> {
        let torrent = decode(&p.string()?)?;
        let _web_seeds = p.next();
        let options = p.object();
        let position = p.position();
        let request =
            AddRequest { url: "upload.torrent".into(), torrent: Some(torrent), ..request(&options)? };
        let ids = self.add(vec![request], position, &options).await?;
        Ok(gid(ids[0]).into())
    }

    /// Every file the Metalink describes becomes a download; returns their GIDs.
    async fn add_metalink(&self, p: &mut Params) -> Result<Value> {
        let document = decode(&p.string()?)?;
        let options = p.object();
        let position = p.position();
        let metalink =
            haul_metalink::parse(&document).map_err(|e| RpcError::aria2(format!("bad Metalink: {e}")))?;
        let base = request(&options)?;
        let requests: Vec<_> = metalink
            .files
            .into_iter()
            .filter_map(|f| {
                let (url, mirrors) = f.urls.split_first()?;
                Some(AddRequest {
                    url: url.clone(),
                    mirrors: mirrors.to_vec(),
                    name: Some(f.name.clone()).filter(|n| !n.is_empty()),
                    checksum: f.checksum.clone(),
                    ..base.clone()
                })
            })
            .collect();
        if requests.is_empty() {
            return Err(RpcError::aria2("the Metalink lists no usable URLs"));
        }
        let ids = self.add(requests, position, &options).await?;
        Ok(ids.into_iter().map(gid).collect())
    }

    async fn multicall(&self, params: Vec<Value>) -> Result<Value> {
        // Some clients put a token first here too; each call carries its own.
        let calls = params.into_iter().find_map(|v| v.as_array().cloned()).unwrap_or_default();
        let mut out = Vec::with_capacity(calls.len());
        for call in calls {
            let method = call.get("methodName").and_then(Value::as_str).unwrap_or_default().to_owned();
            let params = call.get("params").and_then(Value::as_array).cloned().unwrap_or_default();
            let result = if method == "system.multicall" {
                Err(RpcError::aria2("nested multicall"))
            } else {
                Box::pin(self.call(&method, params)).await
            };
            out.push(match result {
                Ok(v) => json!([v]),
                Err(e) => e.json(),
            });
        }
        Ok(Value::Array(out))
    }

    /// Checks and removes the `token:` parameter.
    fn authorize(&self, mut params: Vec<Value>) -> Result<Vec<Value>> {
        let token =
            params.first().and_then(Value::as_str).and_then(|t| t.strip_prefix("token:")).map(str::to_owned);
        if token.is_some() {
            params.remove(0);
        }
        if self.secret.is_empty() || token.is_some_and(|t| same(t.as_bytes(), self.secret.as_bytes())) {
            Ok(params)
        } else {
            Err(RpcError::aria2("Unauthorized"))
        }
    }

    fn send(&self, command: Command) -> Result<()> {
        self.client.send(command).map_err(|_| RpcError::aria2("Haul is shutting down"))
    }

    fn task_id(&self, gid: &str) -> Result<TaskId> {
        self.task(gid).map(|t| t.id)
    }

    fn task(&self, gid: &str) -> Result<TaskView> {
        let id = parse_gid(gid).ok_or_else(|| RpcError::aria2(format!("GID {gid} is not found")))?;
        self.client
            .peek(|s| s.tasks.iter().find(|t| t.id == id).cloned())
            .ok_or_else(|| RpcError::aria2(format!("GID {gid} is not found")))
    }

    /// Adds the requests and returns their tasks' ids, in order (an existing task for a link
    /// that was already in the list).
    async fn add(
        &self,
        requests: Vec<AddRequest>,
        position: Option<usize>,
        options: &Map<String, Value>,
    ) -> Result<Vec<TaskId>> {
        let _turn = self.adding.lock().await;
        let mut client = self.client.clone();
        let before: HashSet<TaskId> = client.latest().tasks.iter().map(|t| t.id).collect();
        for request in &requests {
            self.send(Command::Add(request.clone()))?;
        }
        let deadline = tokio::time::Instant::now() + ADD_WAIT;
        let mut fresh: Vec<TaskId> = loop {
            let snap = client.latest();
            let fresh: Vec<_> = snap.tasks.iter().map(|t| t.id).filter(|id| !before.contains(id)).collect();
            let known =
                requests.iter().filter(|r| r.torrent.is_none() && find_url(&snap, &r.url).is_some()).count();
            let settled =
                fresh.len() >= requests.len() || (known > 0 && fresh.len() + known >= requests.len());
            if settled || !matches!(tokio::time::timeout_at(deadline, client.changed()).await, Ok(Ok(()))) {
                break fresh;
            }
        };
        fresh.sort_unstable();
        let snap = client.latest();
        let mut unused = fresh.iter().copied();
        let ids: Vec<TaskId> = requests
            .iter()
            .filter_map(|r| match r.torrent {
                Some(_) => unused.next(),
                None => find_url(&snap, &r.url).or_else(|| unused.next()),
            })
            .collect();
        if ids.len() < requests.len() {
            return Err(RpcError::aria2("Haul didn't take the download"));
        }
        if let Some(limit) = options.get("max-download-limit").map(speed).transpose()?.flatten() {
            ids.iter().try_for_each(|&id| self.send(Command::SetTaskLimit { id, limit: Some(limit) }))?;
        }
        if let Some(position) = position {
            let waiting: Vec<TaskId> = snap
                .tasks
                .iter()
                .filter(|t| matches!(t.state, State::Queued | State::Paused) && !ids.contains(&t.id))
                .map(|t| t.id)
                .collect();
            let to = waiting.get(position).map_or(Position::Bottom, |&id| Position::Before(id));
            self.send(Command::Reorder { ids: ids.clone(), to })?;
        }
        Ok(ids)
    }

    fn list(
        &self,
        keep: impl Fn(&TaskView) -> bool,
        offset: i64,
        num: i64,
        keys: Option<&[String]>,
    ) -> Value {
        self.client.peek(|s| {
            let tasks: Vec<&TaskView> = s.tasks.iter().filter(|t| keep(t)).collect();
            Value::Array(page(&tasks, offset, num).into_iter().map(|t| status::status(t, keys)).collect())
        })
    }

    fn change_position(&self, id: TaskId, pos: i64, how: &str) -> Result<Value> {
        let waiting: Vec<TaskId> = self.client.peek(|s| {
            s.tasks
                .iter()
                .filter(|t| matches!(t.state, State::Queued | State::Paused))
                .map(|t| t.id)
                .collect()
        });
        let current = waiting
            .iter()
            .position(|&w| w == id)
            .ok_or_else(|| RpcError::aria2("the download isn't waiting"))?;
        let last = i64::try_from(waiting.len()).unwrap_or(i64::MAX) - 1;
        let base = match how {
            "POS_SET" => 0,
            "POS_CUR" => i64::try_from(current).unwrap_or(0),
            "POS_END" => last,
            _ => return Err(RpcError::params(format!("bad position mode {how}"))),
        };
        let target = usize::try_from((base + pos).clamp(0, last.max(0))).unwrap_or(0);
        let others: Vec<TaskId> = waiting.into_iter().filter(|&w| w != id).collect();
        let to = others.get(target).map_or(Position::Bottom, |&o| Position::Before(o));
        self.send(Command::Reorder { ids: vec![id], to })?;
        Ok(target.into())
    }

    fn change_global(&self, options: &Map<String, Value>) -> Result<()> {
        if let Some(limit) = options.get("max-overall-download-limit") {
            self.send(Command::SetLimit(speed(limit)?))?;
        }
        let mut settings = self.client.peek(|s| s.totals.settings.clone());
        let before = settings.clone();
        if let Some(n) = options.get("max-concurrent-downloads") {
            settings.max_active = number(n)?.max(1);
            settings.auto_active = false;
        }
        if let Some(n) = options.get("max-connection-per-server").or_else(|| options.get("split")) {
            settings.max_connections = number(n)?.max(1);
            settings.auto_connections = false;
        }
        if let Some(dir) = options.get("dir").and_then(Value::as_str) {
            settings.download_dir = PathBuf::from(dir);
        }
        if let Some(ratio) = options.get("seed-ratio") {
            let ratio: f32 = text(ratio).parse().map_err(|_| RpcError::params("bad seed-ratio"))?;
            settings.seed_ratio = Some(ratio.max(0.0));
        }
        if settings != before {
            self.send(Command::Configure(settings))?;
        }
        Ok(())
    }
}

fn reply(id: &Value, result: Result<Value>) -> Value {
    match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": e.json() }),
    }
}

fn find_url(snap: &Snapshot, url: &str) -> Option<TaskId> {
    snap.tasks.iter().filter(|t| t.url == url).map(|t| t.id).max()
}

/// aria2's paging: a negative offset counts from the end and walks backwards.
fn page<'a>(tasks: &[&'a TaskView], offset: i64, num: i64) -> Vec<&'a TaskView> {
    let num = usize::try_from(num.max(0)).unwrap_or(usize::MAX);
    if offset >= 0 {
        let skip = usize::try_from(offset).unwrap_or(usize::MAX);
        return tasks.iter().skip(skip).take(num).copied().collect();
    }
    let from_end = usize::try_from(-offset).unwrap_or(usize::MAX);
    let Some(start) = tasks.len().checked_sub(from_end) else { return Vec::new() };
    tasks[..=start].iter().rev().take(num).copied().collect()
}

/// The per-download options aria2 accepts that Haul honours.
fn request(options: &Map<String, Value>) -> Result<AddRequest> {
    let mut r = AddRequest {
        dir: options.get("dir").and_then(Value::as_str).filter(|d| !d.is_empty()).map(PathBuf::from),
        name: options.get("out").and_then(Value::as_str).filter(|n| !n.is_empty()).map(str::to_owned),
        paused: options.get("pause").is_some_and(|p| text(p) == "true"),
        via: Some(haul_ipc::Via::Rpc),
        ..AddRequest::default()
    };
    let headers: Vec<String> = match options.get("header") {
        Some(Value::Array(list)) => list.iter().map(text).collect(),
        Some(one) => vec![text(one)],
        None => Vec::new(),
    };
    r.headers = headers
        .iter()
        .filter_map(|h| h.split_once(':'))
        .map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned()))
        .collect();
    if let Some(referer) = options.get("referer").map(text).filter(|r| !r.is_empty() && r != "*") {
        r.headers.push(("Referer".into(), referer.clone()));
        r.referrer = Some(referer);
    }
    if let Some(checksum) = options.get("checksum").map(text) {
        r.checksum = Some(checksum.parse().map_err(|_| RpcError::params("bad checksum"))?);
    }
    if let (Some(user), Some(password)) = (options.get("http-user"), options.get("http-passwd")) {
        r.credentials = Some(Credentials::new(text(user), text(password)));
    }
    Ok(r)
}

fn task_options(task: &TaskView, settings: &HostSettings) -> Value {
    let dir = task
        .path
        .as_ref()
        .and_then(|p| p.parent())
        .map_or_else(|| settings.download_dir.clone(), ToOwned::to_owned);
    json!({
        "dir": dir.to_string_lossy(),
        "out": task.name.clone().unwrap_or_default(),
        "max-download-limit": task.speed_limit.map_or(0, |r| r.0).to_string(),
        "max-connection-per-server": connections(settings).to_string(),
        "split": connections(settings).to_string(),
    })
}

/// The per-file connection ceiling in effect.
fn connections(settings: &HostSettings) -> u32 {
    if settings.auto_connections { haul_ipc::AUTO_CONNECTIONS } else { settings.max_connections }
}

fn global_options(s: &Snapshot) -> Value {
    let settings = &s.totals.settings;
    json!({
        "dir": settings.download_dir.to_string_lossy(),
        "max-concurrent-downloads": s.totals.active_limit.max(1).to_string(),
        "max-overall-download-limit": s.totals.limit.map_or(0, |r| r.0).to_string(),
        "max-overall-upload-limit": "0",
        "max-connection-per-server": connections(settings).to_string(),
        "split": connections(settings).to_string(),
        "seed-ratio": settings.seed_ratio.map_or_else(|| "0.0".to_owned(), |r| format!("{r:.1}")),
        "continue": "true",
    })
}

fn global_stat(s: &Snapshot) -> Value {
    let count = |w: &[&str]| s.tasks.iter().filter(|t| w.contains(&status_word(t))).count().to_string();
    let stopped = count(&["complete", "error"]);
    json!({
        "downloadSpeed": s.totals.down.0.to_string(),
        "uploadSpeed": s.totals.up.0.to_string(),
        "numActive": count(&["active"]),
        "numWaiting": count(&["waiting", "paused"]),
        "numStopped": stopped,
        "numStoppedTotal": stopped,
    })
}

/// aria2 speeds: bytes, or with a `K` or `M` suffix; 0 is unlimited.
fn speed(v: &Value) -> Result<Option<Rate>> {
    let s = text(v);
    let s = s.trim();
    let (digits, unit) = match s.char_indices().last() {
        Some((i, c)) if c.eq_ignore_ascii_case(&'k') => (&s[..i], 1024),
        Some((i, c)) if c.eq_ignore_ascii_case(&'m') => (&s[..i], 1 << 20),
        _ => (s, 1),
    };
    let n: u64 = digits.trim().parse().map_err(|_| RpcError::params(format!("bad speed {s}")))?;
    Ok((n > 0).then(|| Rate(n.saturating_mul(unit))))
}

fn number(v: &Value) -> Result<u32> {
    text(v).trim().parse().map_err(|_| RpcError::params(format!("expected a number, got {v}")))
}

/// aria2 option values are strings, but clients sometimes send numbers.
fn text(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
}

fn decode(b64: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|_| RpcError::params("expected base64"))
}

/// Compares without stopping at the first difference.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Positional parameters, read in order.
struct Params(std::vec::IntoIter<Value>);

impl Params {
    fn next(&mut self) -> Option<Value> {
        self.0.next()
    }

    fn string(&mut self) -> Result<String> {
        match self.next() {
            Some(Value::String(s)) => Ok(s),
            other => Err(RpcError::params(format!("expected a string, got {other:?}"))),
        }
    }

    fn strings(&mut self) -> Result<Vec<String>> {
        match self.next() {
            Some(Value::Array(list)) => Ok(list.iter().map(text).collect()),
            other => Err(RpcError::params(format!("expected a list, got {other:?}"))),
        }
    }

    fn int(&mut self) -> Result<i64> {
        match self.next() {
            Some(Value::Number(n)) => n.as_i64().ok_or_else(|| RpcError::params("expected an integer")),
            Some(Value::String(s)) => s.parse().map_err(|_| RpcError::params("expected an integer")),
            other => Err(RpcError::params(format!("expected an integer, got {other:?}"))),
        }
    }

    fn object(&mut self) -> Map<String, Value> {
        match self.next() {
            Some(Value::Object(o)) => o,
            _ => Map::new(),
        }
    }

    fn position(&mut self) -> Option<usize> {
        self.next().and_then(|v| v.as_u64()).and_then(|n| usize::try_from(n).ok())
    }

    fn keys(&mut self) -> Option<Vec<String>> {
        match self.next() {
            Some(Value::Array(keys)) => Some(keys.iter().map(text).collect()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speeds() {
        assert_eq!(speed(&json!("0")).unwrap(), None);
        assert_eq!(speed(&json!("500K")).unwrap(), Some(Rate(512_000)));
        assert_eq!(speed(&json!("2M")).unwrap(), Some(Rate(2 << 20)));
        assert_eq!(speed(&json!(1000)).unwrap(), Some(Rate(1000)));
        assert!(speed(&json!("fast")).is_err());
    }

    #[test]
    fn pages_like_aria2() {
        let tasks: Vec<TaskView> =
            (1..=5).map(|i| TaskView { id: TaskId(i), ..TaskView::default() }).collect();
        let refs: Vec<&TaskView> = tasks.iter().collect();
        let ids = |v: Vec<&TaskView>| v.iter().map(|t| t.id.0).collect::<Vec<_>>();
        assert_eq!(ids(page(&refs, 1, 2)), [2, 3]);
        assert_eq!(ids(page(&refs, -1, 2)), [5, 4]);
        assert_eq!(ids(page(&refs, -5, 9)), [1]);
        assert_eq!(ids(page(&refs, -6, 9)), Vec::<u64>::new());
        assert_eq!(ids(page(&refs, 9, 9)), Vec::<u64>::new());
    }

    #[test]
    fn options_become_requests() {
        let options = json!({
            "dir": "/d", "out": "x.iso", "header": ["Cookie: a=b"], "referer": "https://r.example/",
            "checksum": "sha-256=e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855", "pause": "true"
        });
        let r = request(options.as_object().unwrap()).unwrap();
        assert_eq!(r.dir, Some(PathBuf::from("/d")));
        assert_eq!(r.name.as_deref(), Some("x.iso"));
        assert!(r.paused && r.checksum.is_some());
        assert_eq!(
            r.headers,
            [("Cookie".into(), "a=b".into()), ("Referer".into(), "https://r.example/".into())]
        );
    }
}
