//! What changed between two snapshots that deserves a toast.

use haul_ipc::{Snapshot, State, TaskView};
use haul_types::link_key;

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Event {
    /// A link this window asked for showed up.
    Added(TaskView),
    AddedBatch(Vec<haul_types::TaskId>),
    Finished(TaskView),
    Failed(TaskView, haul_ipc::Msg),
    /// A watched playlist's check added this many videos.
    NewVideos {
        group: u64,
        title: String,
        count: u32,
    },
}

/// `pending` holds link keys of adds not seen yet; matched ones are removed.
pub(super) fn diff(old: &Snapshot, new: &Snapshot, pending: &mut Vec<String>) -> Vec<Event> {
    let mut events = Vec::new();
    let batch = &new.totals.undo_added_batch;
    let mut added_batch = false;
    for task in &new.tasks {
        let Some(before) = old.tasks.iter().find(|t| t.id == task.id) else {
            let key = link_key(&task.url);
            if let Some(at) = pending.iter().position(|k| *k == key) {
                pending.remove(at);
                if batch.contains(&task.id) {
                    if !added_batch {
                        events.push(Event::AddedBatch(batch.clone()));
                        added_batch = true;
                    }
                } else {
                    events.push(Event::Added(task.clone()));
                }
            }
            continue;
        };
        match &task.state {
            State::Done if before.state != State::Done => events.push(Event::Finished(task.clone())),
            State::Failed(why) if !matches!(before.state, State::Failed(_)) => {
                events.push(Event::Failed(task.clone(), why.clone()));
            }
            _ => {}
        }
    }
    for p in &new.totals.playlists {
        let before = old.totals.playlists.iter().find(|o| o.group == p.group);
        if p.found > 0 && before.is_some_and(|b| b.runs < p.runs) {
            events.push(Event::NewVideos { group: p.group, title: p.title.clone(), count: p.found });
        }
    }
    events
}

#[cfg(test)]
mod tests {
    use haul_ipc::Kind;
    use haul_types::{Rate, TaskId};

    use super::*;

    fn task(id: u64, url: &str, state: State) -> TaskView {
        TaskView {
            id: TaskId(id),
            url: url.into(),
            name: None,
            kind: Kind::Http,
            state,
            size: None,
            done: 0,
            rate: Rate(0),
            connections: 0,
            lanes: Vec::new(),
            added_at: 0,
            path: None,
            torrent: None,
            protocol: None,
            finished_at: None,
            verified: None,
            retry: None,
            ..Default::default()
        }
    }

    fn snap(tasks: Vec<TaskView>) -> Snapshot {
        Snapshot { tasks, ..Snapshot::default() }
    }

    #[test]
    fn transitions_only() {
        let old = snap(vec![task(1, "https://a/1", State::Running), task(2, "https://a/2", State::Running)]);
        let new = snap(vec![
            task(1, "https://a/1", State::Done),
            task(2, "https://a/2", State::Failed(haul_ipc::Msg::text("gone"))),
            task(3, "https://a/3", State::Done),
        ]);
        let events = diff(&old, &new, &mut Vec::new());
        assert!(
            matches!(&events[..], [Event::Finished(a), Event::Failed(b, _)] if a.id.0 == 1 && b.id.0 == 2)
        );
        assert_eq!(diff(&new, &new, &mut Vec::new()), []);
    }

    #[test]
    fn checks_that_found_videos_are_news() {
        let playlist = |runs, found| haul_ipc::WatchedPlaylist {
            group: 7,
            title: "Talks".into(),
            runs,
            found,
            ..Default::default()
        };
        let with = |p| Snapshot {
            totals: haul_ipc::Totals { playlists: vec![p], ..Default::default() },
            ..Snapshot::default()
        };
        let (old, new) = (with(playlist(1, 2)), with(playlist(2, 3)));
        assert_eq!(
            diff(&old, &new, &mut Vec::new()),
            [Event::NewVideos { group: 7, title: "Talks".into(), count: 3 }]
        );
        assert_eq!(diff(&new, &new, &mut Vec::new()), [], "the same check again");
        assert_eq!(diff(&old, &with(playlist(2, 0)), &mut Vec::new()), [], "nothing new");
        assert_eq!(diff(&Snapshot::default(), &new, &mut Vec::new()), [], "first load");
    }

    #[test]
    fn first_load_is_quiet_but_adds_are_matched() {
        let new = snap(vec![task(1, "https://a/1", State::Done), task(2, "https://a/2#x", State::Probing)]);
        let mut pending = vec![link_key("https://a/2")];
        let events = diff(&Snapshot::default(), &new, &mut pending);
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], Event::Added(t) if t.id.0 == 2));
        assert_eq!(pending, Vec::<String>::new());
    }

    #[test]
    fn a_reviewed_batch_offers_one_undo_for_every_added_file() {
        let tasks = vec![
            task(1, "https://example.com/a", State::Queued),
            task(2, "https://example.com/b", State::Queued),
        ];
        let mut pending = tasks.iter().map(|t| link_key(&t.url)).collect();
        let mut new = snap(tasks);
        new.totals.undo_added_batch = vec![TaskId(1), TaskId(2)];
        let events = diff(&Snapshot::default(), &new, &mut pending);
        assert_eq!(events, [Event::AddedBatch(vec![TaskId(1), TaskId(2)])]);
        assert_eq!(pending, Vec::<String>::new());
    }
}
