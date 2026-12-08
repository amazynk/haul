//! Actionable notifications from the installed macOS application.

use std::sync::mpsc;

use haul_native::notifications::{self, Notice};

use super::{Note, Reply};

/// Runs only for a build inside its app bundle ([`super::available`]).
pub(super) fn run(notes: &mpsc::Receiver<Note>, _reply: fn(Reply)) {
    for note in notes {
        if !notifications::authorized() {
            tracing::debug!("macOS doesn't allow notifications from Haul");
            continue;
        }
        let default = note.default.and_then(|a| serde_json::to_string(&a).ok());
        let actions = note
            .actions
            .into_iter()
            .filter_map(|(label, a)| Some((label, serde_json::to_string(&a).ok()?)))
            .collect::<Vec<_>>();
        notifications::post(&Notice {
            title: &note.title,
            body: &note.body,
            slot: &note.slot,
            sound: note.sound,
            default: default.as_deref(),
            actions: &actions,
        });
    }
}
