use std::{
    cell::{Cell, Ref, RefCell},
    path::PathBuf,
    rc::{Rc, Weak},
    sync::Arc,
};

use haul_ipc::Client;
use haul_native::{AppHandlers, MenuCommand, MenuState};
use slint::{ComponentHandle, PlatformError, Rgba8Pixel, SharedPixelBuffer};

use crate::{
    MainWindow, System, Tray, clipboard,
    i18n::{self, tr},
    look,
    notify::{self, Reply},
    prefs::{self, Prefs},
    settings_window::Settings,
};

/// Settings' Browser page.
const BROWSER_PAGE: u32 = 3;

thread_local! {
    /// Where the clipboard watcher's links go, on the UI thread.
    static OFFERS: RefCell<Weak<MainWindow>> = const { RefCell::new(Weak::new()) };
}

/// Every window of the desktop app, wired together.
#[derive(Debug)]
pub struct App {
    inner: Rc<Inner>,
}

struct Inner {
    me: Weak<Inner>,
    client: Client,
    prefs: Rc<Prefs>,
    main: Rc<MainWindow>,
    /// Built after the main window's first frame, or when first needed.
    tray: RefCell<Option<Tray>>,
    settings: RefCell<Option<Settings>>,
    system: RefCell<Option<Arc<dyn System>>>,
    /// The window was closed for the first time; say where Haul went when it comes back.
    note_due: Rc<Cell<bool>>,
    clipboard: RefCell<Option<clipboard::Watch>>,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("App").finish_non_exhaustive()
    }
}

impl App {
    /// Loads the UI settings from the config directory (or `$HAUL_HOME`).
    pub fn new(client: Client) -> Result<Self, PlatformError> {
        Self::with_prefs_file(client, prefs::default_path())
    }

    /// `None` keeps UI settings in memory only, e.g. for demos.
    pub fn with_prefs_file(client: Client, path: Option<PathBuf>) -> Result<Self, PlatformError> {
        let prefs = Prefs::load(path);
        let saved = prefs.get();
        look::set(saved.theme);
        let language = i18n::resolve(saved.language.as_deref());
        i18n::use_catalog(language);
        let main = Rc::new(MainWindow::new(client.clone())?);
        i18n::select_markup(language);
        crate::timing::step("main window built");
        main.set_compact(saved.compact);
        main.set_zoom_step(saved.zoom_step);
        // On the first start, what's already there isn't news.
        let seen_before = match saved.seen_before {
            0 => {
                let now = crate::clock::unix(&crate::clock::now());
                prefs.update(|p| p.seen_before = now);
                now
            }
            at => at,
        };
        main.set_seen(crate::main_window::Seen {
            before: seen_before,
            ids: saved.seen.iter().copied().collect(),
            ..crate::main_window::Seen::default()
        });
        if let Some((w, h)) = saved.window {
            main.set_size(w, h);
        }
        if let Some(workspace) = saved.workspace {
            main.restore_workspace(workspace);
        }
        let inner = Rc::new_cyclic(|me| Inner {
            me: me.clone(),
            client,
            prefs,
            main,
            tray: RefCell::default(),
            settings: RefCell::default(),
            system: RefCell::default(),
            note_due: Rc::new(Cell::new(false)),
            clipboard: RefCell::default(),
        });
        wire(&inner);
        inner.apply_prefs();
        Ok(Self { inner })
    }

    /// Shows the main window, or brings it to the front. The tray follows its first frame.
    pub fn show(&self) -> Result<(), PlatformError> {
        let i = &self.inner;
        reveal(&i.main, &i.prefs, &i.note_due)?;
        if i.tray.borrow().is_none() {
            let weak = i.me.clone();
            i.main.after_first_frame(move || {
                with(&weak, |i| {
                    report(i.tray().map(drop));
                    i.install_native_desktop();
                });
            });
        }
        Ok(())
    }

    /// Connects Settings to desktop services, including browser registration and start-at-login,
    /// and applies the saved automatic-update preference.
    pub fn set_system(&self, system: Arc<dyn System>) {
        let i = &self.inner;
        system.set_automatic_updates(!i.prefs.get().manual_updates);
        if let Some(settings) = &*i.settings.borrow() {
            settings.set_system(Arc::clone(&system));
        }
        i.system.replace(Some(system));
    }

    /// Opens Settings over the main window, showing the window if it's closed.
    pub fn open_settings(&self) -> Result<(), PlatformError> {
        self.inner.open_settings()
    }

    /// Opens the Settings page identified by its `NavLink.page` in `ui/settings/window.slint`.
    /// For example, page 0 opens General and page 3 opens Browser.
    pub fn open_settings_page(&self, page: u32) -> Result<(), PlatformError> {
        self.inner.open_settings_page(page)
    }

    /// Opens Settings on General with the import preview of `path` (a file or IDM's folder),
    /// as choosing it under "Import downloads" does.
    pub fn preview_import(&self, path: &std::path::Path) -> Result<(), PlatformError> {
        self.open_settings_page(0)?;
        if let Some(settings) = &*self.inner.settings.borrow() {
            settings.preview_import(path);
        }
        Ok(())
    }

    /// Closes Settings; it stays wired so reopening is instant.
    pub fn close_settings(&self) -> Result<(), PlatformError> {
        if let Some(settings) = &*self.inner.settings.borrow() {
            settings.hide();
        }
        Ok(())
    }

    /// Switches every window to `theme` and `language` (a code such as "de"; `None` follows the system).
    pub fn set_look(&self, theme: crate::ThemeChoice, language: Option<&str>) {
        let i = &self.inner;
        i.prefs.update(|p| {
            p.theme = theme;
            p.language = language.map(str::to_owned);
        });
        look::set(theme);
        if let Some(settings) = &*i.settings.borrow() {
            settings.sync_theme(theme);
        }
        i18n::select(i18n::resolve(language));
        i.main.rerender();
        if let Some(tray) = &*i.tray.borrow() {
            (tray.relabeler())();
        }
    }

    pub fn main_window(&self) -> &MainWindow {
        &self.inner.main
    }

    /// The tray, built now if it isn't yet.
    pub fn tray(&self) -> Result<Ref<'_, Tray>, PlatformError> {
        self.inner.tray()
    }

    /// Renders every visible window, for visual checks.
    pub fn snapshots(&self) -> Vec<(&'static str, SharedPixelBuffer<Rgba8Pixel>)> {
        let i = &self.inner;
        let mut shots = Vec::new();
        if i.main.is_visible()
            && let Ok(pixels) = i.main.snapshot()
        {
            shots.push(("main", pixels));
        }
        if let Some(tray) = &*i.tray.borrow() {
            shots.extend(tray.snapshot());
        }
        shots
    }

    /// Runs until Quit; closing the main window keeps the app in the tray.
    pub fn run(&self) -> Result<(), PlatformError> {
        if !self.inner.main.is_visible() {
            self.inner.tray()?;
            let weak = self.inner.me.clone();
            slint::Timer::single_shot(std::time::Duration::ZERO, move || {
                with(&weak, Inner::install_native_desktop);
            });
        }
        let result = slint::run_event_loop_until_quit();
        tracing::debug!("the event loop ended: saving and closing the windows");
        self.inner.main.clear_native_progress();
        self.inner.remember_size();
        self.inner.prefs.flush();
        // Slint keeps shown windows alive after the loop, and with them the engine client they
        // hold; the host only stops once every client is gone.
        report(self.close_settings());
        if let Some(tray) = &*self.inner.tray.borrow() {
            report(tray.close());
        }
        report(self.inner.main.hide());
        result
    }
}

impl Inner {
    /// Builds the tray on first use.
    fn tray(&self) -> Result<Ref<'_, Tray>, PlatformError> {
        if self.tray.borrow().is_none() {
            let reveal = {
                let (main, prefs, note_due) =
                    (Rc::downgrade(&self.main), Rc::clone(&self.prefs), Rc::clone(&self.note_due));
                move || {
                    if let Some(main) = main.upgrade() {
                        report(reveal(&main, &prefs, &note_due));
                    }
                }
            };
            let tray = Tray::new(self.client.clone(), self.prefs.get().mini, reveal)?;
            crate::timing::step("tray built");
            let weak = self.me.clone();
            tray.on_open_settings(move || with(&weak, |i| report(i.open_settings())));
            let prefs = Rc::clone(&self.prefs);
            tray.on_settings_changed(move |mini| prefs.update(|p| p.mini = mini.clone()));
            *self.tray.borrow_mut() = Some(tray);
        }
        Ref::filter_map(self.tray.borrow(), Option::as_ref)
            .map_err(|_| PlatformError::Other("no tray".into()))
    }

    fn open_settings_page(&self, page: u32) -> Result<(), PlatformError> {
        self.prefs.update(|p| p.settings_page = page);
        self.open_settings()?;
        if let Some(settings) = &*self.settings.borrow() {
            settings.set_page(page);
        }
        Ok(())
    }

    fn open_settings(&self) -> Result<(), PlatformError> {
        reveal(&self.main, &self.prefs, &self.note_due)?;
        if self.settings.borrow().is_none() {
            let main = Rc::downgrade(&self.main);
            let tray = self.tray()?;
            let relabel_tray = tray.relabeler();
            let relabel = move || {
                if let Some(main) = main.upgrade() {
                    main.rerender();
                }
                relabel_tray();
            };
            let weak = self.me.clone();
            let apply = move || with(&weak, Inner::apply_prefs);
            let settings =
                Settings::new(self.client.clone(), self.main.ui(), &tray, &self.prefs, relabel, apply);
            drop(tray);
            if let Some(system) = &*self.system.borrow() {
                settings.set_system(Arc::clone(system));
            }
            *self.settings.borrow_mut() = Some(settings);
        }
        if let Some(settings) = &*self.settings.borrow() {
            settings.show();
        }
        Ok(())
    }

    /// Notifications and clipboard watching, as the settings say.
    fn apply_prefs(&self) {
        let prefs = self.prefs.get();
        self.main.set_notifications(!prefs.quiet);
        let mut watch = self.clipboard.borrow_mut();
        if !prefs.watch_clipboard {
            *watch = None;
            return;
        }
        let types =
            clipboard::parse_types(prefs.clipboard_types.as_deref().unwrap_or(clipboard::DEFAULT_TYPES));
        *watch = Some(clipboard::watch(types, |links| {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(main) = OFFERS.with(|o| o.borrow().upgrade()) {
                    main.offer(links);
                }
            });
        }));
    }

    fn remember_size(&self) {
        if self.main.is_visible() {
            let size = self.main.size();
            let workspace = self.main.workspace();
            self.prefs.update(|p| {
                p.window = Some(size);
                p.workspace = Some(workspace);
            });
        }
    }

    fn install_native_desktop(&self) {
        let menus = crate::menu::bar(self.system.borrow().is_some(), haul_types::DISCORD_URL.is_some());
        let weak = || self.me.clone();
        let (open, reopen, command, state, service, terminate) =
            (weak(), weak(), weak(), weak(), weak(), weak());
        let editing = weak();
        haul_native::install_macos_desktop(
            menus,
            AppHandlers {
                on_open_urls: Box::new(move |urls| {
                    with(&open, |i| {
                        report(reveal(&i.main, &i.prefs, &i.note_due));
                        i.main.open_os_inputs(&urls);
                    });
                }),
                on_reopen: Box::new(move || {
                    with(&reopen, |i| report(reveal(&i.main, &i.prefs, &i.note_due)));
                }),
                on_library_edit: Box::new(move |edit| {
                    let Some(i) = editing.upgrade() else { return false };
                    if !i.main.is_visible() || !i.main.ui().get_library_commands() {
                        return false;
                    }
                    let desktop = i.main.ui().global::<haul_ui_markup::main::DesktopUi>();
                    match edit {
                        haul_native::Edit::SelectAll => desktop.invoke_select_all(),
                        haul_native::Edit::Copy => desktop.invoke_copy_files(),
                        haul_native::Edit::Undo => desktop.invoke_undo(),
                        haul_native::Edit::Redo => desktop.invoke_redo(),
                        _ => return false,
                    }
                    true
                }),
                on_command: Box::new(move |cmd| {
                    with(&command, |i| i.handle_menu_command(cmd));
                }),
                menu_state: Box::new(move |cmd| {
                    state.upgrade().map_or_else(MenuState::default, |i| i.main.menu_state(cmd))
                }),
                on_service: Box::new(move |text| {
                    with(&service, |i| {
                        // What was selected in the other app: a sentence or a page, with links in it.
                        let links = clipboard::links(&text, &[]);
                        tracing::debug!(links = links.len(), "Download with Haul");
                        report(reveal(&i.main, &i.prefs, &i.note_due));
                        if links.is_empty() {
                            i.main.note(&tr!("There's no link in that text"));
                        } else {
                            i.main.paste(&links.join("\n"));
                        }
                    });
                }),
                on_terminate: Box::new(move || {
                    with(&terminate, |i| {
                        i.remember_size();
                        i.prefs.flush();
                    });
                }),
            },
        );
    }

    fn handle_menu_command(&self, cmd: MenuCommand) {
        match cmd {
            MenuCommand::About | MenuCommand::CheckUpdates => {
                self.prefs.update(|p| p.settings_page = 4);
                report(self.open_settings());
                if let Some(settings) = &*self.settings.borrow() {
                    settings.set_page(4);
                }
            }
            MenuCommand::Settings => report(self.open_settings()),
            MenuCommand::AddDownload => {
                report(reveal(&self.main, &self.prefs, &self.note_due));
                self.main.open_add(false);
            }
            MenuCommand::OpenTorrent => {
                report(reveal(&self.main, &self.prefs, &self.note_due));
                self.main.open_torrents();
            }
            MenuCommand::PasteLinks => {
                report(reveal(&self.main, &self.prefs, &self.note_due));
                self.main.paste_clipboard();
            }
            MenuCommand::OpenDownloadFolder => self.main.open_download_folder(),
            MenuCommand::PauseAll => self.main.pause_all(),
            MenuCommand::ResumeAll => self.main.resume_all(),
            MenuCommand::Shortcuts => report(self.open_settings_page(13)),
            MenuCommand::ShowMainWindow => report(reveal(&self.main, &self.prefs, &self.note_due)),
            MenuCommand::Discord => {
                if let Some(url) = haul_types::DISCORD_URL {
                    crate::main_window::open_external(url);
                }
            }
            MenuCommand::Amazynk => crate::main_window::open_external(haul_types::WEBSITE_URL),
            MenuCommand::Quit => {
                let _ = slint::quit_event_loop();
            }
            MenuCommand::ZoomIn | MenuCommand::ZoomOut | MenuCommand::ActualSize
                if self.main.is_visible() =>
            {
                self.main.menu_command(cmd);
            }
            // The rest are about what the main window shows: bring it up first.
            other => {
                report(reveal(&self.main, &self.prefs, &self.note_due));
                self.main.menu_command(other);
            }
        }
    }
}

pub(crate) fn push_toast(toast: crate::main_window::toast::Toast) {
    if let Some(main) = OFFERS.with(|o| o.borrow().upgrade()) {
        main.push_toast(toast);
    }
}

fn wire(inner: &Rc<Inner>) {
    OFFERS.with(|o| *o.borrow_mut() = Rc::downgrade(&inner.main));
    let weak = Rc::downgrade(inner);
    notify::on_reply(move |reply| {
        with(&weak, |i| match reply {
            Reply::Show(id) => {
                report(reveal(&i.main, &i.prefs, &i.note_due));
                i.main.reveal_task(id);
            }
            Reply::Add(links) => i.main.paste(&links.join("\n")),
            Reply::Playlist(group) => {
                report(reveal(&i.main, &i.prefs, &i.note_due));
                i.main.reveal_playlist(group);
            }
            Reply::Recent => {
                report(reveal(&i.main, &i.prefs, &i.note_due));
                i.main.show_view("new");
            }
            Reply::Open(_) | Reply::Reveal(_) => {}
        });
    });

    let weak = Rc::downgrade(inner);
    inner
        .main
        .ui()
        .global::<haul_ui_markup::main::DesktopUi>()
        .on_shortcuts(move || with(&weak, |i| i.handle_menu_command(MenuCommand::Shortcuts)));
    let weak = Rc::downgrade(inner);
    inner.main.on_open_settings(move || with(&weak, |i| report(i.open_settings())));
    let prefs = Rc::clone(&inner.prefs);
    inner.main.on_compact_changed(move |compact| prefs.update(|p| p.compact = compact));
    let prefs = Rc::clone(&inner.prefs);
    inner.main.ui().on_zoom_changed(move |step| prefs.update(|p| p.zoom_step = step));
    let prefs = Rc::clone(&inner.prefs);
    inner.main.on_seen_changed(move |seen| {
        let (before, ids) = (seen.before, seen.ids.iter().copied().collect());
        prefs.update(|p| (p.seen_before, p.seen) = (before, ids));
    });
    let weak = Rc::downgrade(inner);
    inner.main.on_open_browser(move || with(&weak, |i| report(i.open_settings_page(BROWSER_PAGE))));

    let weak = Rc::downgrade(inner);
    inner.main.on_close(move || {
        with(&weak, |i| {
            if let Some(settings) = &*i.settings.borrow() {
                settings.hide();
            }
            i.remember_size();
            if !i.prefs.get().told_tray {
                i.note_due.set(true);
            }
        });
    });
}

/// Shows the main window, with the one-time tray note if it was closed before.
fn reveal(main: &MainWindow, prefs: &Rc<Prefs>, note_due: &Cell<bool>) -> Result<(), PlatformError> {
    main.show()?;
    if note_due.replace(false) {
        let msg = if cfg!(target_os = "macos") {
            tr!("Haul kept running in the menu bar · quit from its menu or with ⌘Q")
        } else {
            tr!("Haul kept running in the tray · quit from its menu or with Ctrl+Q")
        };
        main.note(&msg);
        prefs.update(|p| p.told_tray = true);
    }
    Ok(())
}

fn with(weak: &Weak<Inner>, f: impl FnOnce(&Inner)) {
    if let Some(inner) = weak.upgrade() {
        f(&inner);
    }
}

/// Callbacks have no caller to hand an error to.
fn report(result: Result<(), PlatformError>) {
    if let Err(e) = result {
        tracing::warn!(error = %e, "window");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "test window and temporary preferences")]
mod tests {
    use slint::platform::{Key, WindowEvent};

    use super::*;

    fn shortcut(window: &slint::Window, modifier: Key, key: &str) {
        window.dispatch_event(WindowEvent::KeyPressed { text: modifier.into() });
        window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        window.dispatch_event(WindowEvent::KeyReleased { text: modifier.into() });
    }

    #[test]
    fn zoom_keys_reach_focused_fields_and_restore_with_the_window_size() {
        i_slint_backend_testing::init_no_event_loop();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui.json");
        let (client, _host) = haul_ipc::channel();
        let app = App::with_prefs_file(client.clone(), Some(path.clone())).unwrap();
        let main = app.main_window();
        main.set_size(960, 560);
        main.show().unwrap();
        let ui = main.ui();
        ui.set_is_macos(true);
        ui.invoke_type_in("report".into());
        shortcut(ui.window(), Key::Control, "=");
        assert_eq!(ui.get_zoom_step(), 1);
        assert_eq!(ui.get_query(), "report");
        main.open_add(false);
        shortcut(ui.window(), Key::Control, "+");
        assert_eq!(ui.get_zoom_step(), 2);
        assert!(ui.get_adding());
        shortcut(ui.window(), Key::Control, "-");
        assert_eq!(ui.get_zoom_step(), 1);
        assert_eq!(main.size(), (960, 560));
        app.inner.remember_size();
        app.inner.prefs.flush();
        main.hide().unwrap();
        drop(app);

        let app = App::with_prefs_file(client, Some(path)).unwrap();
        let main = app.main_window();
        main.show().unwrap();
        let ui = main.ui();
        assert_eq!(ui.get_zoom_step(), 1);
        assert_eq!(main.size(), (960, 560));
        ui.window().dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 2.0 });
        assert!((ui.window().scale_factor() - 2.2).abs() < 0.001);
        ui.set_is_macos(false);
        shortcut(ui.window(), Key::Control, "0");
        assert!((ui.window().scale_factor() - 2.0).abs() < f32::EPSILON);
        assert!(!main.menu_state(MenuCommand::ActualSize).enabled);
        for (command, limit) in [(MenuCommand::ZoomIn, 5), (MenuCommand::ZoomOut, -2)] {
            for _ in 0..10 {
                app.inner.handle_menu_command(command);
            }
            assert!(!main.menu_state(command).enabled);
            assert_eq!(ui.get_zoom_step(), limit);
        }
        app.inner.handle_menu_command(MenuCommand::ActualSize);
        assert_eq!(ui.get_zoom_step(), 0);
        main.hide().unwrap();
    }
    #[test]
    fn library_range_is_one_edit_and_text_keeps_its_own_shortcuts() {
        use haul_ipc::{Command, Snapshot, State, TaskView};
        use haul_types::TaskId;
        i_slint_backend_testing::init_no_event_loop();
        let (client, mut host) = haul_ipc::channel();
        host.publish(Snapshot {
            tasks: (1..=5)
                .map(|id| TaskView {
                    id: TaskId(id),
                    name: Some(format!("file-{id}.txt")),
                    finished_at: Some(12),
                    state: State::Done,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui.json");
        let app = App::with_prefs_file(client.clone(), Some(path.clone())).unwrap();
        let main = app.main_window();
        main.set_compact(true);
        main.show().unwrap();
        let ui = main.ui();
        ui.set_is_macos(true);
        let quit = Rc::new(Cell::new(false));
        let flag = quit.clone();
        ui.on_quit(move || flag.set(true));
        let desktop = ui.global::<haul_ui_markup::main::DesktopUi>();
        desktop.invoke_navigate("first".into(), false);
        desktop.invoke_navigate("down".into(), true);
        desktop.invoke_navigate("down".into(), true);
        let primary = ui.get_selected();
        ui.invoke_remove(primary.clone());
        let Some(Command::Archive(ids)) = host.try_recv() else {
            panic!("selection should be removed together")
        };
        assert_eq!(ids.len(), 3);
        shortcut(ui.window(), Key::Control, "z");
        assert_eq!(host.try_recv(), Some(Command::UndoQueue { expected: None }));
        assert!(!quit.get(), "pressing Command alone must never trigger Quit");
        app.inner.remember_size();
        app.inner.prefs.flush();
        main.hide().unwrap();
        drop(app);
        let app = App::with_prefs_file(client, Some(path)).unwrap();
        let main = app.main_window();
        main.show().unwrap();
        assert_eq!(main.ui().get_selected(), primary);
        main.ui().invoke_remove(primary);
        assert_eq!(host.try_recv(), Some(Command::Archive(ids)));
        main.ui().invoke_type_in("field text".into());
        shortcut(main.ui().window(), Key::Control, "a");
        shortcut(main.ui().window(), Key::Control, "z");
        assert!(host.try_recv().is_none(), "text editing must not change queue history");
    }
}
