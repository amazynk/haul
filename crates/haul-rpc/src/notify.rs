//! aria2's `WebSocket` notifications, from changes between snapshots.

use std::collections::HashMap;

use haul_ipc::{Kind, Snapshot, State};
use haul_types::TaskId;
use serde_json::{Value, json};

use crate::status::gid;

/// Notifications for what changed from `before` to `after`.
pub(crate) fn changes(before: &Snapshot, after: &Snapshot) -> Vec<Value> {
    let old: HashMap<TaskId, &State> = before.tasks.iter().map(|t| (t.id, &t.state)).collect();
    let mut out = Vec::new();
    for task in &after.tasks {
        let was = old.get(&task.id).copied();
        let event = match (&task.state, was) {
            (s, Some(w)) if same_kind(s, w) => None,
            (State::Probing | State::Running | State::Throttled(_), Some(w)) if active(w) => None,
            (State::Probing | State::Running | State::Throttled(_), _) => Some("aria2.onDownloadStart"),
            (State::Paused, Some(_)) => Some("aria2.onDownloadPause"),
            (State::Done, Some(_)) if task.kind == Kind::Torrent => Some("aria2.onBtDownloadComplete"),
            (State::Done, Some(_)) => Some("aria2.onDownloadComplete"),
            (State::Failed(_), Some(_)) => Some("aria2.onDownloadError"),
            _ => None,
        };
        if let Some(method) = event {
            out.push(notification(method, task.id));
        }
    }
    let now: Vec<TaskId> = after.tasks.iter().map(|t| t.id).collect();
    for (&id, _) in old.iter().filter(|(id, _)| !now.contains(id)) {
        out.push(notification("aria2.onDownloadStop", id));
    }
    out
}

fn notification(method: &str, id: TaskId) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": [{ "gid": gid(id) }] })
}

fn active(s: &State) -> bool {
    matches!(s, State::Probing | State::Running | State::Throttled(_))
}

fn same_kind(a: &State, b: &State) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b)
}

#[cfg(test)]
mod tests {
    use haul_ipc::TaskView;

    use super::*;

    fn snap(states: &[(u64, State)]) -> Snapshot {
        Snapshot {
            tasks: states
                .iter()
                .map(|(id, s)| TaskView { id: TaskId(*id), state: s.clone(), ..TaskView::default() })
                .collect(),
            ..Snapshot::default()
        }
    }

    #[test]
    fn transitions() {
        let a = snap(&[(1, State::Queued), (2, State::Running), (3, State::Running)]);
        let b = snap(&[(1, State::Probing), (2, State::Done), (4, State::Queued)]);
        let methods: Vec<String> =
            changes(&a, &b).iter().map(|n| n["method"].as_str().unwrap().to_owned()).collect();
        assert_eq!(methods, ["aria2.onDownloadStart", "aria2.onDownloadComplete", "aria2.onDownloadStop"]);
        let c = snap(&[(1, State::Running), (2, State::Done), (4, State::Failed(haul_ipc::Msg::text("x")))]);
        let methods: Vec<String> =
            changes(&b, &c).iter().map(|n| n["method"].as_str().unwrap().to_owned()).collect();
        assert_eq!(methods, ["aria2.onDownloadError"]);
    }
}
