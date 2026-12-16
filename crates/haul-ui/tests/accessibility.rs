//! The accessibility tree and keyboard reach of every window, on Slint's headless testing backend:
//! each control has a role, a label and a default action, and Tab plus Enter reaches it.
//!
//! Element queries need Slint's debug info, which normal builds leave out:
//! `SLINT_EMIT_DEBUG_INFO=1 cargo test -p haul-ui --test accessibility`.

#![allow(clippy::unwrap_used, reason = "test helpers")]

use std::{cell::RefCell, rc::Rc};

use haul_ui_markup::{
    main::{
        AppWindow, DesktopUi, Detail, FollowHead, FollowItem, FormatRow, PageFind, RowData, SaveCard,
        SaveItem, SavingStrip, ToastData, Tone, ToolCard,
    },
    tray::{
        HostProxyRow, ImportRow, LanFoundRow, LanPeerRow, MiniItem, MiniPrefs, MiniTotals, More, QueueRow,
        RuleForm, RuleRow, SettingsUi, TrayPopover,
    },
};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use slint::{
    ComponentHandle, LogicalSize, ModelRc, SharedString, VecModel,
    platform::{Key, PointerEventButton, WindowEvent},
};

const INTERACTIVE: [AccessibleRole; 7] = [
    AccessibleRole::Button,
    AccessibleRole::RadioButton,
    AccessibleRole::Switch,
    AccessibleRole::Tab,
    AccessibleRole::ListItem,
    AccessibleRole::Checkbox,
    AccessibleRole::Spinbox,
];

type Log = Rc<RefCell<Vec<String>>>;

/// Without debug info the queries find nothing; say so instead of failing every build.
fn queryable() -> bool {
    let on = option_env!("SLINT_EMIT_DEBUG_INFO").is_some_and(|v| v == "1");
    if !on {
        eprintln!("skipped: build with SLINT_EMIT_DEBUG_INFO=1 to query the accessibility tree");
    }
    on
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn strings(items: &[&str]) -> ModelRc<SharedString> {
    model(items.iter().map(|s| SharedString::from(*s)).collect())
}

/// Where a test looks: a whole window, or only Settings' panel over the main window.
trait Scope {
    fn query(&self) -> ElementQuery;
}

macro_rules! window_scope {
    ($($window:ty),+) => {$(
        impl Scope for $window {
            fn query(&self) -> ElementQuery {
                ElementQuery::from_root(self)
            }
        }
    )+};
}

window_scope!(AppWindow, TrayPopover);

/// Settings' panel: the main window's own controls behind it stay out of the checks.
struct Panel(ElementHandle);

impl Scope for Panel {
    fn query(&self) -> ElementQuery {
        self.0.query_descendants()
    }
}

fn panel(ui: &AppWindow) -> Panel {
    Panel(ElementHandle::find_by_accessible_label(ui, "Haul Settings").next().unwrap())
}

/// Every interactive element: (role, label, handle).
fn controls(root: &impl Scope) -> Vec<(AccessibleRole, String, ElementHandle)> {
    let mut out = Vec::new();
    for role in INTERACTIVE {
        for e in root.query().match_accessible_role(role).find_all() {
            out.push((role, e.accessible_label().unwrap_or_default().to_string(), e));
        }
    }
    out
}

fn assert_labelled(name: &str, root: &impl Scope) -> usize {
    let found = controls(root);
    let unlabelled: Vec<_> =
        found.iter().filter(|c| c.1.trim().is_empty()).map(|c| format!("{:?}", c.0)).collect();
    assert!(unlabelled.is_empty(), "{name}: controls without a label: {unlabelled:?}");
    found.len()
}

fn press(window: &slint::Window, key: impl Into<SharedString>) {
    let text = key.into();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

/// What Enter does at each of the first `n` Tab stops, each from a fresh window.
fn stops<W: ComponentHandle>(make: impl Fn(&Log) -> W, n: usize) -> Vec<String> {
    stops_by(Key::Tab, make, n)
}

/// What Enter does at each of the first `n` stops reached with `key` (Tab or Shift+Tab).
fn stops_by<W: ComponentHandle>(key: Key, make: impl Fn(&Log) -> W, n: usize) -> Vec<String> {
    (1..=n)
        .map(|k| {
            let log = Log::default();
            let ui = make(&log);
            ui.show().unwrap();
            for _ in 0..k {
                press(ui.window(), key);
            }
            press(ui.window(), Key::Return);
            log.borrow().join("+")
        })
        .collect()
}

fn assert_reaches(name: &str, stops: &[String], wanted: &[&str]) {
    for w in wanted {
        assert!(
            stops.iter().any(|s| s.split('+').any(|a| a == *w)),
            "{name}: Tab never reaches {w}: {stops:?}"
        );
    }
}

fn main_window(log: &Log) -> AppWindow {
    let ui = AppWindow::new().unwrap();
    // Tall enough that the whole detail panel is on screen: queries skip clipped elements.
    ui.window().set_size(LogicalSize::new(1440.0, 2000.0));
    let row = |id: &str, name: &str| RowData {
        id: id.into(),
        name: name.into(),
        status: "54 MB/s · 8 connections".into(),
        can_toggle: true,
        has_folder: true,
        can_up: true,
        can_down: true,
        ..RowData::default()
    };
    let item = |row: RowData| SaveItem { header: false, row, ..SaveItem::default() };
    ui.set_filter("saving".into());
    ui.set_save_items(model(vec![
        SaveItem { header: true, title: "Saving".into(), count: 2, ..SaveItem::default() },
        item(row("1", "ubuntu.iso")),
        item(row("2", "debian.iso")),
    ]));
    ui.set_saving_count(2);
    ui.set_selected("1".into());
    ui.set_has_detail(true);
    ui.set_detail(Detail {
        id: "1".into(),
        name: "ubuntu.iso".into(),
        can_toggle: true,
        has_folder: true,
        can_reorder: true,
        can_up: true,
        can_down: true,
        ..Detail::default()
    });
    ui.set_limit_labels(strings(&["No limit", "10 MB/s"]));
    ui.set_limit_text("No limit".into());
    ui.set_toasts(model(vec![ToastData {
        id: 1,
        text: "Finished a.iso".into(),
        tone: Tone::Ok,
        action: "Open".into(),
        second: "Show in folder".into(),
    }]));
    let rec = |name: &'static str| {
        let log = Rc::clone(log);
        move || log.borrow_mut().push(name.into())
    };
    let rec_s = |name: &'static str| {
        let log = Rc::clone(log);
        move |_: SharedString| log.borrow_mut().push(name.into())
    };
    ui.on_add_urls(rec_s("add"));
    ui.on_select(rec_s("select"));
    ui.on_toggle(rec_s("toggle"));
    ui.on_remove(rec_s("remove"));
    ui.on_open_folder(rec_s("open-folder"));
    ui.on_pick_filter(rec_s("filter"));
    ui.on_open_settings(rec("settings"));
    ui.set_community(true);
    ui.on_open_website(rec("website"));
    ui.on_open_community(rec("community"));
    ui.global::<DesktopUi>().on_shortcuts(rec("shortcuts"));
    let l = Rc::clone(log);
    ui.on_toast_action(move |_, which| l.borrow_mut().push(format!("toast {which}")));
    let l = Rc::clone(log);
    ui.on_toast_close(move |_| l.borrow_mut().push("toast close".into()));
    let l = Rc::clone(log);
    ui.on_compact_changed(move |c| l.borrow_mut().push(format!("compact {c}")));
    let l = Rc::clone(log);
    ui.on_set_limit(move |i| l.borrow_mut().push(format!("limit {i}")));
    ui.on_finish_by({
        let l = Rc::clone(log);
        move |_, _, _| l.borrow_mut().push("finish".into())
    });
    let l = Rc::clone(log);
    ui.on_submit_add(move |_| l.borrow_mut().push("submit-add".into()));
    ui.on_pick_torrent(rec("pick-torrent"));
    ui.on_clear_torrent(rec("clear-torrent"));
    let l = Rc::clone(log);
    ui.on_login(move |_, _, _, _| l.borrow_mut().push("login".into()));
    let l = Rc::clone(log);
    ui.on_refresh_link(move |_, _| l.borrow_mut().push("refresh-link".into()));
    let l = Rc::clone(log);
    ui.on_act(move |_, what| l.borrow_mut().push(format!("act {what}")));
    let l = Rc::clone(log);
    ui.on_set_task_limit(move |_, text| l.borrow_mut().push(format!("task-limit {text}")));
    let l = Rc::clone(log);
    ui.on_passphrase(move |_, secret, remember| {
        l.borrow_mut().push(format!("passphrase {secret} {remember}"));
    });
    ui.on_allow_duplicate(rec_s("allow-duplicate"));
    ui.on_play(rec_s("play"));
    ui.on_stop_stream(rec_s("stop-stream"));
    ui.on_add_links_changed(rec_s("links-changed"));
    ui.on_find_video(rec_s("find-video"));
    ui.on_clear_video(rec("clear-video"));
    ui.on_get_ytdlp(rec("get-ytdlp"));
    wire_unpack_and_playlists(&ui, log);
    wire_views(&ui, log);
    ui.set_queues(strings(&["Overnight"]));
    ui
}

/// A followed playlist, the tools and browser lines, and the callbacks of the views.
fn wire_views(ui: &AppWindow, log: &Log) {
    ui.set_follows(model(vec![FollowItem {
        key: "group:7".into(),
        title: "Talks".into(),
        letter: "T".into(),
        ..FollowItem::default()
    }]));
    let rec = |name: &'static str| {
        let log = Rc::clone(log);
        move || log.borrow_mut().push(name.into())
    };
    let rec_s = |name: &'static str| {
        let log = Rc::clone(log);
        move |_: SharedString| log.borrow_mut().push(name.into())
    };
    ui.on_pick_chip(rec_s("chip"));
    ui.on_open_file(rec_s("open-file"));
    ui.on_open_browser(rec("browser"));
    ui.on_pause_all(rec("pause-all"));
    ui.on_resume_all(rec("resume-all"));
    ui.on_mark_seen(rec("mark-seen"));
    let l = Rc::clone(log);
    ui.on_tool_act(move |key, what| l.borrow_mut().push(format!("tool {key} {what}")));
}

/// Settings over a bare main window.
fn settings_window(log: &Log) -> AppWindow {
    let ui = AppWindow::new().unwrap();
    // Tall enough for the longest page, as above.
    ui.window().set_size(LogicalSize::new(1240.0, 3000.0));
    settings_over(&ui, log);
    ui
}

/// Opens Settings over `ui`, shown, with its callbacks logged to `log`.
fn settings_over(ui: &AppWindow, log: &Log) {
    let s = ui.global::<SettingsUi<'_>>();
    s.set_limit_labels(strings(&["No limit", "Half link", "10 MB/s"]));
    s.set_language_names(strings(&["System", "English", "Deutsch", "Español"]));
    s.set_community(true);
    // Hidden in the app for now; the page is still checked here so it keeps working.
    s.set_nearby(true);
    s.set_project_url("https://example.org".into());
    let l = Rc::clone(log);
    s.on_look_changed(move |t, lang| l.borrow_mut().push(format!("look {t} {lang}")));
    let l = Rc::clone(log);
    s.on_import(move || l.borrow_mut().push("import".into()));
    let l = Rc::clone(log);
    s.on_configure(move |_| l.borrow_mut().push("configure".into()));
    let l = Rc::clone(log);
    s.on_pick_folder(move || l.borrow_mut().push("pick-folder".into()));
    let l = Rc::clone(log);
    s.on_open_folder(move || l.borrow_mut().push("open-folder".into()));
    let l = Rc::clone(log);
    s.on_page_changed(move |p| l.borrow_mut().push(format!("page {p}")));
    s.set_has_system(true);
    s.set_can_update(true);
    s.set_update_action("Download and restart".into());
    s.set_seed_mode(2);
    s.set_proxy_mode(2);
    s.set_host_proxies(model(vec![HostProxyRow { host: "example.com".into(), proxy: "direct".into() }]));
    s.set_logins(strings(&["files.example.net"]));
    let l = Rc::clone(log);
    s.on_set_autostart(move |on| l.borrow_mut().push(format!("autostart {on}")));
    let l = Rc::clone(log);
    s.on_set_seeding(move |mode, _| l.borrow_mut().push(format!("seeding {mode}")));
    let l = Rc::clone(log);
    s.on_set_proxy(move |mode, _| l.borrow_mut().push(format!("proxy {mode}")));
    let l = Rc::clone(log);
    s.on_forget_login(move |_| l.borrow_mut().push("forget".into()));
    let l = Rc::clone(log);
    s.on_close_window(move || l.borrow_mut().push("close-settings".into()));
    wire_more(ui, log);
    // Opened over the shown window, as the app does: the panel takes the keys.
    ui.show().unwrap();
    s.set_open(true);
}

/// The `More` global's callbacks, logged, with a little of everything to show.
/// The archive password prompt and the playlist picker's callbacks.
fn wire_unpack_and_playlists(ui: &AppWindow, log: &Log) {
    let l = Rc::clone(log);
    ui.on_unpack_password(move |_, secret, remember| {
        l.borrow_mut().push(format!("unpack-password {secret} {remember}"));
    });
    let l = Rc::clone(log);
    ui.on_playlist_toggle(move |i| l.borrow_mut().push(format!("playlist-toggle {i}")));
    let l = Rc::clone(log);
    ui.on_playlist_all(move |on| l.borrow_mut().push(format!("playlist-all {on}")));
    let l = Rc::clone(log);
    ui.on_playlist_filter(move |new, from, to, max| {
        l.borrow_mut().push(format!("playlist-filter {new} {from} {to} {max}"));
    });
    let l = Rc::clone(log);
    ui.on_playlist_quality(move |q| l.borrow_mut().push(format!("playlist-quality {q}")));
    let l = Rc::clone(log);
    ui.on_playlist_watch(move |on, every| l.borrow_mut().push(format!("playlist-watch {on} {every}")));
    let l = Rc::clone(log);
    ui.on_set_watch(move |on, every| l.borrow_mut().push(format!("set-watch {on} {every}")));
    let l = Rc::clone(log);
    ui.on_check_playlist(move || l.borrow_mut().push("check-playlist".into()));
    let l = Rc::clone(log);
    ui.on_catch_up_playlist(move || l.borrow_mut().push("catch-up-playlist".into()));
}

fn wire_more(ui: &AppWindow, log: &Log) {
    let m = ui.global::<More<'_>>();
    let rec = |name: &'static str| {
        let l = Rc::clone(log);
        move || l.borrow_mut().push(name.into())
    };
    macro_rules! log_args {
        ($on:ident, $name:literal, $($arg:ident),+) => {{
            let l = Rc::clone(log);
            m.$on(move |$($arg),+| { $(let _ = &$arg;)+ l.borrow_mut().push($name.into()) });
        }};
    }
    log_args!(on_set_priority_mode, "priority-mode", a);
    log_args!(on_save_queue, "save-queue", a, b, c, d);
    log_args!(on_remove_queue, "remove-queue", a);
    log_args!(on_save_site, "save-site", a, b, c, d, e);
    log_args!(on_reset_site, "reset-site", a);
    log_args!(on_rule_toggle, "rule-toggle", a);
    log_args!(on_rule_move, "rule-move", a, b);
    log_args!(on_rule_remove, "rule-remove", a);
    log_args!(on_rule_save, "rule-save", a, b);
    let l = Rc::clone(log);
    m.on_rule_edit(move |i| l.borrow_mut().push(format!("rule-edit {i}")));
    let l = Rc::clone(log);
    m.on_rule_add_hook(move |on, program, _, timeout| {
        l.borrow_mut().push(format!("rule-add-hook {on} {program} {timeout}"));
        true
    });
    let l = Rc::clone(log);
    m.on_rule_remove_hook(move |i| l.borrow_mut().push(format!("rule-remove-hook {i}")));
    log_args!(on_set_duplicates, "duplicates", a);
    log_args!(on_set_safety, "safety", a, b, c, d);
    log_args!(on_add_hook, "add-hook", a, b, c, d);
    log_args!(on_remove_hook, "remove-hook", a);
    log_args!(on_add_schedule, "add-schedule", a, b, c, d);
    log_args!(on_remove_schedule, "remove-schedule", a);
    log_args!(on_set_rpc, "rpc", a, b, c);
    log_args!(on_set_polite, "polite", a, b, c, d, e);
    log_args!(on_set_pac, "pac", a);
    log_args!(on_set_lan, "lan", a);
    log_args!(on_set_lan_name, "lan-name", a);
    m.on_lan_start_pairing(rec("lan-start"));
    m.on_lan_stop_pairing(rec("lan-stop"));
    let l = Rc::clone(log);
    m.on_lan_pair(move |addr, code| l.borrow_mut().push(format!("lan-pair {addr} {code}")));
    log_args!(on_lan_unpair, "lan-unpair", a);
    m.on_import_folder(rec("import-folder"));
    let l = Rc::clone(log);
    m.on_import_toggle(move |i| l.borrow_mut().push(format!("import-toggle {i}")));
    let l = Rc::clone(log);
    m.on_import_all(move |on| l.borrow_mut().push(format!("import-all {on}")));
    let l = Rc::clone(log);
    m.on_import_apply(move |start| l.borrow_mut().push(format!("import-apply {start}")));
    m.on_import_cancel(rec("import-cancel"));
    m.on_get_baler(rec("get-baler"));
    let l = Rc::clone(log);
    m.on_set_unpack(move |mode, trash, nested, suggest| {
        l.borrow_mut().push(format!("unpack {mode} {trash} {nested} {suggest}"));
    });
    m.set_queues(model(vec![QueueRow {
        name: "Overnight".into(),
        max_active: 1,
        limit: "2".into(),
        detail: "up to 1 at once".into(),
    }]));
    m.set_queue_names(strings(&["Overnight"]));
    m.set_hooks(strings(&["When finished: notify-send {name}"]));
    m.set_schedule(strings(&["Every day at 01:30"]));
    m.set_rpc_on(true);
    m.set_polite_on(true);
    m.set_polite_active(true);
    m.set_polite_idle("120".into());
    m.set_scanner(2);
}

fn popover(log: &Log) -> TrayPopover {
    let ui = TrayPopover::new().unwrap();
    ui.set_prefs(MiniPrefs {
        show_total: true,
        show_until: true,
        show_finish: true,
        show_limit: true,
        show_sleep: true,
        until_mask: 0b11_1111,
        ..MiniPrefs::default()
    });
    let rows = vec![model(vec![0, 1, 2]), model(vec![3, 4, 5])];
    ui.set_until_rows(model(rows));
    ui.set_items(model(vec![MiniItem {
        name: "ubuntu.iso".into(),
        rate: "61 MB/s".into(),
        ..MiniItem::default()
    }]));
    ui.set_totals(MiniTotals {
        speed: "61 MB/s".into(),
        hidden: 2,
        half_link: true,
        ..MiniTotals::default()
    });
    ui.set_show_quit(true);
    let rec = |name: &'static str| {
        let l = Rc::clone(log);
        move || l.borrow_mut().push(name.into())
    };
    ui.on_pause_all(rec("pause-all"));
    ui.on_open_main(rec("open-main"));
    ui.on_toggle_sleep(rec("sleep"));
    ui.on_quit(rec("quit"));
    ui.on_dismiss(rec("dismiss"));
    let l = Rc::clone(log);
    ui.on_pause_until(move |i| l.borrow_mut().push(format!("until {i}")));
    let l = Rc::clone(log);
    ui.on_set_limit(move |i| l.borrow_mut().push(format!("limit {i}")));
    let l = Rc::clone(log);
    ui.on_finish_by(move |_, _, _| l.borrow_mut().push("finish".into()));
    ui
}

#[test]
fn main_window_is_operable_by_keyboard() {
    i_slint_backend_testing::init_no_event_loop();
    let stops = stops(main_window, 42);
    assert_reaches(
        "main",
        &stops,
        &[
            "settings",
            "website",
            "community",
            "filter",
            "pause-all",
            "select",
            "act up",
            "act down",
            "toggle",
            "toast 0",
            "toast 1",
            "toast close",
        ],
    );
}

#[test]
fn settings_is_operable_by_keyboard() {
    i_slint_backend_testing::init_no_event_loop();
    let stops = stops(settings_window, 45);
    assert_reaches(
        "settings",
        &stops,
        &[
            "page 1",
            "page 4",
            "page 5",
            "page 6",
            "page 12",
            "pick-folder",
            "open-folder",
            "configure",
            "autostart true",
            "import",
            "import-folder",
            "duplicates",
        ],
    );
}

#[test]
fn appearance_settings_are_operable_by_keyboard() {
    i_slint_backend_testing::init_no_event_loop();
    let appearance = |log: &Log| {
        let ui = settings_window(log);
        ui.global::<SettingsUi<'_>>().set_page(14);
        ui
    };
    assert_reaches("appearance", &stops(appearance, 30), &["look 1 0", "look 0 2"]);
}

#[test]
fn popover_is_operable_by_keyboard() {
    i_slint_backend_testing::init_no_event_loop();
    let stops = stops(popover, 30);
    assert_reaches(
        "popover",
        &stops,
        &["pause-all", "open-main", "until 0", "until 5", "limit 0", "limit 3", "sleep", "quit"],
    );
    // The deadline picker opens from the keyboard with focus inside, and setting it works.
    let log = Log::default();
    let ui = popover(&log);
    ui.show().unwrap();
    // The deadline button is the stop after the last "pause until" chip; Enter there logs nothing.
    let finish = stops.iter().position(|s| s == "until 5").map_or(0, |i| i + 2);
    assert_eq!(stops.get(finish - 1).map(String::as_str), Some(""), "{stops:?}");
    for _ in 0..finish {
        press(ui.window(), Key::Tab);
    }
    press(ui.window(), Key::Return);
    // Today, Tomorrow, −, +, −, +, then "Finish by".
    for _ in 0..6 {
        press(ui.window(), Key::Tab);
    }
    press(ui.window(), Key::Return);
    assert_eq!(log.borrow().as_slice(), ["finish"], "stops: {stops:?}");
    press(ui.window(), Key::Escape);
    assert_eq!(log.borrow().last().map(String::as_str), Some("dismiss"));
}

fn find(root: &impl Scope, label: &str) -> ElementHandle {
    let wanted = label.to_owned();
    root.query()
        .match_predicate(move |e| e.accessible_label().is_some_and(|l| l == wanted))
        .find_first()
        .unwrap_or_else(|| panic!("{label} is missing"))
}

/// Real pointer events catch actions hidden behind a popover or outside a clipped viewport.
fn click(ui: &AppWindow, label: &str) {
    find(ui, label).mock_single_click(PointerEventButton::Left);
}

fn shortcut(ui: &AppWindow, modifier: Key, key: impl Into<SharedString>) {
    ui.window().dispatch_event(WindowEvent::KeyPressed { text: modifier.into() });
    press(ui.window(), key);
    ui.window().dispatch_event(WindowEvent::KeyReleased { text: modifier.into() });
}

#[test]
fn a_finished_download_names_its_actions() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = main_window(&log);
    ui.set_detail(Detail { done: true, ..ui.get_detail() });
    ui.show().unwrap();
    // Words on the buttons; the rest is in a menu that names each action.
    click(&ui, "Show in folder");
    assert_eq!(log.borrow().last().map(String::as_str), Some("open-folder"));
    find(&ui, "More actions");
}

#[test]
fn the_library_heading_links_to_what_is_saving() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = main_window(&log);
    ui.show().unwrap();
    ui.set_filter("library".into());
    ui.set_lib_title("Library".into());
    let links = |ui: &AppWindow, label: &str| ElementHandle::find_by_accessible_label(ui, label).count();
    // Nothing saving: the heading has no link.
    assert_eq!(links(&ui, "Saving 3"), 0);
    ui.set_show_strip(true);
    ui.set_strip(SavingStrip { count: 3, needs: 0 });
    // The link and the words inside it.
    assert_eq!(links(&ui, "Saving 3"), 2);
    // What needs the person is part of the same link, and it opens the Saving view.
    ui.set_strip(SavingStrip { count: 3, needs: 1 });
    click(&ui, "Saving 3, 1 need you");
    assert_eq!(log.borrow().last().map(String::as_str), Some("filter"));
}

#[test]
fn the_speed_chart_shows_only_while_there_is_speed() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = main_window(&log);
    ui.show().unwrap();
    let charts = |ui: &AppWindow| {
        ElementHandle::find_by_accessible_label(ui, "Speed over the last 60 seconds").count()
    };
    ui.set_detail(Detail { graph_line: SharedString::new(), ..ui.get_detail() });
    assert_eq!(charts(&ui), 0);
    ui.set_detail(Detail { graph_line: "M0 60 L300 10".into(), ..ui.get_detail() });
    assert_eq!(charts(&ui), 1);
    // A finished download has no chart either way.
    ui.set_detail(Detail { done: true, ..ui.get_detail() });
    assert_eq!(charts(&ui), 0);
}

#[test]
fn help_is_offered_beside_what_went_wrong() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = main_window(&log);
    ui.show().unwrap();
    let ask = "Ask about this on the Amazynk! Discord";
    let asks = |ui: &AppWindow| ElementHandle::find_by_accessible_label(ui, ask).count();
    // A download that is doing fine says nothing about it, and neither does one that only
    // needs the person (a login, say).
    ui.set_detail(Detail { note: "Waiting for its turn.".into(), ..ui.get_detail() });
    assert_eq!(asks(&ui), 0);
    ui.set_detail(Detail { note: "Login needed.".into(), warn: true, ..ui.get_detail() });
    assert_eq!(asks(&ui), 0);
    ui.set_detail(Detail {
        note_title: "What went wrong".into(),
        note: "The server refused the connection.".into(),
        warn: true,
        ask_help: true,
        ..ui.get_detail()
    });
    click(&ui, ask);
    assert_eq!(log.borrow().last().map(String::as_str), Some("community"));
    // Nor does it show when there is nowhere to ask.
    ui.set_community(false);
    assert_eq!(asks(&ui), 0);

    // The same under a media tool that failed, and only then.
    ui.set_community(true);
    ui.set_detail(Detail::default());
    let tool = |warn: bool| ToolCard {
        key: "ytdlp".into(),
        name: "yt-dlp".into(),
        status: if warn { "Couldn't get yt-dlp.".into() } else { SharedString::new() },
        warn,
        ..ToolCard::default()
    };
    ui.set_filter("tools".into());
    ui.set_media_tools(model(vec![tool(false)]));
    assert_eq!(asks(&ui), 0);
    ui.set_media_tools(model(vec![tool(true)]));
    log.borrow_mut().clear();
    click(&ui, ask);
    assert_eq!(log.borrow().as_slice(), ["community"]);
}

#[test]
fn about_names_the_maker_and_its_other_apps() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = settings_window(&log);
    let opened = Rc::new(RefCell::new(Vec::new()));
    let o = Rc::clone(&opened);
    ui.global::<SettingsUi<'_>>().on_open_url(move |url| o.borrow_mut().push(url.to_string()));
    let o = Rc::clone(&opened);
    ui.global::<SettingsUi<'_>>().on_open_community(move || o.borrow_mut().push("community".into()));
    ui.global::<SettingsUi<'_>>().set_page(4);
    ui.show().unwrap();
    let about = panel(&ui);
    for label in [
        "Amazynk! (amazynk.com)",
        "Join the Amazynk! community on Discord",
        "Project page",
        "Zynk. Sends files straight between your devices, at any size, end-to-end encrypted.",
        "Baler. A fast, safe archive manager for everyone. Your files stay on your device.",
        "Specular. A fast viewer for photos, camera RAW, HDR, video and audio.",
        "Pagebara. A fast PDF viewer and editor for everyone. Your documents stay on your device.",
    ] {
        find(&about, label).invoke_accessible_default_action();
    }
    assert_eq!(
        opened.borrow().as_slice(),
        [
            "https://amazynk.com/",
            "community",
            "https://example.org",
            "https://zynk.it/",
            "https://amazynk.com/baler/",
            "https://amazynk.com/specular/",
            "https://amazynk.com/pagebara/",
        ]
    );
    let dozed = "Dozed. Pauses background apps to save power.";
    let settings = ui.global::<SettingsUi<'_>>();
    settings.set_is_linux(false);
    assert!(ElementHandle::find_by_accessible_label(&ui, dozed).next().is_none());
    settings.set_is_linux(true);
    find(&about, dozed).invoke_accessible_default_action();
    assert_eq!(opened.borrow().last().unwrap(), "https://amazynk.com/dozed/");
    settings.set_is_linux(false);
    assert!(ElementHandle::find_by_accessible_label(&ui, dozed).next().is_none());

    // A build that names no repository has no "Project page" beside the maker's link.
    ui.global::<SettingsUi<'_>>().set_project_url(SharedString::new());
    assert!(ElementHandle::find_by_accessible_label(&ui, "Project page").next().is_none());
}

#[test]
fn tools_and_settings_stay_in_view_below_many_follows() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = main_window(&log);
    ui.set_is_macos(true);
    ui.window().set_size(LogicalSize::new(960., 560.));
    ui.set_follows(model(
        (1..=30)
            .map(|n| FollowItem {
                key: format!("group:{n}").into(),
                title: format!("Field notes {n}").into(),
                ..Default::default()
            })
            .collect(),
    ));
    ui.show().unwrap();
    let tools = find(&ui, "Tools");
    let settings = find(&ui, "Settings");
    assert!(tools.absolute_position().y + tools.size().height <= settings.absolute_position().y);
    // Who makes Haul and where to talk to them: one line under the two rows, still in view.
    let maker = find(&ui, "Amazynk! (amazynk.com)");
    let community = find(&ui, "Join the Amazynk! community on Discord");
    assert!(settings.absolute_position().y + settings.size().height <= maker.absolute_position().y);
    assert!(maker.absolute_position().y + maker.size().height <= 560.);
    assert!(maker.size().height < settings.size().height);
    assert!((maker.absolute_position().y - community.absolute_position().y).abs() < 1.);
    click(&ui, "Settings");
    // The sidebar has no row for the shortcut reference; its key still opens it.
    shortcut(&ui, Key::Control, "/");
    assert_eq!(log.borrow().as_slice(), ["settings", "shortcuts"]);
    ui.invoke_open_add();
    assert!(!ui.get_can_open_shortcuts());
    log.borrow_mut().clear();
    shortcut(&ui, Key::Control, "/");
    assert!(!log.borrow().iter().any(|action| action == "shortcuts"));
    assert!(!ui.get_can_open_shortcuts());
}

#[test]
fn pasted_links_have_distinct_quick_save_and_options_actions() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = main_window(&log);
    ui.show().unwrap();
    let link = "https://files.example.org/maps/terrain-map.zip";
    ui.set_card(SaveCard { shown: true, title: "terrain-map.zip".into(), ..Default::default() });
    let submitted = Rc::new(RefCell::new(SharedString::new()));
    let form = Rc::clone(&submitted);
    ui.on_submit_add(move |f| *form.borrow_mut() = f.links);
    for action in [
        "Save this link",
        "Return",
        "Options…",
        "Add download with options",
        "Mac",
        "PC",
        "Tab",
        "Focused shortcut",
    ] {
        ui.invoke_type_in(link.into());
        log.borrow_mut().clear();
        match action {
            "Return" => press(ui.window(), Key::Return),
            "Mac" | "PC" => {
                let mac = action == "Mac";
                ui.set_is_macos(mac);
                shortcut(&ui, Key::Control, Key::Return);
            }
            "Focused shortcut" => {
                ui.set_is_macos(true);
                press(ui.window(), Key::Tab);
                shortcut(&ui, Key::Control, Key::Return);
            }
            "Tab" => {
                press(ui.window(), Key::Tab);
                press(ui.window(), Key::Tab);
                press(ui.window(), Key::Return);
            }
            label => click(&ui, label),
        }
        if matches!(action, "Save this link" | "Return") {
            assert!(!ui.get_adding(), "{action}");
            assert_eq!(*log.borrow(), ["add"], "{action}");
        } else {
            assert!(ui.get_adding(), "{action} should open options");
            assert!(!log.borrow().iter().any(|event| event == "add"), "{action} submitted a download");
            click(&ui, "Add these downloads");
            assert_eq!(submitted.borrow().as_str(), link, "{action} lost the pasted link");
            *submitted.borrow_mut() = SharedString::new();
            click(&ui, "Cancel");
        }
    }
    let page = "https://media.example.org/watch/abc123";
    ui.set_card(SaveCard { shown: true, page: true, ..Default::default() });
    let lookups = Rc::new(RefCell::new(Vec::new()));
    let finds = Rc::clone(&lookups);
    ui.on_find_video(move |url| finds.borrow_mut().push(url));
    ui.invoke_type_in(page.into());
    ui.set_is_macos(true);
    shortcut(&ui, Key::Control, Key::Return);
    assert!(ui.get_adding());
    assert_eq!(*lookups.borrow(), Vec::<SharedString>::new());
    click(&ui, "Cancel");
    ui.invoke_type_in(page.into());
    press(ui.window(), Key::Return);
    assert!(ui.get_adding());
    assert_eq!(lookups.borrow().as_slice(), &[SharedString::from(page)]);
    click(&ui, "Cancel");
    ui.set_card(SaveCard::default());
    ui.invoke_type_in("terrain".into());
    press(ui.window(), Key::Return);
    ui.set_is_macos(true);
    shortcut(&ui, Key::Control, "n");
    assert!(ui.get_adding());
    click(&ui, "Add these downloads");
    assert_eq!(submitted.borrow().as_str(), "", "a library search was copied into the form");
}

#[test]
fn advanced_download_actions_stay_reachable_at_minimum_size() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = main_window(&log);
    ui.window().set_size(LogicalSize::new(960., 560.));
    ui.show().unwrap();
    ui.invoke_open_add();
    click(&ui, "More options");
    assert!(ui.get_add_advanced());
    let footer = find(&ui, "Add these downloads");
    let original_position = footer.absolute_position();
    let bottom = original_position.y + footer.size().height;
    assert!(bottom <= 560., "Add extends below the window at {bottom}");
    let field = find(&ui, "Links to download");
    field.scroll(0., -800.);
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(300));
    let password = find(&ui, "Password");
    assert!(
        password.absolute_position().y < footer.absolute_position().y,
        "advanced fields must scroll into view"
    );
    assert_eq!(find(&ui, "Add these downloads").absolute_position(), original_position);
    click(&ui, "Add these downloads");
    assert_eq!(log.borrow().last().map(String::as_str), Some("submit-add"));
    click(&ui, "Cancel");
    assert!(!ui.get_adding());
}

#[test]
fn narrow_windows_keep_the_queue_readable_and_details_available() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = main_window(&log);
    ui.window().set_size(LogicalSize::new(960., 560.));
    ui.show().unwrap();
    assert!(!ui.get_details_visible());
    let row = find(&ui, "ubuntu.iso");
    assert!(row.size().width > 600., "row width {}", row.size().width);
    click(&ui, "Show details");
    assert!(ui.get_details_visible());
    let details = find(&ui, "Details: ubuntu.iso");
    assert!(details.size().width > 600.);
    press(ui.window(), Key::Escape);
    assert!(!ui.get_details_visible());
    ui.window().set_size(LogicalSize::new(1440., 900.));
    assert!(ui.get_details_visible());
    let row = find(&ui, "ubuntu.iso");
    let details = find(&ui, "Details: ubuntu.iso");
    assert!(row.absolute_position().x + row.size().width <= details.absolute_position().x + 1.);
}

#[test]
fn browser_settings_show_real_contact_and_manual_setup_only_after_failure() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let ui = settings_window(&Log::default());
    let settings = ui.global::<SettingsUi<'_>>();
    settings.set_page(3);
    settings.set_browser_setup(haul_ui::BrowserSetup::Ready);
    ui.show().unwrap();
    let has = |label: &str| ElementHandle::find_by_accessible_label(&ui, label).next().is_some();
    assert!(has("Ready. Open the Haul extension in your browser to test the connection."));
    assert!(has("Check again"));
    assert!(!has("Copy the command"));
    settings.set_browser_contact("14:30".into());
    assert!(has("Last browser contact: 14:30"));
    settings.set_browser_setup(haul_ui::BrowserSetup::Failed);
    settings.set_browser_error("Could not write the manifest".into());
    let checks = Rc::new(std::cell::Cell::new(0));
    let count = Rc::clone(&checks);
    settings.on_check_browser(move || count.set(count.get() + 1));
    click(&ui, "Retry setup");
    assert_eq!(checks.get(), 1);
    assert!(has("Copy the command"));
    settings.set_browser_setup(haul_ui::BrowserSetup::Isolated);
    assert!(!has("Retry setup"));
    assert!(!has("Copy the command"));
}

/// A locked archive: the password prompt is labelled and sends the password with "remember".
#[test]
fn archive_password_prompt() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = main_window(&log);
    ui.set_detail(Detail {
        id: "1".into(),
        name: "photos.7z".into(),
        unpack: 5,
        unpack_text: "This archive is locked. Enter its password to unpack it.".into(),
        can_open_baler: true,
        ..Detail::default()
    });
    ui.show().unwrap();
    assert_labelled("archive password", &ui);
    assert_eq!(find(&ui, "Unpacking").accessible_role(), Some(AccessibleRole::Groupbox));
    let field = ElementQuery::from_root(&ui)
        .match_accessible_role(AccessibleRole::TextInput)
        .find_all()
        .into_iter()
        .find(|e| e.accessible_label().is_some_and(|l| l == "Archive password"))
        .expect("a password field");
    field.set_accessible_value("open sesame");
    find(&ui, "Remember for this site").invoke_accessible_default_action();
    find(&ui, "Unpack with this password").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("unpack-password open sesame true"));
    assert_eq!(field.accessible_value().unwrap(), "", "the password doesn't linger on screen");
    find(&ui, "Open the archive in Baler").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("act open-baler"));
}

/// An archive's actions: unpack, and without baler the one-time suggestion.
#[test]
fn unpack_actions() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = main_window(&log);
    let detail = |unpack: i32| Detail {
        id: "1".into(),
        name: "photos.zip".into(),
        has_folder: true,
        unpack,
        unpack_text: "text".into(),
        unpack_into: "/d/photos".into(),
        ..Detail::default()
    };
    ui.set_detail(detail(1));
    ui.show().unwrap();
    assert_labelled("unpack offer", &ui);
    find(&ui, "Unpack with Baler").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("act unpack"));
    ui.set_detail(detail(9));
    assert_labelled("baler suggestion", &ui);
    find(&ui, "Get Baler, the archiver").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("act get-baler"));
    find(&ui, "Don't suggest Baler again").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("act no-baler"));
    ui.set_detail(detail(7));
    find(&ui, "Show the unpacked files").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("act open-unpacked"));
    ui.set_detail(detail(8));
    find(&ui, "Unpack again").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("act unpack"));
}

/// The playlist picker: every video is a labelled checkbox, and the filters, choice buttons and
/// quality are reachable; a single-only site shows why instead.
#[test]
fn playlist_picker() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = main_window(&log);
    ui.show().unwrap();
    // As a playlist from the browser opens it: its link is in the links field.
    ui.invoke_open_add_with("https://archive.org/details/talks".into());
    let links = find(&ui, "Links to download");
    assert_eq!(links.accessible_value().as_deref(), Some("https://archive.org/details/talks"));
    let entry = |title: &str, selected: bool| haul_ui_markup::main::EntryRow {
        title: title.into(),
        info: "12:00 · 2024-05-31".into(),
        selected,
        seen: false,
    };
    ui.set_add_page(PageFind {
        state: 2,
        url: "https://archive.org/details/talks".into(),
        title: "Talks".into(),
        info: "Internet Archive · 2 videos".into(),
        playlist: true,
        bulk: true,
        entries: model(vec![entry("Opening keynote", true), entry("Closing panel", false)]),
        chosen: "1 of 2 chosen".into(),
        ..PageFind::default()
    });
    assert_labelled("playlist picker", &ui);
    let keynote = find(&ui, "Opening keynote");
    assert_eq!(keynote.accessible_role(), Some(AccessibleRole::Checkbox));
    assert_eq!(keynote.accessible_checked(), Some(true));
    find(&ui, "Closing panel").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("playlist-toggle 1"));
    find(&ui, "Choose every video shown").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("playlist-all true"));
    find(&ui, "Choose no video").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("playlist-all false"));
    find(&ui, "Up to 720p").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("playlist-quality 2"));
    find(&ui, "Only new since last time").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("playlist-filter true   "));
    find(&ui, "Apply the filters").invoke_accessible_default_action();
    assert!(log.borrow().last().unwrap().starts_with("playlist-filter false"));
    for wanted in ["Published from", "Published until", "At most this many videos", "Quality for every video"]
    {
        find(&ui, wanted);
    }
    find(&ui, "Watch for new videos").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("playlist-watch true 0"));
    assert!(ElementHandle::find_by_accessible_label(&ui, "Every week").next().is_none(), "only when on");
    let page = ui.get_add_page();
    ui.set_add_page(PageFind { watch: true, watch_every: 1, ..page });
    assert_labelled("watched playlist picker", &ui);
    assert_eq!(find(&ui, "Every day").accessible_checked(), Some(true));
    find(&ui, "Every week").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("playlist-watch true 2"));

    ui.set_add_page(PageFind {
        state: 2,
        url: "https://www.youtube.com/@x".into(),
        title: "A channel".into(),
        playlist: true,
        bulk: false,
        policy_note: "Haul doesn't download whole playlists or channels from YouTube.".into(),
        ..PageFind::default()
    });
    assert_labelled("single-only playlist", &ui);
    assert!(ElementHandle::find_by_accessible_label(&ui, "Videos").next().is_none());
    assert!(ElementHandle::find_by_accessible_label(&ui, "Choose every video shown").next().is_none());
}

/// A followed playlist's header: watching it, how often, "Check now", and "Get all now" while
/// videos wait.
#[test]
fn playlist_watch_box() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = main_window(&log);
    ui.set_filter("group:7".into());
    ui.show().unwrap();
    let head = |on: bool, checking: bool| FollowHead {
        key: "group:7".into(),
        title: "Talks".into(),
        letter: "T".into(),
        on,
        every: 1,
        note: "Checked 09:00 · 2 new videos added".into(),
        checking,
        ..FollowHead::default()
    };
    ui.set_follow(head(false, false));
    assert_labelled("unwatched playlist", &ui);
    let check = find(&ui, "Watch for new videos");
    assert_eq!(
        (check.accessible_role(), check.accessible_checked()),
        (Some(AccessibleRole::Checkbox), Some(false))
    );
    check.invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("set-watch true 1"));
    assert!(ElementHandle::find_by_accessible_label(&ui, "Check Talks for new videos now").next().is_none());

    ui.set_follow(head(true, false));
    assert_labelled("watched playlist", &ui);
    find(&ui, "New videos in Talks");
    find(&ui, "Every 6 hours").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("set-watch true 0"));
    find(&ui, "Check Talks for new videos now").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("check-playlist"));
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Add all 12 waiting videos from Talks now")
            .next()
            .is_none()
    );
    ui.set_follow(FollowHead { pending: 12, ..head(true, false) });
    assert_labelled("playlist with videos waiting", &ui);
    find(&ui, "Add all 12 waiting videos from Talks now").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("catch-up-playlist"));
    ui.set_follow(FollowHead { pending: 12, ..head(true, true) });
    let busy = find(&ui, "Check Talks for new videos now");
    assert_eq!(busy.accessible_enabled(), Some(false));
    assert_eq!(find(&ui, "Add all 12 waiting videos from Talks now").accessible_enabled(), Some(false));
}

/// Settings › After a download: the Unpacking section's choices and "Get Baler".
#[test]
fn unpacking_settings() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let settings = settings_window(&log);
    let m = settings.global::<More<'_>>();
    m.set_baler_text("Baler isn't installed. Haul uses it to unpack archives.".into());
    m.set_baler_action("Get Baler".into());
    settings.show().unwrap();
    settings.global::<SettingsUi<'_>>().set_page(15);
    assert_labelled("unpacking settings", &panel(&settings));
    find(&settings, "Unpack it").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("unpack 2 false false true"));
    find(&settings, "Move the archive to the Trash after unpacking").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("unpack 1 true false true"));
    find(&settings, "Suggest Baler when it isn't installed").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("unpack 1 false false false"));
    find(&settings, "Get Baler, the archiver").invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("get-baler"));
}

#[test]
fn every_control_is_labelled() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = main_window(&log);
    ui.show().unwrap();
    let n = assert_labelled("main", &ui);
    assert!(n >= 20, "only {n} controls");
    // Every default action does something.
    for (role, label, e) in controls(&ui) {
        let before = log.borrow().len();
        e.invoke_accessible_default_action();
        let acted = log.borrow().len() > before || role == AccessibleRole::RadioButton;
        // These open a menu or the add dialog, or toggle the inspector, inside the markup.
        let local = [
            "Speed limit and deadline",
            "Add download with options",
            "Follow a playlist…",
            "Hide details",
            "More actions",
        ];
        assert!(acted || local.contains(&label.as_str()), "{role:?} {label:?} did nothing");
    }

    // The add dialog with its advanced part, and a download that wants a login or a new link, in
    // the inspector that "Hide details" just closed.
    ui.set_inspector(true);
    ui.invoke_open_add();
    ui.set_add_advanced(true);
    ui.set_add_torrent("debian.torrent".into());
    ui.set_detail(Detail {
        id: "1".into(),
        name: "data.parquet".into(),
        login: true,
        login_host: "data.example.org".into(),
        can_refresh: true,
        ..Detail::default()
    });
    assert_labelled("add dialog and login", &ui);
    for wanted in
        ["Add these downloads", "Choose .torrent file…", "Remove the torrent file", "Log in", "Mirrors"]
    {
        assert!(ElementHandle::find_by_accessible_label(&ui, wanted).next().is_some(), "{wanted} is missing");
    }
    let add = ElementHandle::find_by_accessible_label(&ui, "Add these downloads").next().unwrap();
    add.invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("submit-add"));
    let refresh =
        ElementHandle::find_by_accessible_label(&ui, "Give this download a fresh link").next().unwrap();
    refresh.invoke_accessible_default_action();
    assert!(ElementHandle::find_by_accessible_label(&ui, "Use this link").next().is_some());

    let settings = settings_window(&log);
    settings.show().unwrap();
    for page in 0..16 {
        settings.global::<SettingsUi<'_>>().set_page(page);
        assert_labelled(&format!("settings page {page}"), &panel(&settings));
    }
    settings.global::<SettingsUi<'_>>().set_page(14);
    let dark = ElementHandle::find_by_accessible_label(&settings, "Dark").next().unwrap();
    assert_eq!(dark.accessible_role(), Some(AccessibleRole::RadioButton));
    dark.invoke_accessible_default_action();
    assert_eq!(settings.global::<SettingsUi<'_>>().get_theme_choice(), 1);

    let pop = popover(&log);
    pop.show().unwrap();
    assert_labelled("popover", &pop);
}

#[test]
fn bundled_translations_reach_the_tree() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = main_window(&log);
    slint::select_bundled_translation("de").unwrap();
    assert!(ElementHandle::find_by_accessible_label(&ui, "Einstellungen").next().is_some());
    slint::select_bundled_translation("es").unwrap();
    assert!(ElementHandle::find_by_accessible_label(&ui, "Ajustes").next().is_some());
    slint::select_bundled_translation("en").unwrap();
    assert!(ElementHandle::find_by_accessible_label(&ui, "Settings").next().is_some());
}

/// Settings is modal over the main window, as the add dialog is: Tab and Shift+Tab go round its
/// own controls, and Escape or its close button close it and give the keys back to the window.
#[test]
fn settings_keeps_focus() {
    i_slint_backend_testing::init_no_event_loop();
    // The window behind logs to its own list, which must stay empty while Settings is open.
    let open = |log: &Log, behind: &Log| {
        let ui = main_window(behind);
        settings_over(&ui, log);
        ui
    };
    for key in [Key::Tab, Key::Backtab] {
        for presses in [1, 12, 40, 90] {
            let (log, behind) = (Log::default(), Log::default());
            let ui = open(&log, &behind);
            for _ in 0..presses {
                press(ui.window(), key);
            }
            press(ui.window(), Key::Return);
            // Enter may close Settings (its close button is the last stop); it never reaches behind.
            assert!(behind.borrow().is_empty(), "{presses} × {key:?} left Settings: {:?}", behind.borrow());
        }
    }
    for tabs in [0, 5] {
        let (log, behind) = (Log::default(), Log::default());
        let ui = open(&log, &behind);
        for _ in 0..tabs {
            press(ui.window(), Key::Tab);
        }
        press(ui.window(), Key::Escape);
        assert!(!ui.global::<SettingsUi<'_>>().get_open(), "Escape after {tabs} Tab(s) left Settings open");
        assert_eq!(log.borrow().last().map(String::as_str), Some("close-settings"));
        // The window has its keys again: Space pauses the selected download.
        press(ui.window(), " ");
        assert_eq!(behind.borrow().last().map(String::as_str), Some("toggle"), "{:?}", behind.borrow());
    }
    if queryable() {
        let (log, behind) = (Log::default(), Log::default());
        let ui = open(&log, &behind);
        find(&panel(&ui), "Close").invoke_accessible_default_action();
        assert!(!ui.global::<SettingsUi<'_>>().get_open());
        assert_eq!(log.borrow().last().map(String::as_str), Some("close-settings"));
    }
}

/// The add dialog is modal: Tab and Shift+Tab go round its own controls only, wrapping at
/// either end, and Escape cancels it wherever focus is inside.
#[test]
fn add_dialog_keeps_focus() {
    i_slint_backend_testing::init_no_event_loop();
    let open = |log: &Log| {
        let ui = main_window(log);
        ui.invoke_open_add();
        log.borrow_mut().clear();
        ui
    };
    let mine = ["submit-add", "pick-torrent", "clear-torrent", "links-changed", "clear-video"];
    let outside = |stops: &[String]| -> Vec<String> {
        stops.iter().filter(|s| s.split('+').any(|a| !a.is_empty() && !mine.contains(&a))).cloned().collect()
    };
    // Twice round the dialog each way: Enter only ever reaches its own controls.
    let forward = stops(open, 24);
    assert!(outside(&forward).is_empty(), "Tab left the add dialog: {forward:?}");
    assert_reaches("add dialog", &forward, &["submit-add", "pick-torrent"]);
    let back = stops_by(Key::Backtab, open, 24);
    assert!(outside(&back).is_empty(), "Shift+Tab left the add dialog: {back:?}");
    assert_reaches("add dialog backwards", &back, &["submit-add", "pick-torrent"]);
    // Shift+Tab from the links field (where it opens) wraps to the last control, "Add".
    assert_eq!(back.first().map(String::as_str), Some("submit-add"), "{back:?}");

    // Escape cancels from inside the dialog: from the links field, and from a later stop.
    for tabs in [0, 3] {
        let log = Log::default();
        let ui = open(&log);
        ui.show().unwrap();
        assert!(ui.get_adding());
        for _ in 0..tabs {
            press(ui.window(), Key::Tab);
        }
        press(ui.window(), Key::Escape);
        assert!(!ui.get_adding(), "Escape after {tabs} Tab(s) left the dialog open");
        assert!(log.borrow().iter().all(|a| a != "submit-add"));
    }
    // The dialog is labelled as one group for assistive technology.
    if queryable() {
        let log = Log::default();
        let ui = open(&log);
        ui.show().unwrap();
        assert!(
            ui.query()
                .match_accessible_role(AccessibleRole::Groupbox)
                .match_predicate(|e| e.accessible_label().is_some_and(|label| label == "Add download"))
                .find_first()
                .is_some()
        );
    }
}

#[test]
fn a_live_stream_can_stop_after_a_while() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = main_window(&log);
    let l = Rc::clone(&log);
    ui.on_submit_add(move |f| {
        l.borrow_mut().push(format!("submit {} {} {}", f.found, f.format_id, f.record_mins));
    });
    ui.show().unwrap();
    ui.invoke_open_add();
    let row = |id: &str, label: &str| FormatRow { id: id.into(), label: label.into(), detail: "".into() };
    let page = |live: bool| PageFind {
        state: 2,
        url: "https://live.example.com/news.m3u8".into(),
        title: "news.m3u8".into(),
        info: "Live · 2 formats".into(),
        formats: model(vec![row("best", "Best available"), row("800000", "360p")]),
        best: "best".into(),
        live,
        ..PageFind::default()
    };
    // On demand: no length to choose.
    ui.set_add_page(page(false));
    assert!(ElementHandle::find_by_accessible_label(&ui, "Stop recording after 1 hour").next().is_none());

    ui.set_add_page(page(true));
    assert_labelled("add dialog with a live stream", &ui);
    let group = ElementHandle::find_by_accessible_label(&ui, "Stop recording after").next().unwrap();
    assert_eq!(group.accessible_role(), Some(AccessibleRole::Groupbox));
    let until = ElementHandle::find_by_accessible_label(&ui, "Record until stopped").next().unwrap();
    assert_eq!(until.accessible_role(), Some(AccessibleRole::Button));
    assert_eq!(until.accessible_checked(), Some(true), "records until stopped unless asked");
    let hour = ElementHandle::find_by_accessible_label(&ui, "Stop recording after 1 hour").next().unwrap();
    hour.invoke_accessible_default_action();
    assert_eq!(hour.accessible_checked(), Some(true));
    assert_eq!(until.accessible_checked(), Some(false));
    for wanted in ["Stop recording after 15 minutes", "Stop recording after 2 hours"] {
        assert!(ElementHandle::find_by_accessible_label(&ui, wanted).next().is_some(), "{wanted} is missing");
    }
    let add = ElementHandle::find_by_accessible_label(&ui, "Add these downloads").next().unwrap();
    add.invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("submit true best 60"));
}

#[test]
fn login_fields_start_empty_for_each_download() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let ui = main_window(&Log::default());
    let login = |id: &str| Detail { id: id.into(), name: "a.iso".into(), login: true, ..Detail::default() };
    ui.set_detail(login("1"));
    ui.show().unwrap();
    let field = |label: &str| {
        let inputs = ElementQuery::from_root(&ui).match_accessible_role(AccessibleRole::TextInput).find_all();
        inputs.into_iter().find(|e| e.accessible_label().is_some_and(|l| l == label)).unwrap()
    };
    field("User name").set_accessible_value("alice");
    assert_eq!(field("User name").accessible_value().unwrap(), "alice");
    ui.set_detail(login("2"));
    // `changed` handlers run on the next pass of the event loop.
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(16));
    assert_eq!(field("User name").accessible_value().unwrap(), "");
}

/// A download whose SSH key is locked: the prompt is labelled, and unlocking sends the
/// passphrase with the "remember" choice.
#[test]
fn passphrase_prompt() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = main_window(&log);
    ui.set_detail(Detail {
        id: "1".into(),
        name: "backup.tar".into(),
        passphrase: true,
        login_host: "sftp.example.org".into(),
        ..Detail::default()
    });
    ui.show().unwrap();
    assert_labelled("passphrase prompt", &ui);
    let field = ElementQuery::from_root(&ui)
        .match_accessible_role(AccessibleRole::TextInput)
        .find_all()
        .into_iter()
        .find(|e| e.accessible_label().is_some_and(|l| l == "Key passphrase"))
        .expect("a passphrase field");
    field.set_accessible_value("hunter2");
    let remember = ElementHandle::find_by_accessible_label(&ui, "Remember in Haul's vault").next().unwrap();
    assert_eq!(remember.accessible_role(), Some(AccessibleRole::Checkbox));
    remember.invoke_accessible_default_action();
    let unlock = ElementHandle::find_by_accessible_label(&ui, "Unlock the key and resume").next().unwrap();
    unlock.invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("passphrase hunter2 true"));
    // The field is cleared so the secret doesn't linger on screen.
    assert_eq!(field.accessible_value().unwrap(), "");
}

/// Nearby computers: pairing is reachable by keyboard and a typed code goes to the right peer.
#[test]
fn lan_pairing() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = settings_window(&log);
    let m = ui.global::<More<'_>>();
    m.set_lan_on(true);
    m.set_lan_found(model(vec![LanFoundRow {
        name: "Desk".into(),
        short: "AB12-CD34".into(),
        addr: "192.168.1.20:7070".into(),
        paired: false,
    }]));
    m.set_lan_peers(model(vec![LanPeerRow {
        name: "Laptop".into(),
        short: "EF56-7890".into(),
        addr: "192.168.1.30:7070".into(),
        fingerprint: "ef567890".into(),
        online: true,
    }]));
    ui.global::<SettingsUi<'_>>().set_page(9);
    ui.show().unwrap();
    assert_labelled("nearby computers", &panel(&ui));
    let show = ElementHandle::find_by_accessible_label(&ui, "Show a pairing code").next().unwrap();
    show.invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("lan-start"));
    let code = ElementQuery::from_root(&ui)
        .match_accessible_role(AccessibleRole::TextInput)
        .find_all()
        .into_iter()
        .find(|e| e.accessible_label().is_some_and(|l| l == "Code shown on Desk"))
        .expect("a code field");
    code.set_accessible_value("123456");
    ElementHandle::find_by_accessible_label(&ui, "Pair with Desk")
        .next()
        .unwrap()
        .invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("lan-pair 192.168.1.20:7070 123456"));
    ElementHandle::find_by_accessible_label(&ui, "Unpair Laptop")
        .next()
        .unwrap()
        .invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("lan-unpair"));

    // While a code is shown it's read out, with a way to stop.
    m.set_lan_code("482913".into());
    m.set_lan_countdown("code expires in 1:43".into());
    assert!(ElementHandle::find_by_accessible_label(&ui, "Pairing code 482913").next().is_some());
    ElementHandle::find_by_accessible_label(&ui, "Stop pairing")
        .next()
        .unwrap()
        .invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("lan-stop"));
    let stops = stops(
        |log| {
            let ui = settings_window(log);
            ui.global::<More<'_>>().set_lan_on(true);
            ui.global::<SettingsUi<'_>>().set_page(9);
            ui
        },
        20,
    );
    assert_reaches("nearby computers", &stops, &["lan", "lan-start"]);
}

/// The import preview: each entry is a labelled checkbox, existing ones are marked, and the
/// list can be picked from and applied.
#[test]
fn import_preview() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = settings_window(&log);
    let m = ui.global::<More<'_>>();
    m.set_import_open(true);
    m.set_import_summary("2 downloads in an IDM export · 1 selected · 1 already in Haul".into());
    m.set_import_rows(model(vec![
        ImportRow {
            name: "a.iso".into(),
            url: "https://a.example/a.iso".into(),
            include: true,
            existing: false,
        },
        ImportRow {
            name: "b.zip".into(),
            url: "https://a.example/b.zip".into(),
            include: false,
            existing: true,
        },
    ]));
    ui.global::<SettingsUi<'_>>().set_page(0);
    ui.show().unwrap();
    assert_labelled("import preview", &panel(&ui));
    let b = ElementHandle::find_by_accessible_label(&ui, "b.zip")
        .find(|e| e.accessible_role() == Some(AccessibleRole::Checkbox))
        .unwrap();
    assert_eq!(b.accessible_checked(), Some(false));
    b.invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("import-toggle 1"));
    // Controlled: the row stays as Rust last said until Rust says otherwise.
    assert_eq!(b.accessible_checked(), Some(false));
    assert!(ElementHandle::find_by_accessible_label(&ui, "already in Haul").next().is_some());
    ElementHandle::find_by_accessible_label(&ui, "Select none")
        .next()
        .unwrap()
        .invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("import-all false"));
    ElementHandle::find_by_accessible_label(&ui, "Import the selected downloads")
        .next()
        .unwrap()
        .invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("import-apply false"));
    ElementHandle::find_by_accessible_label(&ui, "Don't import")
        .next()
        .unwrap()
        .invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("import-cancel"));
}

/// A rule's own programs: listed with a labelled Remove each, and added from labelled fields,
/// under "More conditions and actions", which opens by itself when the rule has some.
#[test]
fn rule_hooks() {
    if !queryable() {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    let log = Log::default();
    let ui = settings_window(&log);
    let m = ui.global::<More<'_>>();
    let form = RuleForm {
        name: "Videos".into(),
        extensions: "mp4".into(),
        priority: -1,
        paused: -1,
        ..RuleForm::default()
    };
    m.set_rules(model(vec![RuleRow {
        name: "Videos".into(),
        enabled: true,
        summary: ".mp4 → runs 1 program".into(),
        form,
    }]));
    ui.global::<SettingsUi<'_>>().set_page(8);
    ui.show().unwrap();
    ElementHandle::find_by_accessible_label(&ui, "Edit the rule Videos")
        .next()
        .unwrap()
        .invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("rule-edit 0"));
    // As Rust answers `rule-edit`: the rule's programs, then the editor on it.
    m.set_rule_hooks(strings(&["Either way: notify-send {name}"]));
    m.set_rule_editing(0);
    assert_labelled("rule editor with programs", &panel(&ui));
    for wanted in [
        "Programs to run after matching downloads",
        "Program to run for matching downloads",
        "Arguments for the rule's program",
    ] {
        assert!(ElementHandle::find_by_accessible_label(&ui, wanted).next().is_some(), "{wanted} is missing");
    }
    ElementHandle::find_by_accessible_label(
        &ui,
        "Remove the program Either way: notify-send {name} from this rule",
    )
    .next()
    .unwrap()
    .invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("rule-remove-hook 0"));
    ElementHandle::find_by_accessible_label(&ui, "Add the program to this rule")
        .next()
        .unwrap()
        .invoke_accessible_default_action();
    assert_eq!(log.borrow().last().map(String::as_str), Some("rule-add-hook 0  60"));
}
