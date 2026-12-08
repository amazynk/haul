//! Unpacking and playlist screens drawn without a display, on Slint's software renderer into
//! memory (window contents only). With `HAUL_SNAPSHOT_DIR` set, each is saved there as raw RGBA
//! (`<name>-<w>x<h>.rgba`); otherwise this only checks that they draw.

#![allow(clippy::unwrap_used, reason = "tests")]

use std::{path::PathBuf, rc::Rc};

use haul_ipc::{
    BalerStatus, BulkPolicy, Kind, PageInfo, PageMedia, PlaylistEntry, PlaylistInfo, Snapshot, State,
    TaskGroup, TaskView, Totals, UnpackState, UnpackView,
};
use haul_types::TaskId;
use haul_ui::MainWindow;
use slint::{
    ComponentHandle, PhysicalSize, PlatformError,
    platform::{
        Platform, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
    },
};

const SIZE: PhysicalSize = PhysicalSize::new(1440, 1100);

struct Headless(Rc<MinimalSoftwareWindow>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(Rc::clone(&self.0) as Rc<dyn WindowAdapter>)
    }
}

fn headless(size: PhysicalSize) -> Rc<MinimalSoftwareWindow> {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    window.set_size(size);
    slint::platform::set_platform(Box::new(Headless(Rc::clone(&window)))).unwrap();
    window
}

/// Draws the window and saves it when asked; checks something was drawn.
fn shoot(window: &MinimalSoftwareWindow, size: PhysicalSize, name: &str) {
    let mut pixels = vec![PremultipliedRgbaColor::default(); (size.width * size.height) as usize];
    // Twice: the first pass lays out, timers then settle bindings.
    for _ in 0..2 {
        slint::platform::update_timers_and_animations();
        window.request_redraw();
        window.draw_if_needed(|r| {
            r.render(&mut pixels, size.width as usize);
        });
    }
    let distinct: std::collections::HashSet<_> =
        pixels.iter().step_by(97).map(|p| (p.red, p.green, p.blue)).collect();
    assert!(distinct.len() > 8, "{name}: nothing much was drawn");
    if let Some(dir) = std::env::var_os("HAUL_SNAPSHOT_DIR") {
        let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.red, p.green, p.blue, p.alpha]).collect();
        let file = PathBuf::from(dir).join(format!("{name}-{}x{}.rgba", size.width, size.height));
        std::fs::write(file, bytes).unwrap();
    }
}

fn archive(id: u64, name: &str, state: UnpackState) -> TaskView {
    TaskView {
        id: TaskId(id),
        url: format!("https://files.example.org/{name}"),
        name: Some(name.into()),
        kind: Kind::Http,
        state: State::Done,
        size: Some(734 << 20),
        done: 734 << 20,
        path: Some(format!("/home/me/Downloads/{name}").into()),
        unpack: Some(UnpackView::new(state, format!("/home/me/Downloads/{name}").into())),
        ..TaskView::default()
    }
}

fn main_window(snapshot: Snapshot) -> (MainWindow, haul_ipc::Server) {
    let (client, server) = haul_ipc::channel();
    server.publish(snapshot);
    let main = MainWindow::new(client).unwrap();
    main.show().unwrap();
    (main, server)
}

fn baler() -> BalerStatus {
    BalerStatus { cli: true, gui: true, ..BalerStatus::default() }
}

#[test]
fn archive_password_and_unpacking() {
    let window = headless(SIZE);
    let tasks = vec![
        archive(1, "holiday-photos.7z", UnpackState::PasswordNeeded),
        archive(2, "dataset.tar.zst", UnpackState::Running),
        archive(
            3,
            "fonts.zip",
            UnpackState::Done {
                into: Some("/home/me/Downloads/fonts".into()),
                trashed: true,
                partly: false,
                seeding: false,
                trash_later: false,
            },
        ),
        archive(4, "big.7z.001", UnpackState::WaitingForParts(2)),
    ];
    let (_main, _server) =
        main_window(Snapshot { tasks, totals: Totals { baler: baler(), ..Totals::default() } });
    shoot(&window, SIZE, "unpack-password");
}

#[test]
fn a_seeding_torrent_unpacked() {
    let window = headless(SIZE);
    let show = "/home/me/Downloads/Show";
    let torrent = TaskView {
        id: TaskId(1),
        url: "magnet:?xt=urn:btih:a621779b5e3d486e127c3efbca9b6f8d135f52e5".into(),
        name: Some("Show".into()),
        kind: Kind::Torrent,
        state: State::Done,
        size: Some(2 << 30),
        done: 2 << 30,
        path: Some(show.into()),
        unpack: Some(UnpackView {
            more: Vec::new(),
            unpacked: 2,
            ..UnpackView::new(
                UnpackState::Done {
                    into: Some(show.into()),
                    trashed: false,
                    partly: false,
                    seeding: true,
                    trash_later: true,
                },
                format!("{show}/s01.part1.rar").into(),
            )
        }),
        ..TaskView::default()
    };
    let mut settings = haul_ipc::HostSettings::default();
    settings.unpack.trash_archive = true;
    let totals = Totals { baler: baler(), settings, ..Totals::default() };
    let (_main, _server) = main_window(Snapshot { tasks: vec![torrent], totals });
    shoot(&window, SIZE, "unpack-torrent-seeding");
}

#[test]
fn baler_suggestion() {
    let window = headless(SIZE);
    let tasks = vec![archive(1, "manual.zip", UnpackState::Offered)];
    let (_main, _server) = main_window(Snapshot { tasks, ..Snapshot::default() });
    shoot(&window, SIZE, "unpack-get-baler");
}

fn entry(id: &str, title: &str, date: &str, seen: bool) -> PlaylistEntry {
    PlaylistEntry {
        id: id.into(),
        url: format!("https://archive.org/details/{id}"),
        title: Some(title.into()),
        duration: Some(2710),
        size: None,
        date: Some(date.into()),
        extractor: Some("ArchiveOrg".into()),
        seen,
    }
}

fn picker(url: &str, playlist: PlaylistInfo, tasks: Vec<TaskView>) -> Snapshot {
    let info = PageInfo { title: playlist.title.clone(), playlist: Some(playlist), ..PageInfo::default() };
    let page = PageMedia { url: url.into(), result: Some(Ok(info)), pick: false };
    Snapshot { tasks, totals: Totals { pages: vec![page], ..Totals::default() } }
}

#[test]
fn playlist_picker() {
    let window = headless(SIZE);
    let url = "https://archive.org/details/nasa-talks";
    let playlist = PlaylistInfo {
        url: url.into(),
        title: Some("NASA lecture series".into()),
        extractor: "ArchiveOrg".into(),
        site: "Internet Archive".into(),
        policy: BulkPolicy::Allowed,
        entries: vec![
            entry("a", "Apollo guidance computer", "20230105", true),
            entry("b", "Living on the ISS", "20230412", false),
            entry("c", "Voyager at the edge", "20240218", false),
            entry("d", "Mapping Mars", "20240901", false),
        ],
        ..PlaylistInfo::default()
    };
    let group = TaskGroup { id: 7, title: "NASA lecture series".into() };
    let done = TaskView {
        id: TaskId(1),
        url: "https://archive.org/details/a".into(),
        name: Some("Apollo guidance computer.mp4".into()),
        kind: Kind::Video,
        state: State::Done,
        group: Some(group),
        ..TaskView::default()
    };
    let (main, _server) = main_window(picker(url, playlist, vec![done]));
    main.open_add(false);
    main.find_video(url);
    shoot(&window, SIZE, "playlist-picker");
}

#[test]
fn followed_playlist_page() {
    let window = headless(SIZE);
    let group = TaskGroup { id: 7, title: "NASA lecture series".into() };
    let video = |id: u64, name: &str, state: State| TaskView {
        id: TaskId(id),
        url: format!("https://archive.org/details/{id}"),
        name: Some(name.into()),
        kind: Kind::Video,
        state,
        group: Some(group.clone()),
        ..TaskView::default()
    };
    let tasks = vec![
        video(1, "Apollo guidance computer.mp4", State::Done),
        video(2, "Living on the ISS.mp4", State::Done),
        video(3, "Mapping Mars.mp4", State::Queued),
    ];
    let watched = haul_ipc::WatchedPlaylist {
        group: 7,
        title: group.title.clone(),
        url: "https://archive.org/details/nasa-talks".into(),
        site: "Internet Archive".into(),
        watch: Some(haul_ipc::Watch::default()),
        checked: Some(1_700_000_000),
        runs: 3,
        found: 1,
        ..haul_ipc::WatchedPlaylist::default()
    };
    let totals = Totals { playlists: vec![watched], ..Totals::default() };
    let (main, _server) = main_window(Snapshot { tasks, totals });
    main.reveal_playlist(7);
    shoot(&window, SIZE, "playlist-watched");
}

/// A check found more than "at most": the rest wait, with "Get all now".
#[test]
fn watched_playlist_with_videos_waiting() {
    let window = headless(SIZE);
    let group = TaskGroup { id: 7, title: "NASA lecture series".into() };
    let tasks = (1..=5)
        .map(|id| TaskView {
            id: TaskId(id),
            url: format!("https://archive.org/details/{id}"),
            name: Some(format!("Lecture {id}.mp4")),
            kind: Kind::Video,
            state: if id < 3 { State::Done } else { State::Queued },
            group: Some(group.clone()),
            ..TaskView::default()
        })
        .collect();
    let watched = haul_ipc::WatchedPlaylist {
        group: 7,
        title: group.title.clone(),
        url: "https://archive.org/details/nasa-talks".into(),
        site: "Internet Archive".into(),
        watch: Some(haul_ipc::Watch { max: Some(5), ..haul_ipc::Watch::default() }),
        checked: Some(1_700_000_000),
        runs: 1,
        found: 5,
        pending: 12,
        ..haul_ipc::WatchedPlaylist::default()
    };
    let totals = Totals { playlists: vec![watched], ..Totals::default() };
    let (main, _server) = main_window(Snapshot { tasks, totals });
    main.reveal_playlist(7);
    shoot(&window, SIZE, "playlist-waiting");
}

#[test]
fn watching_from_the_picker() {
    let window = headless(SIZE);
    let url = "https://archive.org/details/nasa-talks";
    let playlist = PlaylistInfo {
        url: url.into(),
        title: Some("NASA lecture series".into()),
        extractor: "ArchiveOrg".into(),
        site: "Internet Archive".into(),
        policy: BulkPolicy::Allowed,
        entries: vec![entry("b", "Living on the ISS", "20230412", false)],
        ..PlaylistInfo::default()
    };
    let (main, _server) = main_window(picker(url, playlist, Vec::new()));
    main.open_add(false);
    main.find_video(url);
    main.watch_in_picker(1);
    shoot(&window, SIZE, "playlist-picker-watch");
}

/// A playlist sent from the browser opens the add dialog on it, its link in the links field.
#[test]
fn a_playlist_from_the_browser() {
    let window = headless(SIZE);
    let url = "https://archive.org/details/nasa-talks";
    let playlist = PlaylistInfo {
        url: url.into(),
        title: Some("NASA lecture series".into()),
        extractor: "ArchiveOrg".into(),
        site: "Internet Archive".into(),
        policy: BulkPolicy::Allowed,
        entries: vec![entry("b", "Living on the ISS", "20230412", false)],
        ..PlaylistInfo::default()
    };
    let (_main, server) = main_window(Snapshot::default());
    let mut snap = picker(url, playlist, Vec::new());
    snap.totals.pages[0].pick = true;
    server.publish(snap);
    std::thread::sleep(std::time::Duration::from_millis(600));
    shoot(&window, SIZE, "playlist-from-browser");
}

#[test]
fn single_only_playlist() {
    let window = headless(SIZE);
    let url = "https://www.youtube.com/@someone/videos";
    let playlist = PlaylistInfo {
        url: url.into(),
        title: Some("Someone's channel".into()),
        extractor: "YoutubeTab".into(),
        site: "YouTube".into(),
        policy: BulkPolicy::SingleOnly,
        reason: "YouTube's terms forbid downloading except where the service offers it, and accessing it by automated means.".into(),
        source: Some("https://www.youtube.com/t/terms".into()),
        ..PlaylistInfo::default()
    };
    let (main, _server) = main_window(picker(url, playlist, Vec::new()));
    main.open_add(false);
    main.find_video(url);
    shoot(&window, SIZE, "playlist-single-only");
}

#[test]
fn unpacking_settings() {
    let size = PhysicalSize::new(1240, 1400);
    let window = headless(size);
    let ui = haul_ui_markup::main::AppWindow::new().unwrap();
    let m = ui.global::<haul_ui_markup::main::More<'_>>();
    m.set_unpack_mode(1);
    m.set_unpack_trash(true);
    m.set_baler_text("Baler isn't installed. Haul uses it to unpack archives.".into());
    m.set_baler_action("Get Baler".into());
    let settings = ui.global::<haul_ui_markup::main::SettingsUi<'_>>();
    settings.set_page(10);
    settings.set_open(true);
    ui.show().unwrap();
    shoot(&window, size, "settings-unpacking");
}
