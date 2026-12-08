//! Clicking a download again after its link expired refreshes the failed task instead of adding
//! a second copy.

use haul_ipc::{Command, TaskView, stale_browser_task};

use crate::message::Add;

/// `Add`, or `RefreshLink` when a failed task looks like the same file from the same site.
pub fn command(add: Add, tasks: &[TaskView]) -> Command {
    if add.playlist {
        return Command::PickPlaylist { url: add.request.url, headers: add.request.headers };
    }
    match stale_browser_task(&add.request, add.size, tasks) {
        Some(id) => Command::RefreshLink { id, url: add.request.url, headers: add.request.headers },
        None => Command::Add(add.request),
    }
}

#[cfg(test)]
mod tests {
    use haul_ipc::{AddRequest, Kind, MediaSpec, State, StreamFormat};
    use haul_types::TaskId;

    use super::*;

    fn task(id: u64, url: &str, name: Option<&str>, size: Option<u64>, state: State) -> TaskView {
        TaskView {
            id: TaskId(id),
            url: url.into(),
            name: name.map(Into::into),
            kind: Kind::Http,
            state,
            size,
            added_at: id,
            ..TaskView::default()
        }
    }

    fn add(url: &str, name: Option<&str>, size: Option<u64>) -> Add {
        let request = AddRequest {
            url: url.into(),
            name: name.map(Into::into),
            headers: vec![("Cookie".into(), "s=1".into())],
            ..AddRequest::default()
        };
        Add { request, size, playlist: false, wait_for_app: false }
    }

    fn failed() -> State {
        State::Failed(haul_ipc::Failure::Forbidden.msg())
    }

    #[test]
    fn refreshes_a_failed_task_for_the_same_file() {
        let tasks = [
            task(1, "https://cdn1.example.com/f/a.iso?sig=old", Some("a.iso"), Some(10), failed()),
            task(2, "https://cdn1.example.com/f/b.iso?sig=old", Some("b.iso"), Some(10), failed()),
        ];
        let fresh = "https://cdn7.example.com/f/a.iso?sig=new";
        assert_eq!(
            command(add(fresh, Some("a.iso"), Some(10)), &tasks),
            Command::RefreshLink {
                id: TaskId(1),
                url: fresh.into(),
                headers: vec![("Cookie".into(), "s=1".into())]
            }
        );
        // Name from the URL when the browser gave none.
        assert!(matches!(command(add(fresh, None, None), &tasks), Command::RefreshLink { .. }));
    }

    #[test]
    fn playlists_go_to_the_picker() {
        let mut add = add("https://archive.org/details/x", None, None);
        add.playlist = true;
        let Command::PickPlaylist { url, headers } = command(add, &[]) else { panic!() };
        assert_eq!((url.as_str(), headers.len()), ("https://archive.org/details/x", 1));
    }

    #[test]
    fn otherwise_adds() {
        let fresh = "https://cdn.example.com/a.iso?sig=new";
        let cases = [
            task(1, "https://cdn.example.com/a.iso?sig=old", Some("a.iso"), Some(10), State::Paused),
            task(2, "https://cdn.example.com/a.iso?sig=old", Some("a.iso"), Some(11), failed()),
            task(3, "https://cdn.other.org/a.iso?sig=old", Some("a.iso"), Some(10), failed()),
            task(4, "https://cdn.example.com/c.iso?sig=old", Some("c.iso"), Some(10), failed()),
            task(5, fresh, Some("a.iso"), Some(10), failed()),
        ];
        for t in cases {
            let tasks = [t];
            assert!(
                matches!(command(add(fresh, Some("a.iso"), Some(10)), &tasks), Command::Add(_)),
                "{tasks:?}"
            );
        }
        let tasks = [task(1, "https://cdn.example.com/a.m3u8?sig=old", Some("a.m3u8"), None, failed())];
        let mut video = add("https://cdn.example.com/a.m3u8?sig=new", None, None);
        video.request.media = Some(MediaSpec::new(StreamFormat::Hls, None));
        assert!(matches!(command(video, &tasks), Command::Add(_)));
    }
}
