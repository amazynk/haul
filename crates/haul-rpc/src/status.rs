//! Haul's tasks as aria2 status objects (every number is a string, as aria2 sends them).

use std::fmt::Write as _;

use haul_ipc::{CHECKSUM_MISMATCH, Kind, LOGIN_FAILED, LOGIN_NEEDED, State, TaskView};
use haul_types::TaskId;
use serde_json::{Map, Value, json};

/// aria2 GIDs are 16 hex digits.
pub(crate) fn gid(id: TaskId) -> String {
    format!("{:016x}", id.0)
}

pub(crate) fn parse_gid(gid: &str) -> Option<TaskId> {
    (gid.len() <= 16).then(|| u64::from_str_radix(gid, 16).ok().map(TaskId)).flatten()
}

/// aria2's status word.
pub(crate) fn status_word(t: &TaskView) -> &'static str {
    match t.state {
        State::Probing | State::Running | State::Throttled(_) => "active",
        State::Done if t.torrent.as_ref().is_some_and(|s| s.seeding) => "active",
        State::Queued => "waiting",
        State::Paused => "paused",
        State::Done => "complete",
        State::Failed(_) => "error",
    }
}

/// The full status object, trimmed to `keys` when given.
pub(crate) fn status(t: &TaskView, keys: Option<&[String]>) -> Value {
    let size = t.size.unwrap_or(0);
    let dir = t
        .path
        .as_ref()
        .and_then(|p| p.parent())
        .map_or_else(String::new, |d| d.to_string_lossy().into_owned());
    let mut s = Map::new();
    let mut put = |k: &str, v: Value| {
        s.insert(k.to_owned(), v);
    };
    put("gid", gid(t.id).into());
    put("status", status_word(t).into());
    put("totalLength", size.to_string().into());
    put("completedLength", t.done.to_string().into());
    put("downloadSpeed", t.rate.0.to_string().into());
    put("connections", t.connections.to_string().into());
    put("dir", dir.into());
    put("files", files(t));
    put("numPieces", t.torrent.as_ref().map_or(0, |s| s.piece_count).to_string().into());
    put("pieceLength", piece_length(t).to_string().into());
    put("bitfield", bitfield(t).into());
    let up = t.torrent.as_ref().map_or((0, 0), |s| (s.up.0, s.uploaded));
    put("uploadSpeed", up.0.to_string().into());
    put("uploadLength", up.1.to_string().into());
    if let State::Failed(why) = &t.state {
        put("errorCode", error_code(why).into());
        put("errorMessage", why.to_string().into());
    }
    if t.kind == Kind::Torrent {
        let stats = t.torrent.as_ref();
        put("numSeeders", stats.map_or(0, |s| s.seeds).to_string().into());
        put("seeder", stats.is_some_and(|s| s.seeding).to_string().into());
        put("bittorrent", json!({ "info": { "name": t.display_name() } }));
        if let Some(hash) = info_hash(&t.url) {
            put("infoHash", hash.into());
        }
    }
    match keys.filter(|k| !k.is_empty()) {
        Some(keys) => Value::Object(s.into_iter().filter(|(k, _)| keys.contains(k)).collect()),
        None => Value::Object(s),
    }
}

/// aria2 exit codes: 24 authorization failed, 32 checksum failed, 1 anything else.
fn error_code(why: &haul_ipc::Msg) -> &'static str {
    match why.id.as_str() {
        LOGIN_NEEDED | LOGIN_FAILED => "24",
        CHECKSUM_MISMATCH => "32",
        _ => "1",
    }
}

pub(crate) fn files(t: &TaskView) -> Value {
    let uris = json!([{ "uri": t.url, "status": "used" }]);
    if let Some(stats) = t.torrent.as_ref().filter(|s| !s.files.is_empty()) {
        let base = t.path.clone().unwrap_or_default();
        let files: Vec<Value> = stats
            .files
            .iter()
            .enumerate()
            .map(|(i, f)| {
                json!({
                    "index": (i + 1).to_string(),
                    "path": base.join(&f.path).to_string_lossy(),
                    "length": f.size.to_string(),
                    "completedLength": f.done.to_string(),
                    "selected": "true",
                    "uris": [],
                })
            })
            .collect();
        Value::Array(files)
    } else {
        let path = t.path.as_ref().map_or_else(String::new, |p| p.to_string_lossy().into_owned());
        json!([{
            "index": "1",
            "path": path,
            "length": t.size.unwrap_or(0).to_string(),
            "completedLength": t.done.to_string(),
            "selected": "true",
            "uris": uris,
        }])
    }
}

fn piece_length(t: &TaskView) -> u64 {
    match (&t.torrent, t.size) {
        (Some(s), Some(size)) if s.piece_count > 0 => size.div_ceil(u64::from(s.piece_count)),
        _ => 1 << 20,
    }
}

/// aria2's bitfield: hex, most significant bit first. Haul's pieces are LSB first.
fn bitfield(t: &TaskView) -> String {
    let Some(stats) = &t.torrent else {
        return if t.size.is_some_and(|s| s > 0 && t.done >= s) { "80".into() } else { "00".into() };
    };
    stats.pieces.iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{:02x}", b.reverse_bits());
        hex
    })
}

fn info_hash(url: &str) -> Option<String> {
    let start = url.find("urn:btih:")? + "urn:btih:".len();
    Some(url[start..].split('&').next()?.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use haul_types::Rate;

    use super::*;

    #[test]
    fn gids_round_trip() {
        assert_eq!(gid(TaskId(42)), "000000000000002a");
        assert_eq!(parse_gid("000000000000002a"), Some(TaskId(42)));
        assert_eq!(parse_gid("zz"), None);
        assert_eq!(parse_gid("00000000000000000001"), None);
    }

    #[test]
    fn status_object() {
        let t = TaskView {
            id: TaskId(7),
            url: "https://x.org/a.iso".into(),
            size: Some(100),
            done: 40,
            rate: Rate(5),
            connections: 3,
            state: State::Running,
            ..TaskView::default()
        };
        let s = status(&t, None);
        assert_eq!(s["gid"], "0000000000000007");
        assert_eq!(s["status"], "active");
        assert_eq!(s["completedLength"], "40");
        assert_eq!(s["files"][0]["uris"][0]["uri"], "https://x.org/a.iso");
        let keys = ["gid".to_owned(), "status".to_owned()];
        assert_eq!(status(&t, Some(&keys)).as_object().unwrap().len(), 2);
        let failed = TaskView { state: State::Failed(haul_ipc::Msg::new(LOGIN_NEEDED)), ..t };
        assert_eq!(status(&failed, None)["errorCode"], "24");
        assert_eq!(status(&failed, None)["errorMessage"], "Login needed");
    }
}
