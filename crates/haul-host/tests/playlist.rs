//! Whole playlists through a fake yt-dlp (a shell script answering with fixture JSON): listed
//! only where the site policy allows, added as grouped single videos that download one after
//! another, and remembered in the download archive.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::{os::unix::fs::PermissionsExt as _, path::Path};

use common::*;
use haul_ipc::{AddRequest, BulkPolicy, Command, PlaylistAdd, PlaylistInfo, Snapshot, State};
use haul_testkit::{QuirkServer, Quirks};

fn fake_ytdlp(dir: &Path, video_url: &str) -> std::path::PathBuf {
    let format = format!(
        r#"{{"format_id":"f","ext":"mp4","protocol":"https","url":"{video_url}","vcodec":"avc1","acodec":"mp4a"}}"#
    );
    set_listing(dir, "ArchiveOrg", &["a", "b", "c"]);
    let probe = |key: &str| {
        format!(r#"{{"_type":"playlist","id":"p","title":"Channel","extractor_key":"{key}","entries":[]}}"#)
    };
    // The server returns equally sized files. Distinct titles keep a playlist test from also
    // asking the host to stop its second item as a duplicate.
    let script = format!(
        "#!/bin/sh\necho \"$*\" >> \"$(dirname \"$0\")/calls.log\"\nfor page do :; done\ncase \"$*\" in\n\
         --version) echo '2026.12.01' ;;\n\
         *details/[a-z]) printf '{{\"title\":\"Talk %s\",\"format_id\":\"f\",\"formats\":[%s]}}\\n' \"${{page##*/}}\" '{format}' ;;\n\
         *--yes-playlist*) cat \"$(dirname \"$0\")/listing.json\" ;;\n\
         *youtube*) echo '{yt}' ;;\n\
         *) echo '{ia}' ;;\nesac\n",
        yt = probe("YoutubeTab"),
        ia = probe("ArchiveOrg"),
    );
    let path = dir.join("yt-dlp");
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// What the fake yt-dlp lists: the playlist "Talks" from `extractor` with these videos (the first
/// one with a duration and a date).
fn set_listing(dir: &Path, extractor: &str, ids: &[&str]) {
    let entries: Vec<String> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let extra = if i == 0 { r#","duration":60,"upload_date":"20240101""# } else { "" };
            format!(
                r#"{{"_type":"url","ie_key":"ArchiveOrg","id":"{id}","url":"https://archive.org/details/{id}","title":"{}"{extra}}}"#,
                id.to_uppercase()
            )
        })
        .collect();
    let json = format!(
        r#"{{"_type":"playlist","id":"talks","title":"Talks","extractor_key":"{extractor}","entries":[{}]}}"#,
        entries.join(",")
    );
    std::fs::write(dir.join("listing.json"), json).unwrap();
}

fn page<'a>(s: &'a Snapshot, url: &str) -> Option<&'a PlaylistInfo> {
    let p = s.totals.pages.iter().find(|p| p.url == url)?;
    p.result.as_ref()?.as_ref().ok()?.playlist.as_ref()
}

#[tokio::test(flavor = "multi_thread")]
async fn allowed_sites_list_and_add_grouped_videos_one_at_a_time() {
    let srv = QuirkServer::start(64 << 10, Quirks::default()).await.unwrap();
    let tools = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let setup = Setup::new();
    let mut config = setup.config(3);
    config.ytdlp = Some(fake_ytdlp(tools.path(), &url(&srv, "talk.mp4")));
    let archive = setup.dir.path().join("playlists/archive.txt");
    std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
    std::fs::write(&archive, "archiveorg a\n").unwrap();
    let (mut client, host) = setup.start_with(config);

    let list = "https://archive.org/details/talks-collection".to_owned();
    client.send(Command::ResolveMedia { url: list.clone(), headers: Vec::new() }).unwrap();
    let snap = wait(&mut client, |s| page(s, &list).is_some()).await;
    let playlist = page(&snap, &list).unwrap().clone();
    assert_eq!(playlist.policy, BulkPolicy::Allowed);
    assert_eq!((playlist.site.as_str(), playlist.title.as_deref()), ("Internet Archive", Some("Talks")));
    assert_eq!(
        playlist.entries.iter().map(|e| (e.id.as_str(), e.seen)).collect::<Vec<_>>(),
        [("a", true), ("b", false), ("c", false)]
    );
    let log = std::fs::read_to_string(tools.path().join("calls.log")).unwrap();
    assert!(
        log.contains(
            "--flat-playlist --yes-playlist --no-warnings --sleep-requests 1.0 --playlist-items 1:2000"
        ),
        "{log}"
    );

    let new: Vec<_> = playlist.entries.iter().filter(|e| !e.seen).cloned().collect();
    let add =
        PlaylistAdd { playlist, entries: new, format: None, request: AddRequest::default(), watch: None };
    client.send(Command::AddPlaylist(Box::new(add))).unwrap();
    let snap = until(
        &mut client,
        |s| all_done(s, 2),
        |s| assert!(s.tasks.iter().filter(|t| running(t)).count() <= 1, "one video of a playlist at a time"),
    )
    .await;
    for t in &snap.tasks {
        assert_eq!(t.group.as_ref().map(|g| g.title.as_str()), Some("Talks"));
        assert_eq!(t.state, State::Done);
    }
    assert_eq!(snap.tasks[0].group, snap.tasks[1].group);
    assert!(
        eventually(std::time::Duration::from_secs(5), || {
            std::fs::read_to_string(&archive).is_ok_and(|a| a == "archiveorg a\narchiveorg b\narchiveorg c\n")
        })
        .await
    );
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn single_only_sites_are_never_listed_or_added() {
    let tools = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let setup = Setup::new();
    let mut config = setup.config(3);
    config.ytdlp = Some(fake_ytdlp(tools.path(), "https://cdn.invalid/v.mp4"));
    let (mut client, host) = setup.start_with(config);
    let channel = "https://www.youtube.com/@someone/videos".to_owned();
    client.send(Command::PickPlaylist { url: channel.clone(), headers: Vec::new() }).unwrap();
    let snap = wait(&mut client, |s| page(s, &channel).is_some()).await;
    assert!(snap.totals.pages[0].pick);
    let playlist = page(&snap, &channel).unwrap().clone();
    assert_eq!((playlist.policy, playlist.site.as_str()), (BulkPolicy::SingleOnly, "YouTube"));
    assert_eq!(playlist.entries, []);
    assert!(playlist.reason.contains("terms"));
    let log = std::fs::read_to_string(tools.path().join("calls.log")).unwrap();
    assert!(log.contains("--no-playlist") && !log.contains("--yes-playlist"), "{log}");

    let entry = haul_ipc::PlaylistEntry {
        id: "x".into(),
        url: "https://www.youtube.com/watch?v=x".into(),
        ..Default::default()
    };
    let add = PlaylistAdd {
        playlist,
        entries: vec![entry],
        format: None,
        request: AddRequest { paused: true, ..AddRequest::default() },
        watch: Some(haul_ipc::Watch::default()),
    };
    client.send(Command::AddPlaylist(Box::new(add))).unwrap();
    client.send(Command::PauseAll).unwrap();
    let snap = wait(&mut client, |_| true).await;
    assert_eq!(snap.tasks, [], "refused");
    shut_down(client, host).await;
}

fn watched(s: &Snapshot) -> &haul_ipc::WatchedPlaylist {
    s.totals.playlists.first().expect("the playlist is remembered")
}

/// Lists the playlist and adds `ids` from it, watched.
async fn add_watched(client: &mut haul_ipc::Client, ids: &[&str], watch: haul_ipc::Watch) -> Snapshot {
    let list = "https://archive.org/details/talks-collection".to_owned();
    client.send(Command::ResolveMedia { url: list.clone(), headers: Vec::new() }).unwrap();
    let snap = wait(client, |s| page(s, &list).is_some()).await;
    let playlist = page(&snap, &list).unwrap().clone();
    let entries = playlist.entries.iter().filter(|e| ids.contains(&e.id.as_str())).cloned().collect();
    let request = AddRequest { headers: vec![("Cookie".into(), "secret".into())], ..AddRequest::default() };
    let add = PlaylistAdd { playlist, entries, format: Some("ba/b".into()), request, watch: Some(watch) };
    client.send(Command::AddPlaylist(Box::new(add))).unwrap();
    wait(client, |s| s.tasks.len() == ids.len() && !s.totals.playlists.is_empty()).await
}

#[tokio::test(flavor = "multi_thread")]
async fn watched_playlists_add_only_new_videos_up_to_the_most() {
    let srv = QuirkServer::start(16 << 10, Quirks::default()).await.unwrap();
    let tools = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let setup = Setup::new();
    let mut config = setup.config(3);
    config.ytdlp = Some(fake_ytdlp(tools.path(), &url(&srv, "talk.mp4")));
    let archive = setup.dir.path().join("playlists/archive.txt");
    std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
    std::fs::write(&archive, "archiveorg a\n").unwrap();
    let (mut client, host) = setup.start_with(config);

    // "c" is left out on purpose: a check never adds what was listed when it was added.
    let watch = haul_ipc::Watch { every: haul_ipc::WATCH_DAILY, max: Some(2) };
    let snap = add_watched(&mut client, &["b"], watch).await;
    let p = watched(&snap).clone();
    assert_eq!((p.title.as_str(), p.site.as_str(), p.watch), ("Talks", "Internet Archive", Some(watch)));
    assert_eq!((p.runs, p.checking), (0, false));
    let group = snap.tasks[0].group.clone().unwrap();
    assert_eq!(group.id, p.group);

    // Three new videos, one already in the list by its link; the archive has "a".
    set_listing(tools.path(), "ArchiveOrg", &["f", "e", "d", "a", "b", "c"]);
    std::fs::write(tools.path().join("calls.log"), "").unwrap();
    client.send(Command::CheckPlaylist(group.id)).unwrap();
    let snap = wait(&mut client, |s| watched(s).runs == 1).await;
    let p = watched(&snap);
    assert_eq!((p.found, p.pending, p.error.as_ref()), (2, 1, None), "\"d\" waits");
    let mut names: Vec<_> = snap.tasks.iter().map(|t| t.url.rsplit('/').next().unwrap().to_owned()).collect();
    names.sort();
    assert_eq!(names, ["b", "e", "f"], "at most two new ones, in the listing's order");
    for t in &snap.tasks {
        assert_eq!(t.group.as_ref(), Some(&group));
    }
    let log = std::fs::read_to_string(tools.path().join("calls.log")).unwrap();
    assert!(log.contains("--sleep-requests 1.0") && log.contains("--yes-playlist"), "{log}");
    assert!(!log.contains("Cookie") && !log.contains("secret"), "no browser headers kept: {log}");

    // The next check adds the video that waited.
    client.send(Command::CheckPlaylist(group.id)).unwrap();
    let snap = wait(&mut client, |s| watched(s).runs == 2).await;
    assert_eq!((watched(&snap).found, watched(&snap).pending, snap.tasks.len()), (1, 0, 4));
    assert!(snap.tasks.iter().any(|t| t.url.ends_with("/d")));

    // Nothing new: nothing added.
    client.send(Command::CheckPlaylist(group.id)).unwrap();
    let snap = wait(&mut client, |s| watched(s).runs == 3).await;
    assert_eq!((watched(&snap).found, snap.tasks.len()), (0, 4));

    // The format chosen when it was added is what yt-dlp is asked for (the fake can't fetch).
    let log = tools.path().join("calls.log");
    let asked = eventually(std::time::Duration::from_secs(20), || {
        std::fs::read_to_string(&log)
            .is_ok_and(|l| l.lines().any(|l| l.contains("-f ba/b") && l.ends_with("/e")))
    });
    assert!(asked.await, "{}", std::fs::read_to_string(&log).unwrap());

    // Unwatched: checks stop, but the playlist stays while its videos do.
    client.send(Command::WatchPlaylist { group: group.id, watch: None }).unwrap();
    let snap = wait(&mut client, |s| watched(s).watch.is_none()).await;
    client.send(Command::CheckPlaylist(group.id)).unwrap();
    client.send(Command::PauseAll).unwrap();
    let after = wait(&mut client, |_| true).await;
    assert_eq!((watched(&after).runs, watched(&after).checking), (watched(&snap).runs, false));
    shut_down(client, host).await;
}

/// Videos held back by "at most" wait for later checks; "Get all now" adds every one of them
/// once, and the limit holds again after it.
#[tokio::test(flavor = "multi_thread")]
async fn waiting_videos_are_caught_up() {
    let tools = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let setup = Setup::new();
    let mut config = setup.config(3);
    config.ytdlp = Some(fake_ytdlp(tools.path(), "https://cdn.invalid/v.mp4"));
    let (mut client, host) = setup.start_with(config);
    let watch = haul_ipc::Watch { every: haul_ipc::WATCH_DAILY, max: Some(1) };
    let snap = add_watched(&mut client, &["b"], watch).await;
    client.send(Command::PauseAll).unwrap();
    let group = watched(&snap).group;
    let ends = |s: &Snapshot, id: &str| s.tasks.iter().any(|t| t.url.ends_with(&format!("/{id}")));

    set_listing(tools.path(), "ArchiveOrg", &["g", "f", "e", "d", "a", "b", "c"]);
    client.send(Command::CheckPlaylist(group)).unwrap();
    let snap = wait(&mut client, |s| watched(s).runs == 1).await;
    assert_eq!((watched(&snap).found, watched(&snap).pending), (1, 3));
    assert!(ends(&snap, "g"));

    // "e" is gone from the playlist meanwhile; "h" is new. Get all now: every one, at once.
    set_listing(tools.path(), "ArchiveOrg", &["h", "g", "f", "d", "a", "b", "c"]);
    std::fs::write(tools.path().join("calls.log"), "").unwrap();
    client.send(Command::CatchUpPlaylist(group)).unwrap();
    let snap = wait(&mut client, |s| watched(s).runs == 2).await;
    assert_eq!((watched(&snap).found, watched(&snap).pending), (3, 0));
    assert!(["h", "f", "d"].iter().all(|id| ends(&snap, id)) && !ends(&snap, "e"));
    let log = std::fs::read_to_string(tools.path().join("calls.log")).unwrap();
    assert!(log.contains("--sleep-requests 1.0"), "catching up lists politely too: {log}");

    // The limit holds again for the next check.
    set_listing(tools.path(), "ArchiveOrg", &["j", "i", "h", "g", "f", "d", "a", "b", "c"]);
    client.send(Command::CheckPlaylist(group)).unwrap();
    let snap = wait(&mut client, |s| watched(s).runs == 3).await;
    assert_eq!((watched(&snap).found, watched(&snap).pending), (1, 1));
    assert!(ends(&snap, "j") && !ends(&snap, "i"));

    // Catching up still asks the site policy first.
    set_listing(tools.path(), "YoutubeTab", &["k", "j", "i"]);
    client.send(Command::CatchUpPlaylist(group)).unwrap();
    let snap = wait(&mut client, |s| watched(s).runs == 4).await;
    assert_eq!(watched(&snap).error.as_ref().map(|e| e.id.as_str()), Some("playlist-not-allowed"));
    assert!(!ends(&snap, "i") && !ends(&snap, "k"));
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_missed_while_haul_was_closed_runs_at_the_next_start() {
    let tools = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let setup = Setup::new();
    let mut config = setup.config(3);
    config.ytdlp = Some(fake_ytdlp(tools.path(), "https://cdn.invalid/v.mp4"));
    let (mut client, host) = setup.start_with(config.clone());
    let watch = haul_ipc::Watch { every: 1, max: None };
    let snap = add_watched(&mut client, &["b"], watch).await;
    client.send(Command::PauseAll).unwrap();
    let group = watched(&snap).group;
    set_listing(tools.path(), "ArchiveOrg", &["d", "a", "b", "c"]);
    shut_down(client, host).await;

    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    let (mut client, host) = setup.start_with(config);
    let snap = wait(&mut client, |s| s.totals.playlists.first().is_some_and(|p| p.runs >= 1)).await;
    assert_eq!(watched(&snap).group, group);
    assert!(snap.tasks.iter().any(|t| t.url.ends_with("/d")), "the new video was added");
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_site_policy_is_checked_again_at_every_run() {
    let tools = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let setup = Setup::new();
    let mut config = setup.config(3);
    config.ytdlp = Some(fake_ytdlp(tools.path(), "https://cdn.invalid/v.mp4"));
    let (mut client, host) = setup.start_with(config);
    let snap = add_watched(&mut client, &["b"], haul_ipc::Watch::default()).await;
    client.send(Command::PauseAll).unwrap();
    let group = watched(&snap).group;

    // The listing now comes from a site whose terms don't allow it.
    set_listing(tools.path(), "YoutubeTab", &["d", "a", "b", "c"]);
    client.send(Command::CheckPlaylist(group)).unwrap();
    let snap = wait(&mut client, |s| watched(s).runs == 1).await;
    let p = watched(&snap);
    assert_eq!(p.found, 0);
    let error = p.error.clone().unwrap();
    assert_eq!((error.id.as_str(), error.arg("site")), ("playlist-not-allowed", Some("YouTube")));
    assert_eq!(snap.tasks.len(), 1, "nothing added");
    shut_down(client, host).await;
}
