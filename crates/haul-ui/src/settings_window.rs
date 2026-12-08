//! Settings, a panel over the main window: host settings, speed, mini mode, the browser extension
//! and About. The markup's `SettingsUi` and `More` globals are its properties and callbacks.

mod more;

use std::{cell::RefCell, path::PathBuf, rc::Rc, sync::Arc, time::Duration};

use haul_ipc::{Client, Command, HostProxy, HostSettings, Proxy, Totals};
use haul_types::Rate;
use haul_ui_markup::main::{AppWindow, HostPrefs, HostProxyRow, SettingsUi};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

use crate::{
    BrowserSetup, NoUpdates, System, Tray, UpdateStatus, clipboard, clock,
    i18n::{self, tr},
    look::{self, ThemeChoice},
    main_window::{format, open_external},
    prefs::Prefs,
    speed,
};

const CHROME_URL: Option<&str> = option_env!("HAUL_CHROME_STORE_URL");
const FIREFOX_URL: Option<&str> = option_env!("HAUL_FIREFOX_STORE_URL");
const RELEASE_PAGE: Option<&str> = option_env!("HAUL_RELEASE_PAGE");
/// Fixed limits Settings offers after "No limit" and "Half link".
const LIMITS: [u64; 6] = [1, 2, 5, 10, 25, 50];
const POLL: Duration = Duration::from_millis(250);

/// Settings' properties and callbacks, on the main window where the panel opens.
pub(crate) trait Panel {
    fn panel(&self) -> SettingsUi<'_>;
}

impl Panel for AppWindow {
    fn panel(&self) -> SettingsUi<'_> {
        self.global::<SettingsUi<'_>>()
    }
}

/// Wired on first use; closing only hides the panel, so reopening is instant.
pub(crate) struct Settings {
    ui: AppWindow,
    state: Rc<RefCell<State>>,
    poll: Rc<Timer>,
}

struct State {
    client: Client,
    totals: Totals,
    /// What the speed page's choices set, in order.
    limits: Vec<Option<Rate>>,
    /// The folder last shown, so typing isn't overwritten until the host's value changes.
    shown_dir: Option<PathBuf>,
    /// Likewise the seeding ratio and proxy fields, as of these settings.
    seen: Option<HostSettings>,
    system: Option<Arc<dyn System>>,
    update: Option<UpdateStatus>,
    /// The import file being previewed, and its kind in words.
    import: Option<haul_import::Preview>,
    import_source: Option<String>,
    /// A pairing code typed wrong; the host's own LAN error shows otherwise.
    lan_error: Option<String>,
    /// The programs of the rule open in the editor, saved with it.
    rule_hooks: Vec<haul_ipc::Hook>,
}

impl Settings {
    /// Settings in `main`. `relabel` redraws the other windows' Rust-made text after a language
    /// change; `apply` puts changed notification and clipboard settings into effect.
    pub(crate) fn new(
        client: Client,
        main: &AppWindow,
        tray: &Tray,
        prefs: &Rc<Prefs>,
        relabel: impl Fn() + 'static,
        apply: impl Fn() + 'static,
    ) -> Self {
        let ui = main.clone_strong();
        ui.panel().set_page(i32::try_from(prefs.get().settings_page).unwrap_or_default());
        ui.panel().set_version(env!("CARGO_PKG_VERSION").into());
        ui.panel().set_community(haul_types::DISCORD_URL.is_some());
        ui.panel().set_nearby(haul_types::NEARBY_COMPUTERS);
        ui.panel().set_is_macos(cfg!(target_os = "macos"));
        ui.panel().set_chrome_url(CHROME_URL.unwrap_or_default().into());
        ui.panel().set_firefox_url(FIREFOX_URL.unwrap_or_default().into());
        ui.panel().set_release_page(RELEASE_PAGE.unwrap_or_default().into());
        // Release builds name their repository; the website has its own link.
        ui.panel().set_project_url(option_env!("HAUL_PROJECT_URL").unwrap_or_default().into());
        tray.attach_settings(&ui);

        let state = Rc::new(RefCell::new(State {
            client,
            totals: Totals::default(),
            limits: Vec::new(),
            shown_dir: None,
            seen: None,
            system: None,
            update: None,
            import: None,
            import_source: None,
            lan_error: None,
            rule_hooks: Vec::new(),
        }));
        let poll = Rc::new(Timer::default());
        let settings = Self { ui, state, poll };
        settings.wire(prefs);
        settings.wire_look(prefs, relabel);
        settings.wire_network();
        settings.wire_system(prefs);
        settings.wire_notices(prefs, apply);
        more::wire(&settings.ui, &settings.state);
        settings
    }

    /// Opens the panel, if it isn't open; the app shows the main window first.
    pub(crate) fn show(&self) {
        if !self.is_open() {
            self.pull(true);
            self.start_polling();
            self.read_autostart();
            self.ui.panel().set_open(true);
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.ui.panel().get_open()
    }

    /// Shows the start-at-login and update controls, backed by `system`.
    pub(crate) fn set_system(&self, system: Arc<dyn System>) {
        self.ui.panel().set_has_system(true);
        if let Ok(mut s) = self.state.try_borrow_mut() {
            s.system = Some(system);
            s.update = None;
            s.refresh_update(&self.ui);
        }
        if self.is_open() {
            self.read_autostart();
        }
    }

    /// Asks the system off the UI thread; the switch follows when it answers.
    fn read_autostart(&self) {
        let Some(system) = self.state.try_borrow().ok().and_then(|s| s.system.clone()) else { return };
        let weak = self.ui.as_weak();
        std::thread::spawn(move || {
            let on = system.autostart();
            let _ = weak.upgrade_in_event_loop(move |ui| match on {
                Ok(on) => ui.panel().set_autostart(on),
                Err(e) => ui.panel().set_autostart_error(tr!("Can't tell: {}", e).into()),
            });
        });
    }

    pub(crate) fn hide(&self) {
        self.poll.stop();
        self.ui.panel().set_open(false);
    }

    /// Shows what the import file at `path` lists, to pick from.
    pub(crate) fn preview_import(&self, path: &std::path::Path) {
        if let Ok(mut s) = self.state.try_borrow_mut() {
            more::open_preview(&mut s, &self.ui, path);
        }
    }

    pub(crate) fn set_page(&self, page: u32) {
        self.ui.panel().set_page(i32::try_from(page).unwrap_or_default());
    }

    /// Syncs the Appearance segmented control after a theme change from another window.
    pub(crate) fn sync_theme(&self, theme: ThemeChoice) {
        self.ui.panel().set_theme_choice(index(ThemeChoice::ALL.iter().position(|&t| t == theme)));
    }

    /// Follows the host only while open.
    fn start_polling(&self) {
        let state = Rc::clone(&self.state);
        let weak = self.ui.as_weak();
        self.poll.start(TimerMode::Repeated, POLL, move || {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(mut s) = state.try_borrow_mut() else { return };
            if s.client.has_changed() {
                s.totals = s.client.latest().totals;
                s.render(&ui, false);
            } else if s.totals.lan.pairing_code.is_some() {
                // The pairing code's countdown; the text only changes once a second.
                more::render_lan(
                    &ui.global::<haul_ui_markup::tray::More<'_>>(),
                    &s.totals,
                    s.lan_error.as_deref(),
                );
            }
            s.refresh_update(&ui);
        });
    }

    fn pull(&self, force: bool) {
        if let Ok(mut s) = self.state.try_borrow_mut() {
            s.totals = s.client.latest().totals;
            s.render(&self.ui, force);
        }
    }

    fn wire_look(&self, prefs: &Rc<Prefs>, relabel: impl Fn() + 'static) {
        let saved = prefs.get();
        let ui = &self.ui;
        ui.panel().set_theme_choice(index(ThemeChoice::ALL.iter().position(|&t| t == saved.theme)));
        let language = saved.language.as_deref().and_then(|l| i18n::LANGUAGES.iter().position(|c| c.0 == l));
        ui.panel().set_language_choice(language.map_or(0, |i| index(Some(i + 1))));
        ui.panel().set_language_names(language_names());
        let (p, state, weak) = (Rc::clone(prefs), Rc::clone(&self.state), ui.as_weak());
        ui.panel().on_look_changed(move |theme, language| {
            let theme = usize::try_from(theme).ok().and_then(|i| ThemeChoice::ALL.get(i)).copied();
            let language = usize::try_from(language)
                .ok()
                .and_then(|i| i.checked_sub(1))
                .and_then(|i| i18n::LANGUAGES.get(i))
                .map(|l| l.0.to_owned());
            let before = p.get().language;
            p.update(|p| {
                p.theme = theme.unwrap_or_default();
                p.language.clone_from(&language);
            });
            look::set(theme.unwrap_or_default());
            if before != language {
                i18n::select(i18n::resolve(language.as_deref()));
                relabel();
                if let (Some(ui), Ok(mut s)) = (weak.upgrade(), state.try_borrow_mut()) {
                    ui.panel().set_language_names(language_names());
                    s.render(&ui, false);
                }
            }
        });
        let state = Rc::clone(&self.state);
        let weak = ui.as_weak();
        ui.panel().on_import(move || more::pick_import(&state, weak.clone(), false));
    }

    fn wire(&self, prefs: &Rc<Prefs>) {
        let ui = &self.ui;
        // The markup has closed the panel already (Escape, the close button, a click outside).
        let poll = Rc::downgrade(&self.poll);
        ui.panel().on_close_window(move || {
            if let Some(poll) = poll.upgrade() {
                poll.stop();
            }
        });
        let p = Rc::clone(prefs);
        ui.panel().on_page_changed(move |page| {
            p.update(|p| p.settings_page = u32::try_from(page).unwrap_or_default());
        });

        let state = Rc::clone(&self.state);
        ui.panel().on_configure(move |host| {
            if let Ok(s) = state.try_borrow() {
                s.configure(from_prefs(&host, &s.totals.settings));
            }
        });
        let state = Rc::clone(&self.state);
        ui.panel().on_pick_folder(move || pick_folder(&state));
        let state = Rc::clone(&self.state);
        ui.panel().on_open_folder(move || {
            if let Ok(s) = state.try_borrow() {
                let dir = &s.totals.settings.download_dir;
                if dir.as_os_str().is_empty() {
                    return;
                }
                let _ = std::fs::create_dir_all(dir);
                open_external(dir);
            }
        });
        let state = Rc::clone(&self.state);
        ui.panel().on_set_limit(move |i| {
            if let Ok(s) = state.try_borrow()
                && let Some(&limit) = usize::try_from(i).ok().and_then(|i| s.limits.get(i))
            {
                s.send(Command::SetLimit(limit));
            }
        });
        let state = Rc::clone(&self.state);
        ui.panel().on_set_custom_limit(move |text| {
            if let (Ok(s), Ok(limit)) = (state.try_borrow(), speed::parse_mb(&text)) {
                s.send(Command::SetLimit(limit));
            }
        });
        ui.panel().on_open_url(|url| open_external(url.as_str()));
        ui.panel().on_open_community(|| {
            if let Some(url) = haul_types::DISCORD_URL {
                open_external(url);
            }
        });
    }
}

impl Settings {
    fn wire_network(&self) {
        let ui = &self.ui;
        let (state, weak) = (Rc::clone(&self.state), ui.as_weak());
        ui.panel().on_set_seeding(move |mode, text| {
            let (Some(ui), Ok(s)) = (weak.upgrade(), state.try_borrow()) else { return };
            let ratio = match mode {
                0 => Ok(None),
                1 => Ok(Some(0.0)),
                _ => parse_ratio(&text).map(Some),
            };
            match ratio {
                Ok(seed_ratio) => {
                    ui.panel().set_seed_error(SharedString::new());
                    s.configure(HostSettings { seed_ratio, ..s.totals.settings.clone() });
                }
                Err(e) => ui.panel().set_seed_error(e.into()),
            }
        });
        let (state, weak) = (Rc::clone(&self.state), ui.as_weak());
        ui.panel().on_set_proxy(move |mode, text| {
            let (Some(ui), Ok(s)) = (weak.upgrade(), state.try_borrow()) else { return };
            let proxy = match mode {
                0 => Ok(Proxy::None),
                1 => Ok(Proxy::System),
                _ => proxy_url(&text).map(Proxy::Url),
            };
            match proxy {
                Ok(proxy) => {
                    ui.panel().set_proxy_error(SharedString::new());
                    s.configure(HostSettings { proxy, ..s.totals.settings.clone() });
                }
                Err(e) => ui.panel().set_proxy_error(e.into()),
            }
        });
        let (state, weak) = (Rc::clone(&self.state), ui.as_weak());
        ui.panel().on_add_host_proxy(move |host, text| {
            let (Some(ui), Ok(s)) = (weak.upgrade(), state.try_borrow()) else { return };
            match host_proxy(&host, &text) {
                Ok(entry) => {
                    ui.panel().set_host_proxy_error(SharedString::new());
                    let mut settings = s.totals.settings.clone();
                    settings.host_proxies.retain(|p| p.host != entry.host);
                    settings.host_proxies.push(entry);
                    s.configure(settings);
                }
                Err(e) => ui.panel().set_host_proxy_error(e.into()),
            }
        });
        let state = Rc::clone(&self.state);
        ui.panel().on_remove_host_proxy(move |i| {
            let Ok(s) = state.try_borrow() else { return };
            let mut settings = s.totals.settings.clone();
            if let Ok(i) = usize::try_from(i)
                && i < settings.host_proxies.len()
            {
                settings.host_proxies.remove(i);
                s.configure(settings);
            }
        });
        let state = Rc::clone(&self.state);
        ui.panel().on_forget_login(move |host| {
            if let Ok(s) = state.try_borrow() {
                s.send(Command::ForgetLogin(host.to_string()));
            }
        });
    }

    fn wire_notices(&self, prefs: &Rc<Prefs>, apply: impl Fn() + 'static) {
        let ui = &self.ui;
        let saved = prefs.get();
        ui.panel().set_notifications(!saved.quiet);
        ui.panel().set_watch_clipboard(saved.watch_clipboard);
        ui.panel()
            .set_clipboard_types(saved.clipboard_types.as_deref().unwrap_or(clipboard::DEFAULT_TYPES).into());
        let apply = Rc::new(apply);
        let (p, weak, a) = (Rc::clone(prefs), ui.as_weak(), Rc::clone(&apply));
        ui.panel().on_set_notifications(move |on| {
            p.update(|p| p.quiet = !on);
            if let Some(ui) = weak.upgrade() {
                ui.panel().set_notifications(on);
            }
            a();
        });
        let (p, weak, a) = (Rc::clone(prefs), ui.as_weak(), Rc::clone(&apply));
        ui.panel().on_set_watch_clipboard(move |on| {
            p.update(|p| p.watch_clipboard = on);
            if let Some(ui) = weak.upgrade() {
                ui.panel().set_watch_clipboard(on);
            }
            a();
        });
        let (p, weak) = (Rc::clone(prefs), ui.as_weak());
        ui.panel().on_set_clipboard_types(move |text| {
            let types = clipboard::parse_types(&text).join(" ");
            p.update(|p| p.clipboard_types = Some(types.clone()));
            if let Some(ui) = weak.upgrade() {
                ui.panel().set_clipboard_types(types.into());
            }
            apply();
        });
    }

    fn wire_system(&self, prefs: &Rc<Prefs>) {
        let ui = &self.ui;
        let (state, weak) = (Rc::clone(&self.state), ui.as_weak());
        ui.panel().on_check_browser(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.panel().get_browser_setup() == BrowserSetup::Checking {
                return;
            }
            let Some(system) = state.try_borrow().ok().and_then(|s| s.system.clone()) else { return };
            ui.panel().set_browser_setup(BrowserSetup::Checking);
            ui.panel().set_browser_error(SharedString::new());
            let weak = weak.clone();
            std::thread::spawn(move || {
                let result = system.setup_browser();
                let _ = weak.upgrade_in_event_loop(move |ui| match result {
                    Ok(setup) => ui.panel().set_browser_setup(setup),
                    Err(error) => {
                        ui.panel().set_browser_error(error.into());
                        ui.panel().set_browser_setup(BrowserSetup::Failed);
                    }
                });
            });
        });
        ui.panel().set_auto_update(!prefs.get().manual_updates);
        let (state, weak) = (Rc::clone(&self.state), ui.as_weak());
        ui.panel().on_set_autostart(move |on| {
            let Some(system) = state.try_borrow().ok().and_then(|s| s.system.clone()) else { return };
            let weak = weak.clone();
            std::thread::spawn(move || {
                let result = system.set_autostart(on).and_then(|()| system.autostart());
                let _ = weak.upgrade_in_event_loop(move |ui| match result {
                    Ok(on) => {
                        ui.panel().set_autostart(on);
                        ui.panel().set_autostart_error(SharedString::new());
                    }
                    Err(e) => ui.panel().set_autostart_error(tr!("Couldn't change it: {}", e).into()),
                });
            });
        });
        let (state, weak, p) = (Rc::clone(&self.state), ui.as_weak(), Rc::clone(prefs));
        ui.panel().on_set_auto_update(move |on| {
            p.update(|p| p.manual_updates = !on);
            if let Some(ui) = weak.upgrade() {
                ui.panel().set_auto_update(on);
            }
            if let Some(system) = state.try_borrow().ok().and_then(|s| s.system.clone()) {
                system.set_automatic_updates(on);
            }
        });
        let state = Rc::clone(&self.state);
        ui.panel().on_run_update(move || {
            let Ok(s) = state.try_borrow() else { return };
            let Some(system) = s.system.clone() else { return };
            match system.update_status() {
                UpdateStatus::Ready { .. } => {
                    system.restart_after_quit();
                    let _ = slint::quit_event_loop();
                }
                UpdateStatus::Checking | UpdateStatus::Downloading { .. } | UpdateStatus::Unavailable(_) => {}
                UpdateStatus::Available { .. } => {
                    std::thread::spawn(move || {
                        if let UpdateStatus::Ready { .. } = system.check_updates(true) {
                            system.restart_after_quit();
                            let _ = slint::invoke_from_event_loop(|| drop(slint::quit_event_loop()));
                        }
                    });
                }
                UpdateStatus::Idle | UpdateStatus::UpToDate | UpdateStatus::Failed(_) => {
                    std::thread::spawn(move || drop(system.check_updates(false)));
                }
            }
        });
    }
}

impl State {
    /// Redraws the update line when the status changed.
    fn refresh_update(&mut self, ui: &AppWindow) {
        let Some(system) = &self.system else { return };
        let status = system.update_status();
        if self.update.as_ref() == Some(&status) {
            return;
        }
        let (text, action) = update_texts(&status);
        ui.panel().set_update_text(text.into());
        ui.panel().set_update_action(action.into());
        ui.panel().set_can_update(!matches!(status, UpdateStatus::Unavailable(_)));
        self.update = Some(status);
    }

    fn send(&self, command: Command) {
        // A closed host simply stops answering; the window stays usable.
        let _ = self.client.send(command);
    }

    fn configure(&self, settings: HostSettings) {
        if settings != self.totals.settings {
            self.send(Command::Configure(settings));
        }
    }

    fn render(&mut self, ui: &AppWindow, force: bool) {
        ui.panel().set_browser_contact(
            self.totals.browser_contact.map_or_default(|at| clock::describe(&clock::now(), at).into()),
        );
        let t = &self.totals;
        ui.panel().set_host(to_prefs(&t.settings));
        ui.panel().set_active_now(
            if t.active_limit > 0 { tr!("Auto · {} now", t.active_limit) } else { String::new() }.into(),
        );
        if force || self.shown_dir.as_ref() != Some(&t.settings.download_dir) {
            ui.panel().set_folder_text(t.settings.download_dir.display().to_string().into());
            self.shown_dir = Some(t.settings.download_dir.clone());
        }
        let choices = speed::choices(t.link_capacity, &LIMITS);
        ui.panel().set_limit_index(speed::index_of(&choices, t.limit));
        ui.panel().set_limit_text(
            t.limit.map_or_else(|| tr!("no limit"), |r| crate::main_window::format::rate(r.0)).into(),
        );
        let labels: Vec<SharedString> = choices.iter().map(|c| c.0.as_str().into()).collect();
        if ui.panel().get_limit_labels().iter().ne(labels.iter().cloned()) {
            ui.panel().set_limit_labels(ModelRc::new(VecModel::from(labels)));
        }
        self.limits = choices.into_iter().map(|c| c.1).collect();
        ui.panel().set_capacity(t.link_capacity.map_or_default(speed::capacity).into());
        more::render(ui, self, self.seen.as_ref().filter(|_| !force));
        self.render_network(ui, force);
        if force {
            self.update = None;
            self.refresh_update(ui);
        }
    }

    fn render_network(&mut self, ui: &AppWindow, force: bool) {
        let s = &self.totals.settings;
        ui.panel().set_seed_mode(match s.seed_ratio {
            None => 0,
            Some(r) if r <= 0.0 => 1,
            Some(_) => 2,
        });
        let seen = self.seen.as_ref().filter(|_| !force);
        if seen.is_none_or(|old| old.seed_ratio != s.seed_ratio) {
            let ratio = s.seed_ratio.filter(|&r| r > 0.0).unwrap_or(1.0);
            ui.panel().set_seed_ratio(format::fixed(f64::from(ratio), 1).into());
        }
        ui.panel().set_proxy_mode(match s.proxy {
            Proxy::None => 0,
            Proxy::System => 1,
            Proxy::Url(_) => 2,
        });
        if let Proxy::Url(url) = &s.proxy
            && seen.is_none_or(|old| old.proxy != s.proxy)
        {
            ui.panel().set_proxy_url(url.as_str().into());
        }
        self.seen = Some(s.clone());
        let rows: Vec<HostProxyRow> = s
            .host_proxies
            .iter()
            .map(|p| HostProxyRow { host: p.host.as_str().into(), proxy: describe(&p.proxy).into() })
            .collect();
        if ui.panel().get_host_proxies().iter().ne(rows.iter().cloned()) {
            ui.panel().set_host_proxies(ModelRc::new(VecModel::from(rows)));
        }
        let logins: Vec<SharedString> = self.totals.logins.iter().map(|h| h.as_str().into()).collect();
        if ui.panel().get_logins().iter().ne(logins.iter().cloned()) {
            ui.panel().set_logins(ModelRc::new(VecModel::from(logins)));
        }
    }
}

/// The status line and the button's label (empty for none).
fn update_texts(status: &UpdateStatus) -> (String, String) {
    match status {
        UpdateStatus::Unavailable(NoUpdates::NoFeed) => {
            (tr!("This build of Haul doesn't update itself."), String::new())
        }
        UpdateStatus::Unavailable(NoUpdates::Flatpak) => {
            (tr!("Flatpak keeps Haul up to date."), String::new())
        }
        UpdateStatus::Unavailable(NoUpdates::NotInstalled) => (
            tr!("Haul wasn't installed with its installer, so update it the way you installed it."),
            String::new(),
        ),
        UpdateStatus::Idle => (tr!("Not checked for updates yet."), tr!("Check now")),
        UpdateStatus::Checking => (tr!("Checking for updates…"), String::new()),
        UpdateStatus::UpToDate => (tr!("Haul is up to date."), tr!("Check now")),
        UpdateStatus::Available { version } => {
            (tr!("Haul {} is available.", version), tr!("Download and restart"))
        }
        UpdateStatus::Downloading { version, percent } => (
            tr!("Downloading Haul {} · {}", version, format::percent(f32::from(*percent) / 100.0)),
            String::new(),
        ),
        UpdateStatus::Ready { version } => {
            (tr!("Haul {} is downloaded and installs when Haul quits.", version), tr!("Restart now"))
        }
        UpdateStatus::Failed(e) => (tr!("Couldn't check for updates: {}", e), tr!("Try again")),
    }
}

fn parse_ratio(text: &str) -> Result<f32, String> {
    text.trim()
        .replace(',', ".")
        .parse::<f32>()
        .ok()
        .filter(|r| r.is_finite() && *r > 0.0 && *r <= 1000.0)
        .ok_or_else(|| tr!("Enter a ratio above 0, like 1.0 or 2.5."))
}

/// A proxy address as typed, if its scheme is one Haul speaks.
fn proxy_url(text: &str) -> Result<String, String> {
    let text = text.trim();
    let ok = text.split_once("://").is_some_and(|(scheme, rest)| {
        ["http", "https", "socks5", "socks5h"].contains(&scheme.to_ascii_lowercase().as_str())
            && !rest.trim_matches('/').is_empty()
            && !rest.contains(char::is_whitespace)
    });
    if ok {
        Ok(text.to_owned())
    } else {
        Err(tr!("Use http://, https://, socks5:// or socks5h:// followed by the proxy's address."))
    }
}

/// A per-site entry from a host (a bare name or a link) and "direct", "system" or an address.
fn host_proxy(host: &str, proxy: &str) -> Result<HostProxy, String> {
    let host = host.trim();
    let host = host.split_once("://").map_or(host, |(_, rest)| rest);
    let host = host.split(['/', '?', '#']).next().unwrap_or_default();
    let host = host.rsplit('@').next().unwrap_or_default().trim_start_matches("*.").to_ascii_lowercase();
    if host.is_empty() || host.contains(char::is_whitespace) {
        return Err(tr!("Enter a site such as example.com."));
    }
    let word = proxy.trim().to_lowercase();
    let proxy = if word.is_empty() || word == "direct" || word == tr!("direct").to_lowercase() {
        Proxy::None
    } else if word == "system" || word == tr!("system").to_lowercase() {
        Proxy::System
    } else {
        Proxy::Url(proxy_url(proxy)?)
    };
    Ok(HostProxy { host, proxy })
}

/// How a per-site proxy reads in the list; a password in the address is hidden.
fn describe(proxy: &Proxy) -> String {
    match proxy {
        Proxy::None => tr!("direct"),
        Proxy::System => tr!("system"),
        Proxy::Url(url) => match url.split_once("://").and_then(|(s, rest)| Some((s, rest.split_once('@')?)))
        {
            Some((scheme, (login, rest))) if login.contains(':') => {
                let user = login.split(':').next().unwrap_or_default();
                format!("{scheme}://{user}:•••@{rest}")
            }
            _ => url.clone(),
        },
    }
}

/// Asks for a folder with the system's picker; the choice goes to the host.
fn pick_folder(state: &Rc<RefCell<State>>) {
    let current = state.try_borrow().map_or_default(|s| s.totals.settings.download_dir.clone());
    let state = Rc::downgrade(state);
    let mut dialog = rfd::AsyncFileDialog::new().set_title(tr!("Download folder"));
    if current.is_dir() {
        dialog = dialog.set_directory(&current);
    }
    let picked = slint::spawn_local(async move {
        let Some(dir) = dialog.pick_folder().await else { return };
        if let Some(state) = state.upgrade()
            && let Ok(s) = state.try_borrow()
        {
            s.configure(HostSettings { download_dir: dir.path().to_path_buf(), ..s.totals.settings.clone() });
        }
    });
    if let Err(e) = picked {
        tracing::warn!(error = %e, "could not open the folder picker");
    }
}

fn source(format: haul_import::Format) -> String {
    match format {
        haul_import::Format::Idm => tr!("an IDM export"),
        haul_import::Format::Fdm => tr!("a Free Download Manager list"),
        haul_import::Format::Aria2 => tr!("an aria2 list"),
        haul_import::Format::Crawljob => tr!("a JDownloader crawljob"),
        haul_import::Format::UrlList => tr!("a list of links"),
    }
}

fn language_names() -> ModelRc<SharedString> {
    let names = std::iter::once(tr!("System").into()).chain(i18n::LANGUAGES.iter().map(|l| l.1.into()));
    ModelRc::new(VecModel::from(names.collect::<Vec<SharedString>>()))
}

fn index(i: Option<usize>) -> i32 {
    i.and_then(|i| i32::try_from(i).ok()).unwrap_or_default()
}

fn to_prefs(s: &HostSettings) -> HostPrefs {
    HostPrefs {
        download_dir: s.download_dir.display().to_string().into(),
        max_active: i32::try_from(s.max_active).unwrap_or(i32::MAX),
        max_connections: i32::try_from(s.max_connections).unwrap_or(i32::MAX),
        categorise: s.categorise,
        keep_awake: s.keep_awake,
        auto_active: s.auto_active,
        auto_connections: s.auto_connections,
    }
}

fn from_prefs(p: &HostPrefs, current: &HostSettings) -> HostSettings {
    let dir = p.download_dir.trim();
    HostSettings {
        download_dir: if dir.is_empty() { current.download_dir.clone() } else { PathBuf::from(dir) },
        max_active: u32::try_from(p.max_active).unwrap_or(current.max_active).max(1),
        max_connections: u32::try_from(p.max_connections).unwrap_or(current.max_connections).max(1),
        categorise: p.categorise,
        keep_awake: p.keep_awake,
        auto_active: p.auto_active,
        auto_connections: p.auto_connections,
        // Not edited here yet; kept as the host has them.
        ..current.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxies_and_ratios() {
        assert_eq!(parse_ratio("1,5"), Ok(1.5));
        assert!(parse_ratio("0").is_err() && parse_ratio("x").is_err());
        assert_eq!(proxy_url(" socks5h://127.0.0.1:9050 "), Ok("socks5h://127.0.0.1:9050".into()));
        assert!(proxy_url("ftp://proxy").is_err() && proxy_url("http://").is_err());
        let entry = host_proxy("https://Files.Example.com/x", "direct").unwrap();
        assert_eq!(entry, HostProxy { host: "files.example.com".into(), proxy: Proxy::None });
        assert_eq!(host_proxy("example.com", "system").unwrap().proxy, Proxy::System);
        assert!(host_proxy("", "direct").is_err());
        assert_eq!(describe(&Proxy::Url("http://me:secret@p:8080".into())), "http://me:•••@p:8080");
    }

    #[test]
    fn host_prefs_round_trip() {
        let s = HostSettings { download_dir: "/tmp/dl".into(), max_active: 4, ..HostSettings::default() };
        assert_eq!(from_prefs(&to_prefs(&s), &HostSettings::default()), s);
        let blank = HostPrefs { download_dir: " ".into(), max_active: -3, ..to_prefs(&s) };
        let kept = from_prefs(&blank, &s);
        assert_eq!(kept.download_dir, s.download_dir);
        assert_eq!(kept.max_active, 4);
        assert!(kept.auto_active && kept.auto_connections, "Auto is on by default");
        let manual = HostSettings { auto_active: false, auto_connections: false, ..s.clone() };
        let back = from_prefs(&to_prefs(&manual), &s);
        assert!(!back.auto_active && !back.auto_connections);
        assert!(from_prefs(&HostPrefs { auto_connections: true, ..to_prefs(&manual) }, &s).auto_connections);
    }
}
