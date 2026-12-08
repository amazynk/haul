use std::{collections::HashMap, io, path::PathBuf};

use haul_ipc::Msg;
use haul_types::{Checksum, Credentials, MediaSpec, TaskId};
use redb::{ReadableDatabase, ReadableTable, TableDefinition, TableError};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{Store, decode};

const TASKS: TableDefinition<&str, &[u8]> = TableDefinition::new("tasks");
const COUNTERS: TableDefinition<&str, u64> = TableDefinition::new("counters");
const NEXT_TASK: &str = "next_task";
const ORDER: &str = "task_order";

/// A download in the host's list, as it survives a restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: TaskId,
    pub url: String,
    pub dir: PathBuf,
    /// Session headers remain available to the live transfer. Older records may still contain them.
    #[serde(serialize_with = "persistent_headers")]
    pub headers: Vec<(String, String)>,
    pub name: Option<String>,
    pub status: TaskStatus,
    pub size: Option<u64>,
    /// Unix seconds.
    pub added_at: u64,
    pub path: Option<PathBuf>,
    /// Unix seconds; set when Done.
    #[serde(default)]
    pub finished_at: Option<u64>,
    /// More URLs of the same file.
    #[serde(default)]
    pub mirrors: Vec<String>,
    #[serde(default)]
    pub checksum: Option<Checksum>,
    /// A login kept in the record itself by older versions; read only so the host can move it
    /// to the vault, and never written.
    #[serde(default, skip_serializing)]
    pub credentials: Option<Credentials>,
    /// The task has its own login in the vault, under [`task_login`](crate::task_login).
    #[serde(default)]
    pub login_saved: bool,
    /// `url` is a Metalink document; the task downloads the file at this index in it.
    #[serde(default)]
    pub metalink_file: Option<u32>,
    /// Whether the finished file matched `checksum`.
    #[serde(default)]
    pub verified: Option<bool>,
    /// A streaming video: `url` is its manifest.
    #[serde(default)]
    pub media: Option<MediaSpec>,
}

fn session_header(name: &str) -> bool {
    ["cookie", "cookie2", "authorization", "proxy-authorization", "set-cookie", "set-cookie2"]
        .iter()
        .any(|key| name.trim().eq_ignore_ascii_case(key))
}

fn persistent_headers<S: Serializer>(headers: &[(String, String)], s: S) -> Result<S::Ok, S::Error> {
    s.collect_seq(headers.iter().filter(|(name, _)| !session_header(name)))
}

impl TaskRecord {
    /// Removes session headers left by older versions. Returns whether the record needs rewriting.
    pub fn clear_stored_session_headers(&mut self) -> bool {
        let before = self.headers.len();
        self.headers.retain(|(name, _)| !session_header(name));
        self.headers.len() != before
    }
}

/// Running tasks are stored as `Queued`, so they restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskStatus {
    Queued,
    Paused,
    Done,
    /// Why; a reason older versions saved as text reads as the message it is now.
    Failed(#[serde(deserialize_with = "failure")] Msg),
}

fn failure<'de, D: Deserializer<'de>>(d: D) -> Result<Msg, D::Error> {
    Msg::deserialize(d).map(Msg::upgraded)
}

/// Zero-padded so the table's key order is id order.
fn key(id: TaskId) -> String {
    format!("{:020}", id.0)
}

impl Store {
    /// Every task in queue order (see `save_order`), then oldest first; unreadable records are
    /// skipped.
    pub fn tasks(&self) -> io::Result<Vec<TaskRecord>> {
        let mut tasks = self.tasks_by_id()?;
        let order: Vec<TaskId> = self.setting(ORDER)?.unwrap_or_default();
        let rank: HashMap<_, _> = order.into_iter().enumerate().map(|(i, id)| (id, i)).collect();
        tasks.sort_by_key(|t| rank.get(&t.id).copied().unwrap_or(usize::MAX));
        Ok(tasks)
    }

    /// Remembers the queue order; ids missing from it sort last.
    pub fn save_order(&self, ids: &[TaskId]) -> io::Result<()> {
        self.set_setting(ORDER, &ids)
    }

    fn tasks_by_id(&self) -> io::Result<Vec<TaskRecord>> {
        let txn = self.db.begin_read().map_err(io::Error::other)?;
        let table = match txn.open_table(TASKS) {
            Ok(t) => t,
            Err(TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(io::Error::other(e)),
        };
        let mut tasks = Vec::new();
        for entry in table.iter().map_err(io::Error::other)? {
            let (_, value) = entry.map_err(io::Error::other)?;
            tasks.extend(decode::<TaskRecord>(value.value()));
        }
        Ok(tasks)
    }

    pub fn save_task(&self, task: &TaskRecord) -> io::Result<()> {
        self.put(TASKS, &key(task.id), task)
    }

    pub fn remove_task(&self, id: TaskId) -> io::Result<()> {
        self.delete(TASKS, &key(id))
    }

    /// A fresh id, never handed out before.
    pub fn next_task_id(&self) -> io::Result<TaskId> {
        let txn = self.db.begin_write().map_err(io::Error::other)?;
        let id = {
            let mut table = txn.open_table(COUNTERS).map_err(io::Error::other)?;
            let id = table.get(NEXT_TASK).map_err(io::Error::other)?.map_or(1, |v| v.value());
            table.insert(NEXT_TASK, id + 1).map_err(io::Error::other)?;
            id
        };
        txn.commit().map_err(io::Error::other)?;
        Ok(TaskId(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: u64, status: TaskStatus) -> TaskRecord {
        TaskRecord {
            id: TaskId(id),
            url: format!("https://x/{id}"),
            dir: PathBuf::from("/tmp"),
            headers: vec![("User-Agent".into(), "Haul".into())],
            name: None,
            status,
            size: Some(10),
            added_at: 1,
            path: None,
            finished_at: None,
            mirrors: Vec::new(),
            checksum: None,
            credentials: None,
            login_saved: false,
            metalink_file: None,
            verified: None,
            media: None,
        }
    }

    #[test]
    fn session_headers_are_live_only_and_legacy_records_can_be_cleaned() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.redb")).unwrap();
        let mut task = record(1, TaskStatus::Queued);
        let kept = task.headers.clone();
        for name in ["cOoKiE", "Cookie2", "AUTHORIZATION", "Proxy-Authorization", "Set-Cookie"] {
            task.headers.push((name.into(), "session-secret".into()));
        }
        store.save_task(&task).unwrap();
        assert_eq!(store.tasks().unwrap()[0].headers, kept);
        let mut legacy = serde_json::to_value(&task).unwrap();
        assert!(!legacy.to_string().contains("session-secret"));
        legacy["headers"] = serde_json::json!(task.headers);
        let mut loaded: TaskRecord = serde_json::from_value(legacy).unwrap();
        assert_eq!(task.headers, loaded.headers);
        assert!(loaded.clear_stored_session_headers());
        assert_eq!(loaded.headers, kept);
        assert!(!loaded.clear_stored_session_headers());
    }

    #[test]
    fn plain_logins_are_read_but_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.redb")).unwrap();
        let mut old = record(1, TaskStatus::Queued);
        old.credentials = Some(Credentials::new("u", "p"));
        let mut json = serde_json::to_value(&old).unwrap();
        assert!(json.get("credentials").is_none());
        json["credentials"] = serde_json::json!({ "user": "u", "password": "p" });
        let legacy: TaskRecord = serde_json::from_value(json).unwrap();
        assert_eq!(legacy.credentials, Some(Credentials::new("u", "p")));
        store.save_task(&legacy).unwrap();
        assert_eq!(store.tasks().unwrap()[0].credentials, None);
    }

    /// Older versions saved failure reasons as English text: they still load, as messages.
    /// These are every kind of reason they could save (the host's constants, the engine's,
    /// haul-media's and yt-dlp's errors); a torrent's are mapped by the host, which knows the
    /// task is one.
    #[test]
    fn failure_reasons_saved_as_text_load() {
        use haul_ipc::msg::TEXT;

        let mut json = serde_json::to_value(record(1, TaskStatus::Queued)).unwrap();
        for (old, id) in [
            // The host's own reasons, word for word.
            ("login needed", haul_ipc::LOGIN_NEEDED),
            ("login failed", haul_ipc::LOGIN_FAILED),
            ("already downloaded", haul_ipc::DUPLICATE),
            ("flagged by the virus scanner", haul_ipc::INFECTED),
            ("key passphrase needed", haul_ipc::KEY_PASSPHRASE_NEEDED),
            ("checksum mismatch", haul_ipc::CHECKSUM_MISMATCH),
            ("BitTorrent isn't available", haul_ipc::NO_TORRENTS),
            ("this page needs yt-dlp, which isn't installed", "ytdlp-missing"),
            // The engine's errors, with their causes.
            ("server returned HTTP 401", haul_ipc::LOGIN_NEEDED),
            ("server returned HTTP 403", "download-forbidden"),
            ("server returned HTTP 404", "download-not-found"),
            ("server returned HTTP 410", "download-gone"),
            ("server returned HTTP 503", "download-server-error"),
            ("server returned HTTP 418", "download-http-status"),
            ("server is rate limiting (HTTP 429)", "download-throttled"),
            ("remote file changed", "download-changed"),
            ("connection closed", "download-connection-lost"),
            ("response ended early", "download-connection-lost"),
            ("no data received for too long", "download-timeout"),
            ("too many redirects", "download-redirects"),
            ("tcp connect error: Connection refused (os error 111)", "download-refused"),
            ("dns error: failed to lookup address information: Name or service not known", "download-dns"),
            ("tcp connect error: Network is unreachable (os error 101)", "download-unreachable"),
            ("invalid peer certificate: UnknownIssuer", "download-tls"),
            ("sftp.example.org is not a known host (key SHA256:x)", "download-host-key"),
            ("disk: No space left on device (os error 28)", "download-disk-full"),
            ("disk: Permission denied (os error 13)", "download-no-permission"),
            // haul-media's: a stream's HTTP errors name the link, then DRM, ffmpeg and yt-dlp.
            ("server returned HTTP 404 (https://cdn.example/v/index.m3u8)", "download-not-found"),
            (
                "this video is DRM-protected (DASH ContentProtection); Haul doesn't download protected streams",
                "ytdlp-drm",
            ),
            ("DASH video needs ffmpeg, which isn't installed", "download-needs-ffmpeg"),
            (
                "ffmpeg failed: exit status: 1: Invalid data found when processing input",
                "download-ffmpeg-failed",
            ),
            (
                "yt-dlp: ERROR: [youtube] abc: Private video. Sign in if you've been granted access",
                "ytdlp-private",
            ),
            ("yt-dlp: ERROR: Unsupported URL: https://example.com/", "ytdlp-unsupported-url"),
            ("yt-dlp: ERROR: [generic] x: HTTP Error 429: Too Many Requests", "ytdlp-rate-limited"),
            ("yt-dlp: ERROR: something new", "ytdlp-failed"),
            // No id now either: new versions show these as the error's words too.
            ("stopped", TEXT),
            ("internal: segment task panicked", TEXT),
            ("server ignored the byte range", TEXT),
            ("disk: piece 3 keeps failing verification", TEXT),
            ("not an HLS playlist", TEXT),
            ("bad MPD: unexpected end of input", TEXT),
            ("something odd", TEXT),
        ] {
            json["status"] = serde_json::json!({ "Failed": old });
            let task: TaskRecord = serde_json::from_value(json.clone()).unwrap();
            let TaskStatus::Failed(why) = task.status else { panic!("{old}: not failed") };
            assert_eq!(why.id, id, "{old}");
            if id != TEXT {
                assert!(haul_ipc::msg::english(id).is_some(), "{id} isn't in the table");
            }
        }
        // What the messages keep from the words.
        json["status"] = serde_json::json!({ "Failed": "DASH video needs ffmpeg, which isn't installed" });
        let task: TaskRecord = serde_json::from_value(json.clone()).unwrap();
        let TaskStatus::Failed(why) = task.status else { panic!("not failed") };
        assert_eq!(why.render_en(), "DASH video needs ffmpeg, which isn't installed");
        json["status"] = serde_json::json!({ "Failed": "ffmpeg failed: exit status: 1" });
        let task: TaskRecord = serde_json::from_value(json.clone()).unwrap();
        let TaskStatus::Failed(why) = task.status else { panic!("not failed") };
        assert_eq!(why.arg("error"), Some("exit status: 1"));
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.redb")).unwrap();
        let why = haul_ipc::Failure::Server(503).msg().with("error", "server returned HTTP 503");
        store.save_task(&record(1, TaskStatus::Failed(why.clone()))).unwrap();
        assert_eq!(store.tasks().unwrap()[0].status, TaskStatus::Failed(why));
    }

    #[test]
    fn tasks_survive_reopen_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.redb");
        let store = Store::open(&path).unwrap();
        assert_eq!(store.tasks().unwrap(), vec![]);
        let ids: Vec<_> = (0..11).map(|_| store.next_task_id().unwrap()).collect();
        assert_eq!(ids.first(), Some(&TaskId(1)));
        for id in ids.iter().rev() {
            store.save_task(&record(id.0, TaskStatus::Queued)).unwrap();
        }
        store.save_task(&record(2, TaskStatus::Failed(Msg::text("boom")))).unwrap();
        store.remove_task(TaskId(3)).unwrap();
        drop(store);

        let store = Store::open(&path).unwrap();
        let tasks = store.tasks().unwrap();
        let order: Vec<_> = tasks.iter().map(|t| t.id.0).collect();
        assert_eq!(order, [1, 2, 4, 5, 6, 7, 8, 9, 10, 11]);
        assert_eq!(tasks[1], record(2, TaskStatus::Failed(Msg::text("boom"))));
        assert_eq!(store.next_task_id().unwrap(), TaskId(12));

        store.save_order(&[TaskId(5), TaskId(1)]).unwrap();
        let order: Vec<_> = store.tasks().unwrap().iter().map(|t| t.id.0).collect();
        assert_eq!(order, [5, 1, 2, 4, 6, 7, 8, 9, 10, 11]);
    }
}
