//! The main window over the engine's snapshot: a sidebar of views (Library, New, Saving, followed
//! playlists, Tools), the view itself, the inspector, and the search field at the top.

mod category;
mod commands;
mod drag;
mod events;
pub(crate) mod format;
mod history;
mod library;
mod review;
mod selection;
mod thumbs;
pub(crate) mod toast;
mod view;
pub(crate) mod workspace;

use std::{
    cell::RefCell,
    collections::VecDeque,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

use haul_ipc::{
    AddRequest, Client, Command, DUPLICATE, MediaSpec, Position, Snapshot, State, StreamFormat, TaskView,
};
use haul_native::{Progress, TaskbarState};
use haul_types::{Checksum, Credentials, Rate, TaskId, link_key};
use haul_ui_markup::main::{
    AddForm, AppWindow, FollowItem, LibItem, LibSection, NavItem, SaveItem, Tone, ToolCard,
};
use raw_window_handle::HasWindowHandle as _;
use slint::{
    CloseRequestResponse, ComponentHandle, LogicalSize, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer,
    SharedString, Timer, TimerMode, VecModel,
    winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent},
};

use self::{
    category::Category,
    events::Event,
    history::History,
    toast::{Action, Toast, Toasts},
    view::{Context, Filter, Input},
};
pub(crate) use self::{
    library::Seen,
    view::{baler_text, priority_index, priority_of},
};
use crate::{
    clock,
    i18n::{tr, trn},
    notify::{self, Note, Reply},
    speed,
    timing::FirstFrame,
};

/// How soon a state change (added, paused, finished…) shows.
const PUMP: Duration = Duration::from_millis(250);
/// Progress alone redraws twice a second: every frame redraws the whole window.
const PROGRESS_PUMP: Duration = Duration::from_millis(500);
/// While hidden, snapshots still feed the history and toasts, but nothing is drawn.
const HIDDEN_PUMP: Duration = Duration::from_secs(1);
/// Fixed limits the speed menu offers after "No limit" and "Half link".
const MENU_LIMITS: [u64; 2] = [10, 2];
/// A retry countdown ticks this often while nothing else changes.
const COUNTDOWN: Duration = Duration::from_secs(1);
/// Larger `.torrent` files are refused rather than read whole.
const MAX_TORRENT: u64 = 16 << 20;
/// Links offered from the clipboard wait this long for an answer.
const OFFER_SHOWN: Duration = Duration::from_secs(10);
/// While downloads keep finishing away from the window, their one notification is brought up to
/// date this often at most.
const AWAY_QUIET: Duration = Duration::from_secs(10);
/// Finished downloads a notification names before it counts the rest.
const AWAY_NAMED: usize = 3;
/// Total-rate samples behind the Saving view's pulse.
const PULSE: usize = 60;
const MIN_ZOOM_STEP: i32 = -2;
const MAX_ZOOM_STEP: i32 = 5;

/// Told which items were looked at, to save them.
type SeenHook = Box<dyn Fn(&Seen)>;

/// The main window, fed by an engine [`Client`].
pub struct MainWindow {
    ui: AppWindow,
    toasts: Toasts,
    shown: FirstFrame,
    state: Rc<RefCell<Controller>>,
    _pump: Timer,
}

impl std::fmt::Debug for MainWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MainWindow").finish_non_exhaustive()
    }
}

impl MainWindow {
    pub fn new(client: Client) -> Result<Self, slint::PlatformError> {
        client.enable_reviews();
        let ui = AppWindow::new()?;
        crate::look::follow(&ui);
        crate::look::bind_title_bar(&ui);
        let shown = crate::timing::first_frame(ui.window(), "main");
        ui.set_is_macos(cfg!(target_os = "macos"));
        wire_links(&ui);
        ui.set_reveal_label(reveal_label().into());
        let models = Models::attach(&ui);
        let toasts = Toasts::attach(&ui);
        let state = Rc::new(RefCell::new(Controller {
            client,
            snapshot: Snapshot::default(),
            history: History::default(),
            filter: Filter::Library,
            chip: None,
            seen: Seen::default(),
            seen_changed: None,
            pulse: VecDeque::with_capacity(PULSE),
            pulse_at: None,
            query: String::new(),
            selected: None,
            pending_selection: None,
            placement: None,
            initial_placement: None,
            selection: selection::Selection::default(),
            #[cfg(target_os = "linux")]
            wayland_drop: None,
            models,
            toasts: toasts.clone(),
            pending: Vec::new(),
            review: None,
            limits: Vec::new(),
            closed: false,
            pulled_at: Instant::now(),
            rendered_at: Instant::now(),
            torrent: None,
            notify: true,
            front: false,
            // Notification Center may still hold news from the last launch.
            away: Away { delivered: true, ..Away::default() },
            offers: Vec::new(),
            page: None,
            get_ytdlp: false,
            picker: None,
            picked: Vec::new(),
            last_progress: Progress::default(),
            thumbs: thumbs::Thumbs::new(),
            #[cfg(all(unix, not(target_os = "macos")))]
            zynk_token: None,
        }));
        wire(&ui, &state);
        let weak = ui.as_weak();
        ui.on_adjust_zoom(move |direction| {
            if let Some(ui) = weak.upgrade() {
                let step = if direction == 0 { 0 } else { ui.get_zoom_step() + direction.signum() };
                set_zoom(&ui, step);
            }
        });
        wire_add(&ui, &state);
        review::wire(&ui, &state);
        selection::wire(&ui, &state);
        wire_playlists(&ui, &state);
        accept_drops(&ui, &state);
        drag::wire(&ui, &state);

        // Drawn from this when shown; rendering now too would lay everything out twice.
        if let Ok(mut s) = state.try_borrow_mut() {
            s.pull(&ui);
        }
        let pump = Timer::default();
        let weak = ui.as_weak();
        let pumped = Rc::clone(&state);
        pump.start(TimerMode::Repeated, PUMP, move || {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(mut s) = pumped.try_borrow_mut() else { return };
            s.poll_reviews(&ui);
            #[cfg(target_os = "linux")]
            drag::poll(&mut s, &ui);
            let visible = ui.window().is_visible();
            s.set_front(visible && focused(&ui));
            s.tell_late_finishes();
            // Only a new snapshot touches the models, so an idle engine costs no frames; a retry
            // countdown and new thumbnails are the exceptions.
            let thumbs = s.thumbs.take_made();
            let changed = s.client.has_changed();
            if changed {
                let wait = if visible { PROGRESS_PUMP } else { HIDDEN_PUMP };
                if s.pulled_at.elapsed() + PUMP / 2 < wait && !s.client.peek(|new| reshaped(&s.snapshot, new))
                {
                    return;
                }
                s.pull(&ui);
            }
            // A browser playlist can wait behind another dialog even when the host is idle.
            if s.take_pick(&ui) {
                let _ = crate::look::show_main(&ui);
                s.render(&ui);
            } else if visible
                && (changed || thumbs || s.counting_down() && s.rendered_at.elapsed() >= COUNTDOWN)
            {
                s.render(&ui);
            }
        });
        Ok(Self { ui, toasts, shown, state, _pump: pump })
    }

    /// Shows the window, or brings it to the front if it's already open.
    pub fn show(&self) -> Result<(), slint::PlatformError> {
        if !self.ui.window().is_visible() {
            self.shown.start();
            if let Ok(mut s) = self.state.try_borrow_mut() {
                s.set_front(true);
                s.pull(&self.ui);
                s.render(&self.ui);
                if !s.offers.is_empty() {
                    let links = std::mem::take(&mut s.offers);
                    s.toasts.push_for(offer_toast(links), OFFER_SHOWN);
                }
            }
        }
        crate::look::show_main(&self.ui)?;
        self.place_on_first_show();
        #[cfg(target_os = "linux")]
        drag::attach(&self.ui, &self.state);
        self.ui.window().set_minimized(false);
        crate::focus(self.ui.window());
        Ok(())
    }

    /// Runs `f` once the window's next first frame is on screen, e.g. to build what can wait.
    pub(crate) fn after_first_frame(&self, f: impl FnOnce() + 'static) {
        self.shown.then(f);
    }

    pub fn hide(&self) -> Result<(), slint::PlatformError> {
        self.ui.hide()
    }

    pub fn is_visible(&self) -> bool {
        self.ui.window().is_visible()
    }

    /// The window's markup, for Settings, which opens over it.
    pub(crate) const fn ui(&self) -> &AppWindow {
        &self.ui
    }

    /// Called by the header's settings button and Ctrl+,.
    pub fn on_open_settings(&self, f: impl Fn() + 'static) {
        self.ui.on_open_settings(f);
    }

    /// Called when the user closes the window; it hides instead of quitting.
    pub fn on_close(&self, f: impl Fn() + Clone + 'static) {
        let on_req = f.clone();
        self.ui.window().on_close_requested(move || {
            on_req();
            CloseRequestResponse::HideWindow
        });
        let weak = self.ui.as_weak();
        self.ui.on_hide_window(move || {
            f();
            if let Some(ui) = weak.upgrade() {
                let _ = ui.hide();
            }
        });
    }

    /// Adds the links on the clipboard, as ⌘V in the window does.
    pub(crate) fn paste_clipboard(&self) {
        self.ui.invoke_paste_clipboard();
    }

    /// Adds links or local `.torrent` paths handed over by the OS (e.g. macOS `openURLs:`).
    pub(crate) fn open_os_inputs(&self, items: &[String]) {
        if items.is_empty() {
            return;
        }
        let inputs: Vec<Input> = items
            .iter()
            .filter_map(|item| {
                let path = Path::new(item);
                if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("torrent")) && path.is_file() {
                    Some(Input::Torrent(path.to_path_buf()))
                } else if item.contains("://") || item.starts_with("magnet:") {
                    Some(Input::Link(item.clone()))
                } else {
                    None
                }
            })
            .collect();
        if inputs.is_empty() {
            return;
        }
        if let Ok(mut s) = self.state.try_borrow_mut() {
            s.add_inputs(&self.ui, inputs);
        }
    }

    /// Opens Haul's configured download folder in the system file manager.
    pub(crate) fn open_download_folder(&self) {
        if let Ok(s) = self.state.try_borrow() {
            let dir = &s.snapshot.totals.settings.download_dir;
            if !dir.as_os_str().is_empty() {
                open_external(dir);
            }
        }
    }

    pub(crate) fn pause_all(&self) {
        if let Ok(mut s) = self.state.try_borrow_mut() {
            s.send(Command::PauseAll);
        }
    }

    pub(crate) fn resume_all(&self) {
        if let Ok(mut s) = self.state.try_borrow_mut() {
            s.send(Command::ResumeAll);
        }
    }

    pub(crate) fn clear_native_progress(&self) {
        let handle = raw_window_handle(&self.ui);
        haul_native::set_progress(handle, Progress::default());
    }

    /// Sets the library to list view when `compact` is true or grid view when false.
    pub fn set_compact(&self, compact: bool) {
        self.ui.set_compact(compact);
    }

    pub(crate) fn set_zoom_step(&self, step: i32) {
        set_zoom(&self.ui, step);
    }

    /// Called when the user switches the library between a grid and a list.
    pub fn on_compact_changed(&self, f: impl Fn(bool) + 'static) {
        self.ui.on_compact_changed(f);
    }

    /// Which finished items were looked at, as saved last time.
    pub(crate) fn set_seen(&self, seen: Seen) {
        if let Ok(mut s) = self.state.try_borrow_mut() {
            s.seen = seen;
            s.render(&self.ui);
        }
    }

    /// Called when items are looked at, to save which.
    pub(crate) fn on_seen_changed(&self, f: impl Fn(&Seen) + 'static) {
        if let Ok(mut s) = self.state.try_borrow_mut() {
            s.seen_changed = Some(Box::new(f));
        }
    }

    /// Items finished after `unix` count as new until looked at, e.g. for demos.
    pub fn set_new_since(&self, unix: u64) {
        if let Ok(mut s) = self.state.try_borrow_mut() {
            s.seen.before = unix;
            s.render(&self.ui);
        }
    }

    /// Types into the search field, as the user would, e.g. to show the card a link gets.
    pub fn type_in(&self, text: &str) {
        self.ui.invoke_type_in(text.into());
    }

    /// Opens the sidebar view keyed by `library`, `new`, `saving`, `tools` or `group:<id>`.
    pub fn show_view(&self, key: &str) {
        self.ui.invoke_pick_filter(key.into());
    }

    /// Called for the browser extension's settings.
    pub fn on_open_browser(&self, f: impl Fn() + 'static) {
        self.ui.on_open_browser(f);
    }

    /// Window size in desktop points, so changing zoom never changes its saved size.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "window sizes")]
    pub fn size(&self) -> (u32, u32) {
        let window = self.ui.window();
        let size = window.size().to_logical(window.scale_factor() / self.ui.get_zoom_factor());
        (size.width.round() as u32, size.height.round() as u32)
    }

    #[expect(clippy::cast_precision_loss, reason = "window sizes")]
    pub fn set_size(&self, width: u32, height: u32) {
        self.ui.window().set_size(LogicalSize::new(width as f32, height as f32));
    }

    /// Rebuilds the text made in Rust, e.g. after the language changed.
    pub(crate) fn rerender(&self) {
        self.ui.set_reveal_label(reveal_label().into());
        if let Ok(mut s) = self.state.try_borrow_mut() {
            s.render(&self.ui);
        }
    }

    /// Opens the add dialog, with its mirrors, checksum and login part unfolded if `advanced`.
    pub fn open_add(&self, advanced: bool) {
        self.ui.set_add_advanced(advanced);
        self.ui.invoke_open_add();
    }

    /// Asks yt-dlp about a page for the add dialog, as its "Find video on this page" does.
    pub fn find_video(&self, url: &str) {
        self.ui.invoke_find_video(url.into());
    }

    /// Ticks the playlist picker's "Watch for new videos", with how often (0 every 6 hours,
    /// 1 daily, 2 weekly), as its controls do.
    pub fn watch_in_picker(&self, every: i32) {
        self.ui.invoke_playlist_watch(true, every);
    }

    /// Adds every link in `text`, as pasting it into the window does.
    pub fn paste(&self, text: &str) {
        self.ui.invoke_add_urls(text.into());
    }

    /// Selects a download and shows its details, as clicking its row does; `None` clears it.
    pub fn select(&self, id: Option<TaskId>) {
        self.ui.invoke_select(id.map_or_default(view::id_key));
    }

    /// A short note at the bottom of the window.
    pub fn note(&self, text: &str) {
        self.toasts.push(Toast::note(text));
    }

    /// Pushes a structured toast (e.g., from a background Zynk handoff).
    pub(crate) fn push_toast(&self, toast: Toast) {
        self.toasts.push(toast);
    }

    /// Whether news arriving while the window isn't in front goes to desktop notifications.
    pub(crate) fn set_notifications(&self, on: bool) {
        if let Ok(mut s) = self.state.try_borrow_mut() {
            s.notify = on;
        }
    }

    /// Offers links copied to the clipboard, unless Haul has them already or is in front
    /// (the user can paste them into the top bar there).
    pub(crate) fn offer(&self, links: Vec<String>) {
        let Ok(mut s) = self.state.try_borrow_mut() else { return };
        let known: Vec<String> = s.snapshot.tasks.iter().map(|t| link_key(&t.url)).collect();
        let links: Vec<String> = links.into_iter().filter(|l| !known.contains(&link_key(l))).collect();
        if links.is_empty() || (self.ui.window().is_visible() && focused(&self.ui)) {
            return;
        }
        if self.ui.window().is_visible() {
            s.toasts.push_for(offer_toast(links), OFFER_SHOWN);
        } else if s.notify && notify::supports_replies() {
            s.away.delivered = true;
            notify::show(Note {
                title: tr!("Copied link"),
                body: offer_text(&links),
                default: None,
                actions: vec![(offer_label(&links), Reply::Add(links))],
                slot: "offer".into(),
                sound: false,
            });
        } else {
            // Offered in the window once it opens.
            s.offers = links;
        }
    }

    /// Selects a task in Library or Saving when the user opens it from a notification.
    pub(crate) fn reveal_task(&self, id: TaskId) {
        let Ok(mut s) = self.state.try_borrow_mut() else { return };
        s.show_task(&self.ui, id);
        s.render(&self.ui);
    }

    /// Shows a playlist's videos, e.g. for a "new videos" notification.
    pub fn reveal_playlist(&self, group: u64) {
        let Ok(mut s) = self.state.try_borrow_mut() else { return };
        s.show(Filter::Group(group));
        self.ui.set_filter(s.filter.key().into());
        s.render(&self.ui);
    }

    /// Renders the window's current contents, e.g. for visual checks.
    pub fn snapshot(&self) -> Result<SharedPixelBuffer<Rgba8Pixel>, slint::PlatformError> {
        self.ui.window().take_snapshot()
    }

    /// Shows the window and runs the event loop until it closes.
    pub fn run(&self) -> Result<(), slint::PlatformError> {
        self.show()?;
        slint::run_event_loop()?;
        self.hide()
    }
}

/// The system's own words for revealing a file in its file manager, in the shown language.
fn reveal_label() -> String {
    if cfg!(target_os = "macos") {
        tr!("Show in Finder")
    } else if cfg!(windows) {
        tr!("Show in Explorer")
    } else {
        tr!("Show in folder")
    }
}

fn set_zoom(ui: &AppWindow, step: i32) {
    let step = step.clamp(MIN_ZOOM_STEP, MAX_ZOOM_STEP);
    if step != ui.get_zoom_step() {
        ui.set_zoom_step(step);
        i_slint_core::window::WindowInner::from_pub(ui.window()).set_content_zoom(ui.get_zoom_factor());
        ui.invoke_zoom_changed(step);
    }
}

struct Models {
    save_items: Rc<VecModel<SaveItem>>,
    sections: Rc<VecModel<LibSection>>,
    /// Each section's items, kept across renders so its cards aren't made again each time.
    section_items: RefCell<Vec<Rc<VecModel<LibItem>>>>,
    chips: Rc<VecModel<NavItem>>,
    follows: Rc<VecModel<FollowItem>>,
    media: Rc<VecModel<ToolCard>>,
    limits: Rc<VecModel<SharedString>>,
}

impl Models {
    /// Updates the library's sections, reusing each section's model of items.
    fn set_sections(&self, sections: Vec<library::Section>) {
        let mut inner = self.section_items.borrow_mut();
        inner.resize_with(sections.len(), || Rc::new(VecModel::default()));
        let rows = sections
            .into_iter()
            .zip(inner.iter())
            .map(|(section, items)| {
                sync(items, section.items);
                LibSection {
                    title: section.title.into(),
                    note: section.note.into(),
                    all_fresh: section.all_fresh,
                    items: ModelRc::from(Rc::clone(items)),
                }
            })
            .collect();
        sync(&self.sections, rows);
    }

    fn attach(ui: &AppWindow) -> Self {
        let m = Self {
            save_items: Rc::new(VecModel::default()),
            sections: Rc::new(VecModel::default()),
            section_items: RefCell::default(),
            chips: Rc::new(VecModel::default()),
            follows: Rc::new(VecModel::default()),
            media: Rc::new(VecModel::default()),
            limits: Rc::new(VecModel::default()),
        };
        ui.set_save_items(ModelRc::from(m.save_items.clone()));
        ui.set_sections(ModelRc::from(m.sections.clone()));
        ui.set_chips(ModelRc::from(m.chips.clone()));
        ui.set_follows(ModelRc::from(m.follows.clone()));
        ui.set_media_tools(ModelRc::from(m.media.clone()));
        ui.set_limit_labels(ModelRc::from(m.limits.clone()));
        m
    }
}

#[expect(clippy::struct_excessive_bools, reason = "independent flags of the window's state")]
struct Controller {
    client: Client,
    snapshot: Snapshot,
    history: History,
    filter: Filter,
    /// The library's kind-of-file chip; `None` shows everything.
    chip: Option<Category>,
    seen: Seen,
    seen_changed: Option<SeenHook>,
    /// The total rate once a second, newest last, and when the newest was taken.
    pulse: VecDeque<u64>,
    pulse_at: Option<Instant>,
    /// Zynk is there to hand files to, as of the last visit to Tools.
    query: String,
    selected: Option<TaskId>,
    pending_selection: Option<(Option<TaskId>, Vec<TaskId>)>,
    placement: Option<workspace::Placement>,
    initial_placement: Option<workspace::Placement>,
    selection: selection::Selection,
    #[cfg(target_os = "linux")]
    wayland_drop: Option<drag::WaylandDrop>,
    models: Models,
    toasts: Toasts,
    /// Link keys added from this window and not in a snapshot yet.
    pending: Vec<String>,
    review: Option<review::Review>,
    /// What the speed menu's choices set, in order.
    limits: Vec<Option<Rate>>,
    closed: bool,
    pulled_at: Instant,
    rendered_at: Instant,
    /// The add dialog's chosen `.torrent`: file name and contents.
    torrent: Option<(String, Vec<u8>)>,
    /// Desktop notifications are on.
    notify: bool,
    /// The window is shown and has focus: news goes to toasts only.
    front: bool,
    /// What the desktop was told while it wasn't.
    away: Away,
    /// Clipboard links waiting for the window to open.
    offers: Vec<String>,
    /// The page the add dialog asked yt-dlp about.
    page: Option<String>,
    /// yt-dlp is being fetched for that page; it's asked again once it's there.
    get_ytdlp: bool,
    /// Choices in the playlist picker, for the page above.
    picker: Option<view::Picker>,
    /// Playlists the browser sent to pick from, already shown.
    picked: Vec<String>,
    /// Last native taskbar/Dock progress reported to the OS shell.
    last_progress: Progress,
    thumbs: thumbs::Thumbs,
    /// Linux: pending Wayland activation token request for handing files to Zynk.
    #[cfg(all(unix, not(target_os = "macos")))]
    zynk_token:
        Option<(slint::winit_030::winit::event_loop::AsyncRequestSerial, std::sync::mpsc::Sender<String>)>,
}

/// Tasks came, went or changed state, as opposed to only making progress.
fn reshaped(old: &Snapshot, new: &Snapshot) -> bool {
    old.tasks.len() != new.tasks.len()
        || old.tasks.iter().zip(&new.tasks).any(|(a, b)| a.id != b.id || a.state != b.state)
}

impl Controller {
    /// The window came to the front or left it. In front it shows the news itself, so what the
    /// desktop was told is taken back and the next finish starts a new notification.
    fn set_front(&mut self, front: bool) {
        self.front = front;
        if front && self.away.delivered {
            self.away = Away::default();
            notify::clear();
        }
    }

    /// Posts or replaces the one notification for everything that finished while away.
    fn tell_finishes(&mut self) {
        notify::show(finished_note(&self.away.done, self.away.told.is_none()));
        self.away.told = Some(Instant::now());
        self.away.late = false;
        self.away.delivered = true;
    }

    /// Brings that notification up to date once it has been quiet for long enough.
    fn tell_late_finishes(&mut self) {
        if self.away.late && !self.front && self.away.told.is_some_and(|at| at.elapsed() >= AWAY_QUIET) {
            self.tell_finishes();
        }
    }

    fn pull(&mut self, ui: &AppWindow) {
        self.pulled_at = Instant::now();
        let snapshot = self.client.latest();
        let to_desktop = self.notify && !self.front && notify::available();
        for event in events::diff(&self.snapshot, &snapshot, &mut self.pending) {
            match (&event, note_for(&event)) {
                (Event::Finished(task), Some(_)) if to_desktop && notify::coalesces() => {
                    self.away.done.insert(0, Done::of(task));
                    if self.away.told.is_none_or(|at| at.elapsed() >= AWAY_QUIET) {
                        self.tell_finishes();
                    } else {
                        self.away.late = true;
                    }
                }
                (_, Some(note)) if to_desktop => {
                    self.away.delivered = true;
                    notify::show(note);
                }
                _ => self.toasts.push(toast_for(event)),
            }
        }
        self.snapshot = snapshot;
        if !self.snapshot.tasks.is_empty()
            && let Some((primary, selected)) = self.pending_selection.take()
        {
            self.selected = primary;
            self.selection.members = selected.into_iter().collect();
            if let Filter::Group(id) = self.filter
                && !self.snapshot.totals.playlists.iter().any(|g| g.group == id)
                && !self.snapshot.tasks.iter().any(|t| t.group.as_ref().is_some_and(|g| g.id == id))
            {
                self.show(Filter::Library);
            }
        }
        self.history.ingest(&self.snapshot, Instant::now());
        self.sample_pulse(self.snapshot.totals.down.0, Instant::now());
        let progress = aggregate_progress(&self.snapshot);
        if progress != self.last_progress {
            self.last_progress = progress;
            haul_native::set_progress(raw_window_handle(ui), progress);
        }
    }

    fn sample_pulse(&mut self, rate: u64, now: Instant) {
        sample_pulse(&mut self.pulse, &mut self.pulse_at, rate, now);
    }

    fn send(&mut self, command: Command) {
        if self.client.send(command).is_err() {
            self.closed = true;
        }
    }

    fn task(&self, id: TaskId) -> Option<&TaskView> {
        self.snapshot.tasks.iter().find(|t| t.id == id)
    }

    fn counting_down(&self) -> bool {
        self.snapshot.tasks.iter().any(|t| match t.state {
            State::Queued => t.retry.is_some(),
            State::Throttled(_) => t.wait_until.is_some(),
            _ => false,
        })
    }

    fn render(&mut self, ui: &AppWindow) {
        self.rendered_at = Instant::now();
        let now = clock::now();
        let cx = Context { now: clock::unix(&now), seed_ratio: self.snapshot.totals.settings.seed_ratio };
        self.render_sidebar(ui);
        let filter_key = self.filter.key();
        if ui.get_filter() != filter_key.as_str() {
            ui.set_filter(filter_key.into());
        }
        let kept = match self.filter {
            Filter::Saving => self.render_saving(ui, cx),
            Filter::Tools => self.render_tools(),
            Filter::Library | Filter::New | Filter::Group(_) => self.render_library(ui, &now),
        };
        // Nothing selected here: the first thing shown.
        self.reconcile_selection(kept);
        self.render_speed(ui, &now);
        let card = library::save_card(&self.query, &self.snapshot);
        if ui.get_card() != card {
            ui.set_card(card);
        }
        self.render_detail(ui, &now, cx);
        let queues: Vec<SharedString> = self
            .snapshot
            .totals
            .settings
            .queues
            .iter()
            .map(|q| SharedString::from(q.name.as_str()))
            .collect();
        if ui.get_queues().iter().ne(queues.iter().cloned()) {
            ui.set_queues(ModelRc::new(VecModel::from(queues)));
        }
        self.render_page(ui);
        self.thumbs.forget_unused();
    }

    /// Whether the queued task `id` can start sooner and later.
    fn moves(queue: &[TaskId], id: TaskId) -> (bool, bool) {
        match queue.iter().position(|&q| q == id) {
            Some(at) => (at > 0, at + 1 < queue.len()),
            None => (false, false),
        }
    }

    fn visible(&self) -> Vec<&TaskView> {
        view::visible(&self.snapshot, self.filter, self.chip, &self.query, &self.seen)
    }

    fn kept(&self, visible: &[&TaskView]) -> bool {
        visible.iter().any(|t| Some(t.id) == self.selected)
    }

    fn render_sidebar(&self, ui: &AppWindow) {
        let snap = &self.snapshot;
        let count_of = |f: &dyn Fn(&TaskView) -> bool| count(snap.tasks.iter().filter(|t| f(t)).count());
        ui.set_library_count(count_of(&|t| t.state == State::Done));
        ui.set_new_count(count_of(&|t| self.seen.fresh(t)));
        ui.set_saving_count(count_of(&library::in_saving));
        ui.set_needs(count_of(&library::needs_you));
        let rate = snap.totals.down.0;
        ui.set_saving_rate(if rate > 0 { format::rate(rate) } else { String::new() }.into());
        sync(&self.models.follows, library::follows(snap, &self.seen));
        ui.set_tools_trouble(library::tools_trouble(&snap.totals.ytdlp).into());
        ui.set_tools_on(library::tools_on(&snap.totals.ytdlp));
        ui.set_browser_ready(snap.totals.browser_contact.is_some());
    }

    /// The Saving view; returns whether the selection is in it.
    fn render_saving(&mut self, ui: &AppWindow, cx: Context) -> bool {
        let pulse = library::pulse(self.pulse.make_contiguous());
        let snap = &self.snapshot;
        let visible = self.visible();
        let queue = view::queued(snap);
        let mut items =
            library::save_items(&visible, |t| view::row(t, &self.history, Self::moves(&queue, t.id), cx));
        for item in &mut items {
            item.marked = view::parse_id(&item.row.id).is_some_and(|id| self.selection.members.contains(&id));
        }
        sync(&self.models.save_items, items);
        ui.set_saving_summary(library::summary(snap).into());
        ui.set_pulse(pulse.into());
        // "Resume all" once something is paused and nothing moves.
        let paused = snap.tasks.iter().any(|t| t.state == State::Paused);
        let moving = snap.tasks.iter().any(|t| {
            matches!(t.state, State::Running | State::Probing | State::Throttled(_) | State::Queued)
        });
        ui.set_all_paused(paused && !moving);
        self.kept(&visible)
    }

    fn render_tools(&self) -> bool {
        let totals = &self.snapshot.totals;
        sync(&self.models.media, library::media_tools(&totals.ytdlp));
        false
    }

    /// The library, New, or a playlist's page; returns whether the selection is in it.
    fn render_library(&self, ui: &AppWindow, now: &chrono::DateTime<chrono::Local>) -> bool {
        let snap = &self.snapshot;
        let visible = self.visible();
        let mut sections = match self.filter {
            Filter::Group(_) => library::group_sections(&visible, now, &self.seen),
            _ => library::sections(&visible, now, &self.seen),
        };
        // The newest of the view get thumbnails: see `thumbs::SHOWN`.
        for item in sections.iter_mut().flat_map(|s| &mut s.items).take(thumbs::SHOWN) {
            if let Some(thumb) =
                view::parse_id(&item.id).and_then(|id| self.task(id)).and_then(|t| self.thumbs.get(t))
            {
                item.thumb = thumb;
            }
        }
        for item in sections.iter_mut().flat_map(|s| &mut s.items) {
            item.marked = view::parse_id(&item.id).is_some_and(|id| self.selection.members.contains(&id));
        }
        self.models.set_sections(sections);
        let library = self.filter == Filter::Library;
        sync(&self.models.chips, if library { library::chips(snap, self.chip) } else { Vec::new() });
        ui.set_chip(self.chip.map_or("all", Category::key).into());
        ui.set_lib_title(self.filter.heading().into());
        let size: u64 = visible.iter().filter(|t| t.state == State::Done).filter_map(|t| t.size).sum();
        let n = visible.len();
        let note = match n {
            0 => String::new(),
            n => format!("{} · {}", trn!("{n} item", "{n} items", n), format::bytes(size)),
        };
        ui.set_lib_note(note.into());
        let strip = library::strip(snap);
        ui.set_show_strip(strip.is_some() && library);
        if let Some(strip) = strip
            && ui.get_strip() != strip
        {
            ui.set_strip(strip);
        }
        let head = match self.filter {
            Filter::Group(id) => library::follow_head(snap, id, now),
            _ => haul_ui_markup::main::FollowHead::default(),
        };
        if ui.get_follow() != head {
            ui.set_follow(head);
        }
        let searching = view::is_search(&self.query);
        ui.set_welcome(snap.tasks.is_empty() && !searching && library);
        ui.set_can_mark(self.filter == Filter::New && snap.tasks.iter().any(|t| self.seen.fresh(t)));
        let saving = snap.tasks.iter().any(library::in_saving);
        let empty = match (self.filter, searching) {
            (_, true) => tr!("No matches"),
            (Filter::New, false) => tr!("Nothing new. Things you save show here until you look at them."),
            (Filter::Group(_), false) => tr!("Nothing saved from this playlist yet."),
            _ if saving => tr!("Nothing finished yet. What's saving shows above."),
            _ => tr!("Nothing finished yet."),
        };
        ui.set_empty_text(empty.into());
        self.kept(&visible)
    }

    /// The first thing the current view shows.
    fn first_shown(&self) -> Option<TaskId> {
        match self.filter {
            Filter::Tools => None,
            Filter::Saving => {
                self.models.save_items.iter().find(|i| !i.header).and_then(|i| view::parse_id(&i.row.id))
            }
            Filter::Library | Filter::New | Filter::Group(_) => self
                .models
                .sections
                .iter()
                .find_map(|s| s.items.row_data(0))
                .and_then(|i| view::parse_id(&i.id)),
        }
    }

    /// The Saving view's header and the speed menu.
    fn render_speed(&mut self, ui: &AppWindow, now: &chrono::DateTime<chrono::Local>) {
        let snap = &self.snapshot;
        ui.set_total_rate(format::rate(snap.totals.down.0).into());
        ui.set_limit_text(limit_text(snap, self.closed, now).into());
        let choices = speed::choices(snap.totals.link_capacity, &MENU_LIMITS);
        ui.set_limit_index(speed::index_of(&choices, snap.totals.limit));
        sync(&self.models.limits, choices.iter().map(|c| SharedString::from(c.0.as_str())).collect());
        ui.set_finish_text(snap.totals.finish_by.map_or_default(|t| clock::describe(now, t)).into());
        let (day, hour, minute) = clock::picker_start(now, snap.totals.finish_by);
        ui.set_finish_day(day);
        ui.set_finish_hour(hour);
        ui.set_finish_minute(minute);
        self.limits = choices.into_iter().map(|c| c.1).collect();
    }

    fn render_detail(&self, ui: &AppWindow, now: &chrono::DateTime<chrono::Local>, cx: Context) {
        let snap = &self.snapshot;
        let selected = self.selected.and_then(|id| snap.tasks.iter().find(|t| t.id == id));
        ui.set_selected(self.selected.map_or_default(view::id_key));
        ui.set_has_detail(selected.is_some() && self.filter != Filter::Tools);
        let Some(task) = selected else { return };
        let mut detail = view::detail(task, &self.history, cx);
        detail.finished = view::finished(task, now).into();
        (detail.can_up, detail.can_down) = Self::moves(&view::queued(snap), task.id);
        view::duplicate(task, snap, &mut detail);
        view::unpack(task, &snap.totals, &mut detail);
        if task.state == State::Done {
            detail.origin = ModelRc::new(VecModel::from(library::origin(task, now)));
            detail.thumb = self.thumbs.get(task).unwrap_or_default();
        }
        ui.set_detail(detail);
    }

    /// Shows a task where it lives: the library once finished, Saving until then.
    fn show_task(&mut self, ui: &AppWindow, id: TaskId) {
        self.show_where(id);
        ui.set_filter(self.filter.key().into());
    }

    /// Selects a task in the view it lives in: the library once finished, Saving until then.
    fn show_where(&mut self, id: TaskId) {
        let saving = self.task(id).is_none_or(library::in_saving);
        self.show(if saving { Filter::Saving } else { Filter::Library });
        self.chip = None;
        self.selected = Some(id);
    }

    /// Switches the view. What was looked at in New leaves it now; Tools checks for Zynk once.
    fn show(&mut self, filter: Filter) {
        if filter != self.filter {
            self.pending_selection = None;
            self.selection = selection::Selection::default();
            self.seen.kept.clear();
        }
        self.filter = filter;
    }

    /// Selecting a finished item looks at it.
    fn look(&mut self, id: TaskId) {
        let Some(task) = self.snapshot.tasks.iter().find(|t| t.id == id) else { return };
        if self.seen.look(task, &self.snapshot) {
            self.seen_changed();
        }
    }

    fn seen_changed(&self) {
        if let Some(f) = &self.seen_changed {
            f(&self.seen);
        }
    }

    /// The add dialog's "Find video" answer and playlist picker.
    fn render_page(&mut self, ui: &AppWindow) {
        if !ui.get_adding() {
            self.page = None;
        }
        let ytdlp = &self.snapshot.totals.ytdlp;
        if self.get_ytdlp
            && ytdlp.job.is_none()
            && (ytdlp.active.is_some() || ytdlp.error.is_some())
            && let Some(url) = self.page.clone()
        {
            self.get_ytdlp = false;
            if ytdlp.active.is_some() {
                self.send(Command::ResolveMedia { url, headers: Vec::new() });
            }
        }
        let snap = &self.snapshot;
        let page = self.page.as_ref().and_then(|url| snap.totals.pages.iter().rev().find(|p| p.url == *url));
        let mut find = match (&self.page, page) {
            // Asked, but the host hasn't listed it yet.
            (Some(url), None) => {
                haul_ui_markup::main::PageFind { state: 1, url: url.as_str().into(), ..Default::default() }
            }
            (_, page) => view::page_find(page),
        };
        let entries = page
            .and_then(|p| p.result.as_ref()?.as_ref().ok()?.playlist.as_ref())
            .map(|p| p.entries.as_slice())
            .filter(|_| find.bulk);
        match (entries, &self.page) {
            (Some(entries), Some(url)) => {
                if self.picker.as_ref().is_none_or(|p| p.url != *url) {
                    self.picker = Some(view::Picker::new(url, entries));
                }
                if let Some(picker) = &self.picker {
                    picker.apply(&mut find, entries);
                }
            }
            _ => self.picker = None,
        }
        if find.ytdlp_missing {
            find.ytdlp_job = view::ytdlp_job(&snap.totals.ytdlp).into();
            if let Some(e) = &snap.totals.ytdlp.error {
                find.error = tr!("Couldn't get yt-dlp: {}", crate::i18n::msg(e)).into();
            }
        }
        if ui.get_add_page() != find {
            ui.set_add_page(find);
        }
    }

    /// A playlist the browser sent that isn't shown yet: the add dialog opens on it.
    fn take_pick(&mut self, ui: &AppWindow) -> bool {
        if self.review.is_some()
            || ui.get_adding()
            || ui.global::<haul_ui_markup::main::SettingsUi>().get_open()
        {
            return false;
        }
        let Some(url) = self
            .snapshot
            .totals
            .pages
            .iter()
            .find(|p| p.pick && !self.picked.contains(&p.url))
            .map(|p| p.url.clone())
        else {
            return false;
        };
        self.picked.push(url.clone());
        self.page = Some(url.clone());
        ui.set_add_can_find(true);
        ui.invoke_open_add_with(url.into());
        true
    }

    /// The entries of the playlist the picker shows.
    fn playlist(&self) -> Option<&haul_ipc::PlaylistInfo> {
        let url = self.page.as_ref()?;
        let page = self.snapshot.totals.pages.iter().rev().find(|p| p.url == *url)?;
        page.result.as_ref()?.as_ref().ok()?.playlist.as_ref()
    }

    /// The picker changed: `f` gets it and the playlist's entries.
    fn pick(&mut self, ui: &AppWindow, f: impl FnOnce(&mut view::Picker, &[haul_ipc::PlaylistEntry])) {
        let entries = self.playlist().map_or_default(|p| p.entries.clone());
        if let Some(picker) = &mut self.picker {
            f(picker, &entries);
        }
        self.render(ui);
    }

    fn toggle(&mut self, id: TaskId) {
        let Some(task) = self.task(id) else { return };
        let seeding = task.torrent.as_ref().is_some_and(|t| t.seeding);
        if task.state == State::Done && !seeding {
            return;
        }
        let resume = matches!(task.state, State::Paused | State::Failed(_));
        for id in self.action_ids(id) {
            self.send(if resume { Command::Resume(id) } else { Command::Pause(id) });
        }
    }

    /// Removes the selected records as one undoable edit.
    fn remove(&mut self, id: TaskId) {
        let ids = self.action_ids(id);
        let Some(task) = self.task(id) else { return };
        let text = if ids.len() == 1 {
            tr!("Removed {}", task.display_name())
        } else {
            let n = ids.len();
            trn!("{n} item removed", "{n} items removed", n)
        };
        self.send(Command::Archive(ids.clone()));
        self.toasts.push(Toast {
            text,
            tone: Tone::Normal,
            actions: vec![(tr!("Undo"), Action::Undo(haul_ipc::QueueChange::Removed(ids)))],
        });
    }

    fn act(&mut self, ui: &AppWindow, action: Action) {
        match action {
            Action::Undo(change) => self.send(Command::UndoQueue { expected: Some(change) }),
            Action::Resume(id) => self.send(Command::Resume(id)),
            Action::AllowDuplicate(id) => self.send(Command::AllowDuplicate(id)),
            Action::Select(id) => self.show_where(id),
            Action::Playlist(group) => self.show(Filter::Group(group)),
            Action::Open(path) => open_external(path),
            Action::Reveal(path) => reveal_path(&path),
            Action::OpenUrl(url) => open_external(url),
            Action::Links(links) => self.add_inputs(ui, links.into_iter().map(Input::Link).collect()),
        }
    }

    /// Adds links and `.torrent` files; links Haul already has are shown instead of added twice.
    fn add_inputs(&mut self, ui: &AppWindow, inputs: Vec<Input>) {
        let mut requests = Vec::new();
        for input in inputs {
            let req = match input {
                Input::Link(url) => AddRequest { url, ..AddRequest::default() },
                Input::Torrent(path) => match read_torrent(&path) {
                    Ok((url, bytes)) => AddRequest { url, torrent: Some(bytes), ..AddRequest::default() },
                    Err(e) => {
                        self.toasts.push(Toast { text: e, tone: Tone::Bad, actions: Vec::new() });
                        continue;
                    }
                },
            };
            requests.push(req);
        }
        if requests.len() > 1 {
            self.review_links(ui, requests.into_iter().map(review::direct).collect(), false);
            return;
        }
        let Some(req) = requests.pop() else { return };
        let key = link_key(&req.url);
        if req.torrent.is_none()
            && let Some(t) = self.snapshot.tasks.iter().find(|t| link_key(&t.url) == key)
        {
            let (id, name) = (t.id, t.display_name().to_owned());
            self.show_task(ui, id);
            self.toasts.push(Toast::note(tr!("Already in your list · {}", name)));
            self.render(ui);
        } else {
            self.pending.push(key);
            self.send(Command::Add(req));
        }
    }

    /// Sends what the add dialog collected, or says what's wrong with it.
    fn submit(&mut self, ui: &AppWindow, form: &AddForm) {
        match self.submission(form) {
            Ok(Command::AddReviewed(requests)) => {
                self.review_links(ui, requests.into_iter().map(review::direct).collect(), true);
            }
            Ok(command) => {
                if let Command::Add(req) = &command {
                    self.pending.push(link_key(&req.url));
                }
                self.send(command);
                self.finish_form(ui);
            }
            Err(e) => ui.set_add_error(e.into()),
        }
    }

    fn finish_form(&mut self, ui: &AppWindow) {
        self.torrent = None;
        self.page = None;
        ui.set_add_torrent(SharedString::new());
        ui.set_add_error(SharedString::new());
        ui.set_add_count(SharedString::new());
        ui.set_add_can_find(false);
        ui.set_adding(false);
        if !ui.get_add_start_links().is_empty() && ui.get_query() == ui.get_add_start_links() {
            self.query.clear();
            ui.set_query(SharedString::new());
            self.render(ui);
        }
    }

    fn submission(&self, form: &AddForm) -> Result<Command, String> {
        if let Some(playlist) = self.playlist().filter(|_| form.found) {
            return self.playlist_commands(playlist, form);
        }
        let batch = view::batch(&form.links)?;
        let mirrors = view::links(&form.mirrors);
        if form.mirrors.lines().filter(|l| !l.trim().is_empty()).count() != mirrors.len() {
            return Err(tr!("Mirrors need to be links, one per line."));
        }
        let checksum = match form.checksum.trim() {
            "" => None,
            text => Some(text.parse::<Checksum>().map_err(|_| {
                tr!("The checksum should look like sha256:9f86d0… (md5, sha1, sha256 or sha512, then the hex digest).")
            })?),
        };
        let credentials = (!form.user.trim().is_empty())
            .then(|| Credentials::new(form.user.trim(), form.password.as_str()));
        let links = batch.links();
        let count = links.len() + usize::from(self.torrent.is_some());
        if count == 0 {
            return Err(tr!("Paste a link or choose a .torrent file."));
        }
        if count > 1 && (!mirrors.is_empty() || checksum.is_some()) {
            return Err(tr!(
                "Mirrors and a checksum belong to one file; add one link at a time to use them."
            ));
        }
        let priority = Some(view::priority_of(form.priority)).filter(|&p| p != haul_ipc::Priority::Normal);
        let queue = Some(form.queue.to_string()).filter(|q| !q.is_empty());
        let zynk = parse_zynk_action(form.zynk_mode, &form.zynk_target)?;
        let base =
            AddRequest { mirrors, checksum, credentials, priority, queue, zynk, ..AddRequest::default() };
        // What "Find video" found for this link, if it was asked.
        let found = self.page.as_ref().and_then(|url| {
            let page = self.snapshot.totals.pages.iter().rev().find(|p| p.url == *url)?;
            page.result.as_ref()?.as_ref().ok()
        });
        let media = match found {
            Some(info) if form.found => view::found_media(info, &form.format_id, form.record_mins),
            _ => (!form.format_id.is_empty()).then(|| MediaSpec {
                format_id: Some(form.format_id.to_string()),
                ..MediaSpec::new(StreamFormat::Page, None)
            }),
        };
        let mut requests: Vec<_> = links
            .iter()
            .map(|url| AddRequest {
                url: url.clone(),
                media: if count == 1 { media.clone() } else { None },
                ..base.clone()
            })
            .collect();
        if let Some((name, bytes)) = &self.torrent {
            requests.push(AddRequest { url: name.clone(), torrent: Some(bytes.clone()), ..base });
        }
        if requests.len() == 1
            && let Some(request) = requests.pop()
        {
            return Ok(Command::Add(request));
        }
        Ok(Command::AddReviewed(requests))
    }

    /// What adding the picker's choice sends.
    fn playlist_commands(
        &self,
        playlist: &haul_ipc::PlaylistInfo,
        form: &AddForm,
    ) -> Result<Command, String> {
        if playlist.policy != haul_ipc::BulkPolicy::Allowed {
            return Err(tr!(
                "Haul doesn't download whole playlists from this site. Add one video's link instead."
            ));
        }
        let picker = self.picker.as_ref().ok_or_else(|| tr!("Choose at least one video."))?;
        let entries = picker.picked(&playlist.entries);
        if entries.is_empty() {
            return Err(tr!("Choose at least one video."));
        }
        let priority = Some(view::priority_of(form.priority)).filter(|&p| p != haul_ipc::Priority::Normal);
        let queue = Some(form.queue.to_string()).filter(|q| !q.is_empty());
        let request = AddRequest { priority, queue, ..AddRequest::default() };
        Ok(Command::AddPlaylist(Box::new(haul_ipc::PlaylistAdd {
            playlist: playlist.clone(),
            entries,
            format: picker.format(),
            request,
            watch: picker.watch(),
        })))
    }

    /// Row menu, keyboard and detail panel actions for the current selection.
    fn act_on(&mut self, ui: &AppWindow, id: TaskId, what: &str) {
        let ids = self.action_ids(id);
        match what {
            "top" => self.send(Command::Reorder { ids, to: Position::Top }),
            "bottom" => self.send(Command::Reorder { ids, to: Position::Bottom }),
            "up" | "down" => {
                if let Some(command) = view::move_target(&self.snapshot, &ids, what == "down") {
                    self.send(command);
                }
            }
            "play" => self.send(Command::Play { id, player: None }),
            "resume" => self.send(Command::Resume(id)),
            "unpack" => self.send(Command::Unpack { id, password: None, remember: false }),
            "open-baler" => self.send(Command::OpenInBaler(id)),
            "open-unpacked" => {
                if let Some(into) =
                    self.task(id).and_then(|t| t.unpack.as_ref()).and_then(|u| match &u.state {
                        haul_ipc::UnpackState::Done { into, .. } => into.clone(),
                        _ => None,
                    })
                {
                    open_external(into);
                }
            }
            "get-baler" => {
                if let Some(command) = get_baler(&self.snapshot.totals.baler) {
                    self.send(command);
                }
            }
            "no-baler" => {
                let mut settings = self.snapshot.totals.settings.clone();
                settings.unpack.suggest_baler = false;
                self.send(Command::Configure(settings));
                self.toasts.push(Toast::note(tr!(
                    "Haul won't suggest Baler again; it's in Settings › After a download."
                )));
            }
            "copy-files" => self.copy_files(id),
            "folder" => self.open_folder(id),
            "zynk-send" | "zynk-share" => {
                let paths = self.file_paths(id);
                if !paths.is_empty() {
                    let mode =
                        if what == "zynk-send" { haul_zynk::Mode::Send } else { haul_zynk::Mode::Share };
                    let token = self.request_zynk_token(ui);
                    crate::zynk::hand_over(mode, paths, token);
                }
            }
            "zynk-send-unpacked" => {
                if let Some(into) =
                    self.task(id).and_then(|t| t.unpack.as_ref()).and_then(|u| match &u.state {
                        haul_ipc::UnpackState::Done { into, .. } => into.clone(),
                        _ => None,
                    })
                {
                    let token = self.request_zynk_token(ui);
                    crate::zynk::hand_over(haul_zynk::Mode::Send, vec![into], token);
                }
            }
            "remove" => {
                self.remove(id);
                self.render(ui);
            }
            "limit" => {
                self.selected = Some(id);
                self.render(ui);
            }
            other => {
                if let Some(p) = other.strip_prefix("prio ").and_then(|p| p.parse().ok()) {
                    self.send(Command::SetPriority { ids, priority: view::priority_of(p) });
                } else if let Some(queue) = other.strip_prefix("queue:") {
                    let queue = Some(queue.to_owned()).filter(|q| !q.is_empty());
                    self.send(Command::SetQueue { ids, queue });
                }
            }
        }
    }

    fn open_folder(&self, id: TaskId) {
        if let Some(path) = self.task(id).and_then(|t| t.path.as_deref()) {
            reveal_path(path);
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn request_zynk_token(&mut self, ui: &AppWindow) -> Option<std::sync::mpsc::Receiver<String>> {
        use slint::winit_030::winit::platform::startup_notify::WindowExtStartupNotify as _;
        let serial = ui.window().with_winit_window(|w| w.request_activation_token().ok()).flatten()?;
        let (tx, rx) = std::sync::mpsc::channel();
        self.zynk_token = Some((serial, tx));
        Some(rx)
    }

    #[cfg(not(all(unix, not(target_os = "macos"))))]
    #[expect(clippy::unused_self, reason = "matches Linux signature")]
    fn request_zynk_token(&mut self, _ui: &AppWindow) -> Option<std::sync::mpsc::Receiver<String>> {
        None
    }
}

fn toast_for(event: Event) -> Toast {
    match event {
        Event::Added(t) => Toast {
            text: tr!("Added {}", t.display_name()),
            tone: Tone::Ok,
            actions: vec![(tr!("Undo"), Action::Undo(haul_ipc::QueueChange::Added(vec![t.id])))],
        },
        Event::AddedBatch(ids) => Toast {
            text: trn!("Added {n} download", "Added {n} downloads", ids.len()),
            tone: Tone::Ok,
            actions: vec![(tr!("Undo"), Action::Undo(haul_ipc::QueueChange::Added(ids)))],
        },
        Event::Finished(t) => {
            let mut actions = Vec::new();
            if let Some(path) = &t.path {
                actions.push((tr!("Open"), Action::Open(path.clone())));
                actions.push((reveal_label(), Action::Reveal(path.clone())));
            }
            Toast { text: tr!("Finished {}", t.display_name()), tone: Tone::Ok, actions }
        }
        Event::NewVideos { group, title, count } => Toast {
            text: trn!("{n} new video in {}", "{n} new videos in {}", count, title),
            tone: Tone::Ok,
            actions: vec![(tr!("Show"), Action::Playlist(group))],
        },
        Event::Failed(t, why) => Toast {
            text: tr!("Failed {} · {}", t.display_name(), view::reason(&why)),
            tone: Tone::Bad,
            actions: vec![if t.state.needs_login() {
                (tr!("Log in"), Action::Select(t.id))
            } else if t.state.needs_passphrase() {
                (tr!("Unlock"), Action::Select(t.id))
            } else if why.id == DUPLICATE {
                (tr!("Download anyway"), Action::AllowDuplicate(t.id))
            } else {
                (tr!("Retry"), Action::Resume(t.id))
            }],
        },
    }
}

/// What the desktop was told while the window wasn't in front.
#[derive(Debug, Default)]
struct Away {
    /// Downloads that finished, newest first: told as one notification, kept up to date.
    done: Vec<Done>,
    /// When that notification last went out.
    told: Option<Instant>,
    /// More finished since.
    late: bool,
    /// Notification Center may hold something the window now shows itself.
    delivered: bool,
}

/// A finished download, as its notification needs it.
#[derive(Debug, Clone, PartialEq)]
struct Done {
    id: TaskId,
    name: String,
    path: Option<PathBuf>,
}

impl Done {
    fn of(task: &TaskView) -> Self {
        Self { id: task.id, name: task.display_name().to_owned(), path: task.path.clone() }
    }
}

/// One notification for the downloads that finished while the window wasn't in front, newest
/// first. A single one can be opened from it; several lead to what's new. Only the `first`
/// telling makes a sound: the ones that bring it up to date arrive quietly.
fn finished_note(done: &[Done], first: bool) -> Note {
    let slot = "finished".to_owned();
    if let [one] = done {
        return Note {
            title: tr!("Download finished"),
            body: one.name.clone(),
            default: Some(Reply::Show(one.id)),
            actions: one.path.as_ref().map_or_else(Vec::new, |path| {
                vec![(tr!("Open"), Reply::Open(path.clone())), (reveal_label(), Reply::Reveal(path.clone()))]
            }),
            slot,
            sound: first,
        };
    }
    let names = done.iter().take(AWAY_NAMED).map(|d| d.name.as_str()).collect::<Vec<_>>().join(", ");
    let more = done.len().saturating_sub(AWAY_NAMED);
    Note {
        title: trn!("{n} download finished", "{n} downloads finished", done.len()),
        body: if more == 0 { names } else { trn!("{} and {n} more", "{} and {n} more", more, names) },
        default: Some(Reply::Recent),
        actions: Vec::new(),
        slot,
        sound: first,
    }
}

/// A desktop notification for news that happened while the window wasn't in front. One about a
/// download replaces the last one about the same download.
fn note_for(event: &Event) -> Option<Note> {
    let about = |id: TaskId| format!("task:{}", id.0);
    let note = match event {
        Event::Added(_) | Event::AddedBatch(_) => return None,
        Event::Finished(t) => finished_note(&[Done::of(t)], true),
        Event::Failed(t, _) if t.state.needs_passphrase() => Note {
            title: tr!("Key passphrase needed"),
            body: tr!("{} needs the passphrase of your SSH key.", t.display_name()),
            default: Some(Reply::Show(t.id)),
            actions: vec![(tr!("Unlock"), Reply::Show(t.id))],
            slot: about(t.id),
            sound: true,
        },
        Event::Failed(t, _) if t.state.needs_login() => Note {
            title: tr!("Login needed"),
            body: tr!("{} wants a user name and password.", t.display_name()),
            default: Some(Reply::Show(t.id)),
            actions: vec![(tr!("Log in"), Reply::Show(t.id))],
            slot: about(t.id),
            sound: true,
        },
        Event::NewVideos { group, title, count } => Note {
            title: tr!("New videos"),
            body: trn!("{n} new video in {}", "{n} new videos in {}", *count, title),
            default: Some(Reply::Playlist(*group)),
            actions: Vec::new(),
            slot: format!("playlist:{group}"),
            sound: true,
        },
        Event::Failed(t, why) => Note {
            title: tr!("Download failed"),
            body: format!("{} · {}", t.display_name(), view::reason(why)),
            default: Some(Reply::Show(t.id)),
            actions: Vec::new(),
            slot: about(t.id),
            sound: true,
        },
    };
    Some(note)
}

fn offer_toast(links: Vec<String>) -> Toast {
    Toast {
        text: offer_text(&links),
        tone: Tone::Normal,
        actions: vec![(offer_label(&links), Action::Links(links))],
    }
}

fn offer_label(links: &[String]) -> String {
    if links.len() > 1 { tr!("Review links") } else { tr!("Download") }
}

fn offer_text(links: &[String]) -> String {
    match links {
        [one] => tr!("Download {}?", link_name(one)),
        many => trn!("Review {n} copied link?", "Review {n} copied links?", many.len()),
    }
}

/// The file a link names, a magnet's display name, or else the link itself.
fn link_name(link: &str) -> String {
    let Ok(url) = url::Url::parse(link) else { return link.to_owned() };
    if url.scheme() == "magnet" {
        return url
            .query_pairs()
            .find(|(k, _)| k == "dn")
            .map_or_else(|| link.to_owned(), |(_, v)| v.into_owned());
    }
    url.path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|name| !name.is_empty())
        .map_or_else(|| link.to_owned(), percent_decode)
}

fn percent_decode(text: &str) -> String {
    url::form_urlencoded::parse(format!("x={}", text.replace('+', "%2B")).as_bytes())
        .next()
        .map_or_else(|| text.to_owned(), |(_, v)| v.into_owned())
}

/// The window has keyboard focus, as far as the platform says.
fn focused(ui: &AppWindow) -> bool {
    ui.window().with_winit_window(slint::winit_030::winit::window::Window::has_focus).unwrap_or(false)
}

/// A `.torrent` file's name (the task's label until the host reads the torrent) and contents.
fn read_torrent(path: &Path) -> Result<(String, Vec<u8>), String> {
    let name =
        path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
    let size = std::fs::metadata(path).map_err(|e| tr!("Couldn't read {}: {}", name, e))?.len();
    if size > MAX_TORRENT {
        return Err(tr!("{} is too large for a .torrent file.", name));
    }
    let bytes = std::fs::read(path).map_err(|e| tr!("Couldn't read {}: {}", name, e))?;
    Ok((name, bytes))
}

/// Uses the local installer when available or opens Baler's homepage.
pub(crate) fn get_baler(b: &haul_ipc::BalerStatus) -> Option<Command> {
    if b.suite {
        return Some(Command::GetBaler);
    }
    open_external(haul_ipc::BALER_HOMEPAGE);
    None
}

pub(crate) fn folder_of(path: &Path) -> &Path {
    if path.is_dir() { path } else { path.parent().unwrap_or(path) }
}

/// Adds `rate` to `pulse` once a second; seconds without a snapshot held the previous rate.
/// `at` is when the newest sample was due.
fn sample_pulse(pulse: &mut VecDeque<u64>, at: &mut Option<Instant>, rate: u64, now: Instant) {
    let secs = at.map_or(1, |at| now.duration_since(at).as_secs());
    if secs == 0 {
        return;
    }
    let held = pulse.back().copied().unwrap_or(rate);
    let gap = usize::try_from(secs - 1).unwrap_or(PULSE).min(PULSE);
    for value in std::iter::repeat_n(held, gap).chain([rate]) {
        if pulse.len() == PULSE {
            pulse.pop_front();
        }
        pulse.push_back(value);
    }
    *at = Some(at.map_or(now, |at| at + Duration::from_secs(secs)));
}

/// The Saving view's speed button: the deadline, the limit, or none.
fn limit_text<Tz: chrono::TimeZone>(snap: &Snapshot, closed: bool, now: &chrono::DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    if closed {
        return tr!("Engine stopped");
    }
    if let Some(at) = snap.totals.finish_by {
        return tr!("Finish by {}", clock::clock(now, at));
    }
    match snap.totals.limit {
        Some(limit) => tr!("Max {}", format::rate(limit.0)),
        None => tr!("No limit"),
    }
}

fn count(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

/// Replaces rows in place when the length is unchanged, so list items are reused.
pub(crate) fn sync<T: Clone + PartialEq + 'static>(model: &VecModel<T>, items: Vec<T>) {
    if model.row_count() != items.len() {
        model.set_vec(items);
        return;
    }
    for (i, item) in items.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&item) {
            model.set_row_data(i, item);
        }
    }
}

/// Translates the Add dialog / Rule form Zynk choice into a `ZynkAction`.
pub(crate) fn parse_zynk_action(mode: i32, target: &str) -> Result<Option<haul_ipc::ZynkAction>, String> {
    match mode {
        1 => Ok(Some(haul_ipc::ZynkAction::SendPrompt)),
        2 => Ok(Some(haul_ipc::ZynkAction::SharePrompt)),
        3 => {
            let t = target.trim();
            if t.is_empty() {
                Err(tr!("Enter the Zynk contact or device name to send to."))
            } else {
                Ok(Some(haul_ipc::ZynkAction::SendTo(t.to_owned())))
            }
        }
        4 => Ok(Some(haul_ipc::ZynkAction::CreateWebLink)),
        _ => Ok(None),
    }
}

/// The maker's website and the community, each opened in the browser.
fn wire_links(ui: &AppWindow) {
    ui.set_community(haul_types::DISCORD_URL.is_some());
    ui.on_open_website(|| open_external(haul_types::WEBSITE_URL));
    ui.on_open_community(|| {
        if let Some(url) = haul_types::DISCORD_URL {
            open_external(url);
        }
    });
}

pub(crate) fn open_external(target: impl AsRef<std::ffi::OsStr>) {
    let target = target.as_ref();
    if let Err(e) = open::that_detached(target) {
        tracing::warn!(target = %Path::new(target).display(), error = %e, "could not open");
    }
}

pub(crate) fn reveal_path(path: &Path) {
    if let Err(e) = haul_native::reveal_in_folder(path) {
        tracing::warn!(target = %path.display(), error = %e, "could not reveal file");
        open_external(folder_of(path));
    }
}

fn raw_window_handle(ui: &AppWindow) -> Option<raw_window_handle::RawWindowHandle> {
    ui.window().with_winit_window(|w| w.window_handle().ok().map(|h| h.as_raw())).flatten()
}

/// Computes quantized OS taskbar / Dock / launcher progress from the current snapshot.
#[expect(clippy::cast_precision_loss, reason = "byte ratios for progress bar")]
fn aggregate_progress(snap: &Snapshot) -> Progress {
    let mut active_count: u32 = 0;
    let mut active_done: u64 = 0;
    let mut active_total: u64 = 0;
    let mut paused_done: u64 = 0;
    let mut paused_total: u64 = 0;
    for t in &snap.tasks {
        match t.state {
            State::Probing | State::Running | State::Throttled(_) => {
                active_count = active_count.saturating_add(1);
                if let Some(size) = t.size.filter(|&s| s > 0) {
                    active_done = active_done.saturating_add(t.done.min(size));
                    active_total = active_total.saturating_add(size);
                }
            }
            State::Paused => {
                if let Some(size) = t.size.filter(|&s| s > 0)
                    && t.done > 0
                {
                    paused_done = paused_done.saturating_add(t.done.min(size));
                    paused_total = paused_total.saturating_add(size);
                }
            }
            _ => {}
        }
    }
    let quantize =
        |done: u64, total: u64| ((done as f64 / total as f64).clamp(0.0, 1.0) * 200.0).round() / 200.0;
    if active_count > 0 {
        if active_total > 0 {
            Progress {
                state: TaskbarState::Normal,
                fraction: quantize(active_done, active_total),
                active_count,
            }
        } else {
            Progress { state: TaskbarState::Indeterminate, fraction: 0.0, active_count }
        }
    } else if paused_total > 0 {
        Progress {
            state: TaskbarState::Paused,
            fraction: quantize(paused_done, paused_total),
            active_count: 0,
        }
    } else {
        Progress::default()
    }
}

fn wire(ui: &AppWindow, state: &Rc<RefCell<Controller>>) {
    let on = |f: fn(&mut Controller, &AppWindow, &str)| {
        let state = Rc::clone(state);
        let weak = ui.as_weak();
        move |arg: SharedString| {
            let (Some(ui), Ok(mut s)) = (weak.upgrade(), state.try_borrow_mut()) else { return };
            f(&mut s, &ui, &arg);
        }
    };

    ui.on_add_urls(on(|s, ui, text| {
        let inputs = view::inputs(text);
        if inputs.is_empty() {
            return;
        }
        s.add_inputs(ui, inputs);
        if s.review.is_none() && ui.get_query().trim() == text.trim() {
            ui.set_query(SharedString::new());
            s.query.clear();
            s.render(ui);
        }
    }));
    ui.on_search(on(|s, ui, text| {
        text.clone_into(&mut s.query);
        s.render(ui);
    }));
    ui.on_pick_filter(on(|s, ui, key| {
        s.show(Filter::from_key(key));
        ui.set_filter(s.filter.key().into());
        s.render(ui);
    }));
    ui.on_pick_chip(on(|s, ui, key| {
        s.chip = Category::ALL.into_iter().find(|c| c.key() == key);
        s.render(ui);
    }));
    ui.on_select(on(|s, ui, key| {
        s.selection = selection::Selection::default();
        ui.global::<haul_ui_markup::main::DesktopUi>().set_focus_id(SharedString::new());
        s.selected = view::parse_id(key);
        if let Some(id) = s.selected {
            s.look(id);
        }
        s.render(ui);
    }));
    ui.on_open_file(on(|s, _, key| {
        let path = view::parse_id(key).and_then(|id| s.task(id)).and_then(|t| t.path.clone());
        if let Some(path) = path {
            open_external(path);
        }
    }));

    ui.on_toggle(on(|s, _, key| {
        if let Some(id) = view::parse_id(key) {
            s.toggle(id);
        }
    }));
    ui.on_remove(on(|s, ui, key| {
        if let Some(id) = view::parse_id(key) {
            s.remove(id);
            s.render(ui);
        }
    }));
    ui.on_open_folder(on(|s, _, key| {
        if let Some(id) = view::parse_id(key) {
            s.open_folder(id);
        }
    }));
    ui.on_quit(|| {
        let _ = slint::quit_event_loop();
    });
    wire_menus(ui, state);
    wire_views(ui, state);
}

/// Reordering, toasts and the speed menu.
/// Pause all, "Mark all as seen" and the Tools page's buttons.
fn wire_views(ui: &AppWindow, state: &Rc<RefCell<Controller>>) {
    let with = |f: Box<dyn Fn(&mut Controller)>| {
        let state = Rc::clone(state);
        move || {
            if let Ok(mut s) = state.try_borrow_mut() {
                f(&mut s);
            }
        }
    };
    ui.on_pause_all(with(Box::new(|s| s.send(Command::PauseAll))));
    ui.on_resume_all(with(Box::new(|s| s.send(Command::ResumeAll))));
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    ui.on_mark_seen(move || {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), s.try_borrow_mut()) else { return };
        s.seen.all(clock::unix(&clock::now()));
        s.seen_changed();
        s.render(&ui);
    });
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    ui.on_tool_act(move |key, what| {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), s.try_borrow_mut()) else { return };
        match (key.as_str(), what.as_str()) {
            ("ytdlp", "install") => s.send(Command::InstallYtdlp),
            ("ytdlp", "remove") => s.send(Command::RemoveYtdlp),
            _ => {}
        }
        s.render(&ui);
    });
}

fn wire_menus(ui: &AppWindow, state: &Rc<RefCell<Controller>>) {
    let with = |f: Box<dyn Fn(&mut Controller)>| {
        let state = Rc::clone(state);
        move || {
            if let Ok(mut s) = state.try_borrow_mut() {
                f(&mut s);
            }
        }
    };
    let s = Rc::clone(state);
    let weak = ui.as_weak();
    ui.on_toast_action(move |id, which| {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), s.try_borrow_mut()) else { return };
        if let Some(action) = s.toasts.take(id, usize::try_from(which).unwrap_or(usize::MAX)) {
            let select = matches!(action, Action::Select(_) | Action::Playlist(_));
            s.act(&ui, action);
            if select {
                s.render(&ui);
            }
        }
    });
    let s = Rc::clone(state);
    ui.on_toast_close(move |id| {
        if let Ok(s) = s.try_borrow() {
            s.toasts.dismiss(id);
        }
    });
    let s = Rc::clone(state);
    ui.on_set_limit(move |i| {
        let Ok(mut s) = s.try_borrow_mut() else { return };
        if let Some(&limit) = usize::try_from(i).ok().and_then(|i| s.limits.get(i)) {
            s.send(Command::SetLimit(limit));
        }
    });
    let s = Rc::clone(state);
    ui.on_finish_by(move |day, hour, minute| {
        let part = |n: i32| u32::try_from(n).ok();
        let (Some(d), Some(h), Some(m)) = (part(day), part(hour), part(minute)) else { return };
        let Some(at) = clock::at(&clock::now(), d, h, m) else { return };
        if let Ok(mut s) = s.try_borrow_mut() {
            s.send(Command::FinishBy(Some(at)));
        }
    });
    ui.on_clear_finish(with(Box::new(|s| s.send(Command::FinishBy(None)))));
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    ui.on_act(move |key, what| {
        let (Some(ui), Some(id), Ok(mut s)) = (weak.upgrade(), view::parse_id(&key), s.try_borrow_mut())
        else {
            return;
        };
        s.act_on(&ui, id, &what);
    });
    let s = Rc::clone(state);
    ui.on_set_task_limit(move |key, text| {
        let (Some(id), Ok(mut s)) = (view::parse_id(&key), s.try_borrow_mut()) else { return };
        match speed::parse_mb(&text) {
            Ok(limit) => s.send(Command::SetTaskLimit { id, limit }),
            Err(_) => s.toasts.push(Toast {
                text: tr!("Enter a speed in MB/s, like 2 or 0.5."),
                tone: Tone::Bad,
                actions: Vec::new(),
            }),
        }
    });
    let s = Rc::clone(state);
    ui.on_allow_duplicate(move |key| {
        let (Some(id), Ok(mut s)) = (view::parse_id(&key), s.try_borrow_mut()) else { return };
        s.send(Command::AllowDuplicate(id));
    });
    let s = Rc::clone(state);
    ui.on_play(move |key| {
        let (Some(id), Ok(mut s)) = (view::parse_id(&key), s.try_borrow_mut()) else { return };
        s.send(Command::Play { id, player: None });
    });
    let s = Rc::clone(state);
    ui.on_stop_stream(move |key| {
        let (Some(id), Ok(mut s)) = (view::parse_id(&key), s.try_borrow_mut()) else { return };
        s.send(Command::StopStream(id));
    });
}

/// The add dialog, logins and fresh links.
/// The playlist picker and a followed playlist's checks.
fn wire_playlists(ui: &AppWindow, state: &Rc<RefCell<Controller>>) {
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    ui.on_playlist_toggle(move |i| {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), s.try_borrow_mut()) else { return };
        let Ok(i) = usize::try_from(i) else { return };
        s.pick(&ui, |p, entries| p.toggle(entries, i));
    });
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    ui.on_playlist_all(move |on| {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), s.try_borrow_mut()) else { return };
        s.pick(&ui, |p, entries| p.all(entries, on));
    });
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    ui.on_playlist_filter(move |only_new, from, to, max| {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), s.try_borrow_mut()) else { return };
        s.pick(&ui, |p, _| p.filter(only_new, &from, &to, &max));
    });
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    ui.on_playlist_quality(move |q| {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), s.try_borrow_mut()) else { return };
        s.pick(&ui, |p, _| p.quality(q));
    });
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    ui.on_playlist_watch(move |on, every| {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), s.try_borrow_mut()) else { return };
        s.pick(&ui, |p, _| p.set_watch(on, every));
    });
    let s = Rc::clone(state);
    ui.on_set_watch(move |on, every| {
        let Ok(mut s) = s.try_borrow_mut() else { return };
        let view::Filter::Group(group) = s.filter else { return };
        let max = s.snapshot.totals.playlists.iter().find(|p| p.group == group).and_then(|p| p.watch?.max);
        let watch = on.then(|| haul_ipc::Watch { every: view::watch_every(every), max });
        s.send(Command::WatchPlaylist { group, watch });
    });
    let s = Rc::clone(state);
    ui.on_check_playlist(move || {
        let Ok(mut s) = s.try_borrow_mut() else { return };
        if let view::Filter::Group(group) = s.filter {
            s.send(Command::CheckPlaylist(group));
        }
    });
    let s = Rc::clone(state);
    ui.on_catch_up_playlist(move || {
        let Ok(mut s) = s.try_borrow_mut() else { return };
        if let view::Filter::Group(group) = s.filter {
            s.send(Command::CatchUpPlaylist(group));
        }
    });
}

fn wire_add(ui: &AppWindow, state: &Rc<RefCell<Controller>>) {
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    ui.on_submit_add(move |form| {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), s.try_borrow_mut()) else { return };
        s.submit(&ui, &form);
    });
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    ui.on_clear_torrent(move || {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), s.try_borrow_mut()) else { return };
        s.torrent = None;
        ui.set_add_torrent(SharedString::new());
    });
    let (s, weak) = (Rc::downgrade(state), ui.as_weak());
    ui.on_pick_torrent(move || pick_torrent(s.clone(), weak.clone()));
    let s = Rc::clone(state);
    ui.on_login(move |key, user, password, remember| {
        let (Some(id), Ok(mut s)) = (view::parse_id(&key), s.try_borrow_mut()) else { return };
        let credentials = Credentials::new(user.trim(), password.as_str());
        s.send(Command::Login { id, credentials, remember });
    });
    let s = Rc::clone(state);
    ui.on_unpack_password(move |key, password, remember| {
        let (Some(id), Ok(mut s)) = (view::parse_id(&key), s.try_borrow_mut()) else { return };
        s.send(Command::Unpack { id, password: Some(password.to_string()), remember });
    });
    let s = Rc::clone(state);
    ui.on_passphrase(move |key, passphrase, remember| {
        let (Some(id), Ok(mut s)) = (view::parse_id(&key), s.try_borrow_mut()) else { return };
        s.send(Command::Passphrase { id, passphrase: passphrase.to_string(), remember });
    });
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    ui.on_add_links_changed(move |text| {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), s.try_borrow_mut()) else { return };
        ui.set_add_error(SharedString::new());
        ui.set_add_count(view::batch_note(&text).into());
        ui.set_add_many(view::batch(&text).is_ok_and(|b| b.links().len() > 1));
        let page = view::page_link(&text);
        ui.set_add_can_find(page.is_some());
        // A different link drops what was found for the old one.
        if s.page.is_some() && s.page != page {
            s.page = None;
            ui.set_add_page(haul_ui_markup::main::PageFind::default());
        }
    });
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    ui.on_find_video(move |text| {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), s.try_borrow_mut()) else { return };
        let Some(url) = view::page_link(&text) else { return };
        s.send(Command::ResolveMedia { url: url.clone(), headers: Vec::new() });
        s.page = Some(url);
        s.render(&ui);
    });
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    ui.on_get_ytdlp(move || {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), s.try_borrow_mut()) else { return };
        s.send(Command::InstallYtdlp);
        s.get_ytdlp = true;
        s.render(&ui);
    });
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    ui.on_clear_video(move || {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), s.try_borrow_mut()) else { return };
        s.page = None;
        ui.set_add_can_find(false);
        ui.set_add_page(haul_ui_markup::main::PageFind::default());
    });
    let s = Rc::clone(state);
    ui.on_refresh_link(move |key, url| {
        let (Some(id), Ok(mut s)) = (view::parse_id(&key), s.try_borrow_mut()) else { return };
        let url = url.trim();
        if view::looks_like_url(url) {
            s.send(Command::RefreshLink { id, url: url.to_owned(), headers: vec![] });
            s.toasts.push(Toast::note(tr!("New link set · it carries on from there")));
        } else {
            s.toasts.push(Toast { text: tr!("That isn't a link"), tone: Tone::Bad, actions: Vec::new() });
        }
    });
}

/// Asks for a `.torrent` file for the add dialog.
fn pick_torrent(state: std::rc::Weak<RefCell<Controller>>, ui: slint::Weak<AppWindow>) {
    let dialog = rfd::AsyncFileDialog::new()
        .set_title(tr!("Choose a .torrent file"))
        .add_filter(tr!("Torrent files"), &["torrent"]);
    let picked = slint::spawn_local(async move {
        let Some(file) = dialog.pick_file().await else { return };
        let (Some(state), Some(ui)) = (state.upgrade(), ui.upgrade()) else { return };
        let Ok(mut s) = state.try_borrow_mut() else { return };
        match read_torrent(file.path()) {
            Ok((name, bytes)) => {
                ui.set_add_torrent(name.as_str().into());
                ui.set_add_error(SharedString::new());
                s.torrent = Some((name, bytes));
            }
            Err(e) => ui.set_add_error(e.into()),
        }
    });
    if let Err(e) = picked {
        tracing::warn!(error = %e, "could not open the file picker");
    }
}

/// Convert a trackpad gesture into the same ten-percent increments as the View menu.
fn pinch_steps(remainder: &mut f64, delta: f64, phase: slint::winit_030::winit::event::TouchPhase) -> i32 {
    use slint::winit_030::winit::event::TouchPhase;
    if phase == TouchPhase::Started {
        *remainder = 0.0;
    }
    if phase == TouchPhase::Cancelled || !delta.is_finite() {
        *remainder = 0.0;
        return 0;
    }
    let limit = f64::from(MAX_ZOOM_STEP - MIN_ZOOM_STEP);
    let steps = (*remainder + delta * 10.0).clamp(-limit, limit);
    *remainder = steps.fract();
    #[allow(clippy::cast_possible_truncation, reason = "bounded above to the number of zoom levels")]
    {
        steps.trunc() as i32
    }
}

/// Handles file drops delivered by winit. Wayland registers a data device when the surface is ready.
fn accept_drops(ui: &AppWindow, state: &Rc<RefCell<Controller>>) {
    let wayland = cfg!(all(unix, not(target_vendor = "apple")))
        && std::env::var_os("WAYLAND_DISPLAY").is_some()
        && std::env::var("WINIT_UNIX_BACKEND").map_or(true, |b| b != "x11");
    ui.set_drops(!wayland);
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    let mut pinch = 0.0;
    ui.window().on_winit_window_event(move |_, event| {
        if matches!(event, WindowEvent::Resized(_) | WindowEvent::Moved(_))
            && let (Some(ui), Ok(mut state)) = (weak.upgrade(), s.try_borrow_mut())
            && let Some(place) = ui
                .window()
                .with_winit_window(|w| workspace::Placement::capture(w, state.placement.as_ref()))
                .flatten()
        {
            state.placement = Some(place);
        }
        if let WindowEvent::PinchGesture { delta, phase, .. } = event {
            let steps = pinch_steps(&mut pinch, *delta, *phase);
            if steps != 0
                && let Some(ui) = weak.upgrade()
            {
                set_zoom(&ui, ui.get_zoom_step() + steps);
            }
            return EventResult::PreventDefault;
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        if let WindowEvent::ActivationTokenDone { serial, token } = event {
            if let Ok(mut s) = s.try_borrow_mut()
                && let Some((_, tx)) = s.zynk_token.take_if(|(asked, _)| asked == serial)
            {
                let _ = tx.send(token.clone().into_raw());
            }
            return EventResult::Propagate;
        }
        let WindowEvent::DroppedFile(path) = event else { return EventResult::Propagate };
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), s.try_borrow_mut()) else {
            return EventResult::Propagate;
        };
        if view::is_torrent(path) {
            s.add_inputs(&ui, vec![Input::Torrent(PathBuf::from(path))]);
        } else {
            let msg = if cfg!(target_os = "macos") {
                tr!("Drop .torrent files here; paste links with ⌘V")
            } else {
                tr!("Drop .torrent files here; paste links with Ctrl+V")
            };
            s.toasts.push(Toast::note(msg));
        }
        EventResult::PreventDefault
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trackpad_pinch_accumulates_both_directions_and_resets_between_gestures() {
        use slint::winit_030::winit::event::TouchPhase::{Cancelled, Ended, Moved, Started};
        let mut rest = 0.0;
        assert_eq!(pinch_steps(&mut rest, 0.04, Started), 0);
        assert_eq!(pinch_steps(&mut rest, 0.07, Moved), 1);
        assert_eq!(pinch_steps(&mut rest, -0.23, Moved), -2);
        assert_eq!(pinch_steps(&mut rest, 0.0, Ended), 0);
        assert_eq!(pinch_steps(&mut rest, 0.09, Started), 0);
        assert_eq!(pinch_steps(&mut rest, 0.20, Cancelled), 0);
        assert_eq!(pinch_steps(&mut rest, 0.02, Started), 0);
    }

    fn done(id: u64, name: &str) -> Done {
        Done { id: TaskId(id), name: name.to_owned(), path: Some(PathBuf::from("/tmp").join(name)) }
    }

    #[test]
    fn one_finished_download_can_be_opened_from_its_notification() {
        let note = finished_note(&[done(4, "almond.iso")], true);
        assert_eq!(note.title, "Download finished");
        assert_eq!(note.body, "almond.iso");
        assert_eq!(note.default, Some(Reply::Show(TaskId(4))));
        assert_eq!(
            note.actions.first().map(|(_, reply)| reply),
            Some(&Reply::Open("/tmp/almond.iso".into()))
        );
        assert_eq!(note.actions.len(), 2);
        assert!(note.sound);
    }

    #[test]
    fn downloads_that_finish_while_away_share_one_notification() {
        let mut finished = vec![done(1, "almond.iso")];
        let first = finished_note(&finished, true);
        finished.insert(0, done(2, "birch.zip"));
        let second = finished_note(&finished, false);
        assert_eq!(second.slot, first.slot, "the second replaces the first");
        assert_eq!(second.title, "2 downloads finished");
        assert_eq!(second.body, "birch.zip, almond.iso", "newest first");
        assert_eq!(second.default, Some(Reply::Recent));
        assert!(second.actions.is_empty(), "Open would be ambiguous");
        assert!(!second.sound, "bringing it up to date is quiet");

        for (id, name) in [(3, "cedar.pdf"), (4, "dogwood.mp4"), (5, "elm.tar")] {
            finished.insert(0, done(id, name));
        }
        let many = finished_note(&finished, false);
        assert_eq!(many.title, "5 downloads finished");
        assert_eq!(many.body, "elm.tar, dogwood.mp4, cedar.pdf and 2 more");
    }

    #[test]
    fn the_pulse_samples_once_a_second() {
        let (mut pulse, mut at) = (VecDeque::new(), None);
        let t0 = Instant::now();
        sample_pulse(&mut pulse, &mut at, 10, t0);
        sample_pulse(&mut pulse, &mut at, 20, t0 + Duration::from_millis(500));
        assert_eq!(pulse, [10], "twice in a second is once");
        sample_pulse(&mut pulse, &mut at, 30, t0 + Duration::from_millis(3200));
        assert_eq!(pulse, [10, 10, 10, 30], "the gap held the previous rate");
        sample_pulse(&mut pulse, &mut at, 5, t0 + Duration::from_secs(1000));
        assert_eq!(pulse.len(), PULSE);
        assert_eq!(pulse.back(), Some(&5));
    }

    #[test]
    fn aggregate_progress_tracks_active_and_paused() {
        let mut snap = Snapshot::default();
        assert_eq!(aggregate_progress(&snap), Progress::default());

        snap.tasks.push(TaskView { state: State::Paused, size: Some(100), done: 50, ..TaskView::default() });
        assert_eq!(
            aggregate_progress(&snap),
            Progress { state: TaskbarState::Paused, fraction: 0.5, active_count: 0 }
        );

        snap.tasks.push(TaskView { state: State::Running, size: None, done: 10, ..TaskView::default() });
        assert_eq!(
            aggregate_progress(&snap),
            Progress { state: TaskbarState::Indeterminate, fraction: 0.0, active_count: 1 }
        );

        snap.tasks.push(TaskView {
            state: State::Running,
            size: Some(200),
            done: 150,
            ..TaskView::default()
        });
        assert_eq!(
            aggregate_progress(&snap),
            Progress { state: TaskbarState::Normal, fraction: 0.75, active_count: 2 }
        );
    }
}
