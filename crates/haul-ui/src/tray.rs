//! Tray / menu-bar mini mode: the icon, its popover and the floating windows.

mod icon;
mod place;
mod settings;
mod view;

use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

use haul_ipc::{Client, Command, Snapshot};
use haul_types::Rate;
use haul_ui_markup::tray::{
    AppWindow, HaulTray, MiniItem, MiniPill, MiniStrip, MiniTotals, SettingsUi, TrayPopover,
};
use slint::{
    ComponentHandle, Model, ModelRc, PlatformError, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode, VecModel,
};

pub use self::settings::{
    ClickAction, Floating, IconStyle, LimitPreset, ListCount, MiniModeSettings, PauseUntil,
};
use self::{icon::IconSpec, place::Corner, view::Local};
use crate::i18n::tr;

/// macOS draws the tray `title` next to the icon; elsewhere the speed goes into the pixels.
const SPEED_IN_TITLE: bool = cfg!(target_os = "macos");
/// Same click that hid the popover by stealing focus must not reopen it.
const REOPEN_GUARD: Duration = Duration::from_millis(300);
/// Update rate while the popover or a floating window shows numbers.
const POLL: Duration = Duration::from_millis(250);
/// With only the icon showing, which changes slowly and costs a D-Bus round trip per update.
const ICON_ONLY_POLL: Duration = Duration::from_secs(1);
/// Fill levels for the icon's lane bars: about one per pixel of a 32 px icon.
const ICON_LEVELS: f32 = 32.0;

type OnChanged = Box<dyn Fn(&MiniModeSettings)>;

/// The tray icon plus everything it opens. Drop it to remove them all.
pub struct Tray {
    inner: Rc<Inner>,
    _poll: Timer,
}

impl std::fmt::Debug for Tray {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tray").field("settings", &self.inner.settings.borrow()).finish_non_exhaustive()
    }
}

impl Tray {
    pub fn new(
        client: Client,
        settings: MiniModeSettings,
        on_open_main: impl Fn() + 'static,
    ) -> Result<Self, PlatformError> {
        let popover = TrayPopover::new()?;
        crate::look::follow(&popover);
        let popover_shown = crate::timing::first_frame(popover.window(), "popover");
        // Slint creates the native icon on the next change-handler pass, which any new
        // window triggers, and never retries if the image was empty then.
        let tray = HaulTray::new()?;
        // An out-of-sight run never gives it a picture, so no icon appears in the menu bar
        // (Slint logs once that it couldn't make one).
        if !crate::out_of_sight() {
            tray.set_picture(IconSpec::placeholder().render());
        }
        let inner = Rc::new(Inner {
            client: RefCell::new(client),
            settings: RefCell::new(settings),
            snapshot: RefCell::default(),
            local: RefCell::default(),
            icon: RefCell::default(),
            on_open_main: Box::new(on_open_main),
            on_open_settings: RefCell::default(),
            on_changed: RefCell::default(),
            tray,
            popover,
            popover_shown,
            strip: RefCell::default(),
            pill: RefCell::default(),
            settings_ui: RefCell::default(),
            items: Rc::new(VecModel::default()),
            until_rows: RefCell::new(ModelRc::default()),
            dismissed_at: Cell::new(None),
            refreshed_at: Cell::new(Instant::now()),
        });
        inner.wire_tray();
        inner.wire_popover();
        *inner.snapshot.borrow_mut() = inner.client.borrow_mut().latest();
        inner.apply_settings()?;

        let poll = Timer::default();
        let weak = Rc::downgrade(&inner);
        poll.start(TimerMode::Repeated, POLL, move || {
            if let Some(inner) = weak.upgrade() {
                inner.poll();
            }
        });
        Ok(Self { inner, _poll: poll })
    }

    pub fn settings(&self) -> MiniModeSettings {
        self.inner.settings.borrow().clone()
    }

    /// Applies new settings everywhere at once.
    pub fn set_settings(&self, settings: MiniModeSettings) -> Result<(), PlatformError> {
        *self.inner.settings.borrow_mut() = settings;
        self.inner.apply_settings()
    }

    /// Called by the tray menu's "Settings…".
    pub fn on_open_settings(&self, f: impl Fn() + 'static) {
        *self.inner.on_open_settings.borrow_mut() = Some(Box::new(f));
    }

    /// Called whenever the settings change, e.g. to save them.
    pub fn on_settings_changed(&self, f: impl Fn(&MiniModeSettings) + 'static) {
        *self.inner.on_changed.borrow_mut() = Some(Box::new(f));
    }

    /// Feeds Settings' mini-mode page and its live preview, in `ui`, the main window.
    pub(crate) fn attach_settings(&self, ui: &AppWindow) {
        self.inner.attach_settings(ui);
    }

    /// Rebuilds the text made in Rust, e.g. after the language changed, while the tray lives.
    pub(crate) fn relabeler(&self) -> impl Fn() + 'static {
        let weak = Rc::downgrade(&self.inner);
        move || with(&weak, Inner::apply_settings)
    }

    pub fn toggle_popover(&self) -> Result<(), PlatformError> {
        self.inner.toggle_popover()
    }

    /// Hides the popover and floating windows, e.g. on quit.
    pub fn close(&self) -> Result<(), PlatformError> {
        let i = &self.inner;
        i.popover.hide()?;
        if let Some(strip) = i.strip.take() {
            strip.hide()?;
        }
        if let Some(pill) = i.pill.take() {
            pill.hide()?;
        }
        Ok(())
    }

    /// Renders the icon and every visible mini-mode window, for screenshots.
    pub fn snapshot(&self) -> Vec<(&'static str, SharedPixelBuffer<Rgba8Pixel>)> {
        let i = &self.inner;
        let mut shots = Vec::new();
        if let Some(icon) = i.icon.borrow().as_ref().and_then(|s| s.render().to_rgba8()) {
            shots.push(("icon", icon));
        }
        let mut add = |name, window: &slint::Window| {
            if window.is_visible()
                && let Ok(pixels) = window.take_snapshot()
            {
                shots.push((name, pixels));
            }
        };
        add("popover", i.popover.window());
        if let Some(w) = &*i.strip.borrow() {
            add("strip", w.window());
        }
        if let Some(w) = &*i.pill.borrow() {
            add("pill", w.window());
        }
        shots
    }
}

struct Inner {
    client: RefCell<Client>,
    settings: RefCell<MiniModeSettings>,
    snapshot: RefCell<Snapshot>,
    local: RefCell<Local>,
    /// What the icon shows now; redrawn only when this changes.
    icon: RefCell<Option<IconSpec>>,
    on_open_main: Box<dyn Fn()>,
    on_open_settings: RefCell<Option<Box<dyn Fn()>>>,
    on_changed: RefCell<Option<OnChanged>>,
    tray: HaulTray,
    popover: TrayPopover,
    popover_shown: crate::timing::FirstFrame,
    strip: RefCell<Option<MiniStrip>>,
    pill: RefCell<Option<MiniPill>>,
    /// The main window, for Settings' mini-mode page in it.
    settings_ui: RefCell<Option<slint::Weak<AppWindow>>>,
    /// Shared by every surface so a snapshot updates them all.
    items: Rc<VecModel<MiniItem>>,
    until_rows: RefCell<ModelRc<ModelRc<i32>>>,
    dismissed_at: Cell<Option<Instant>>,
    refreshed_at: Cell<Instant>,
}

impl Inner {
    fn poll(&self) {
        // The panel's light or dark switched under the icon.
        if self.icon.borrow().as_ref().is_some_and(|s| s.light != self.tray.get_light_panel()) {
            self.refresh();
            return;
        }
        if !self.client.borrow().has_changed() {
            return;
        }
        if !self.shows_numbers() && self.refreshed_at.get().elapsed() < ICON_ONLY_POLL {
            return;
        }
        let snapshot = self.client.borrow_mut().latest();
        *self.snapshot.borrow_mut() = snapshot;
        self.refresh();
    }

    /// Whether a window with live numbers is open, beyond the icon itself.
    fn shows_numbers(&self) -> bool {
        self.popover.window().is_visible()
            || self.strip.borrow().is_some()
            || self.pill.borrow().is_some()
            || self
                .settings_ui
                .borrow()
                .as_ref()
                .and_then(slint::Weak::upgrade)
                .is_some_and(|ui| ui.window().is_visible() && ui.global::<SettingsUi<'_>>().get_open())
    }

    /// Pushes the current snapshot to every surface.
    fn refresh(&self) {
        self.refreshed_at.set(Instant::now());
        let view = view::build(
            &self.snapshot.borrow(),
            &self.settings.borrow(),
            &self.local.borrow(),
            &crate::clock::now(),
        );
        sync(&self.items, view.items);
        self.popover.set_totals(view.totals.clone());
        if let Some(strip) = &*self.strip.borrow() {
            strip.set_totals(view.totals.clone());
        }
        if let Some(pill) = &*self.pill.borrow() {
            pill.set_totals(view.totals.clone());
        }
        if let Some(ui) = self.settings_ui.borrow().as_ref().and_then(slint::Weak::upgrade) {
            ui.global::<SettingsUi<'_>>().set_totals(view.totals.clone());
        }
        self.update_icon(view.total, &view.totals);
    }

    fn update_icon(&self, total: Rate, totals: &MiniTotals) {
        let settings = self.settings.borrow();
        let shows_speed = matches!(settings.icon, IconStyle::Speed | IconStyle::LanesAndSpeed);
        let speed = if totals.paused { tr!("paused") } else { view::rate(total) };
        let bars = self.items.iter().take(3).map(|i| (quantize(i.fraction), i.lane)).collect();
        let spec = IconSpec {
            style: settings.icon,
            colour: settings.lane_colours,
            bars,
            digits: (!SPEED_IN_TITLE && total.0 > 0).then(|| icon_digits(total)),
            paused: totals.paused,
            light: self.tray.get_light_panel(),
        };
        if self.icon.borrow().as_ref() != Some(&spec) {
            if !crate::out_of_sight() {
                self.tray.set_picture(spec.render());
            }
            *self.icon.borrow_mut() = Some(spec);
        }
        let eta = if totals.eta.is_empty() { String::new() } else { format!(" · {}", totals.eta) };
        self.tray.set_hover_text(format!("Haul · {} · {}{eta}", totals.speed, totals.label).into());
        let title = if SPEED_IN_TITLE && shows_speed {
            speed
        } else if SPEED_IN_TITLE {
            String::new()
        } else {
            "Haul".into()
        };
        self.tray.set_label(title.into());
        self.tray.set_paused(totals.paused);
    }

    fn apply_settings(self: &Rc<Self>) -> Result<(), PlatformError> {
        let settings = self.settings.borrow().clone();
        let prefs = settings.to_prefs();
        *self.until_rows.borrow_mut() = view::until_rows(&settings.until);
        let menu = !(SPEED_IN_TITLE && settings.click == ClickAction::Popover);
        self.tray.set_menu_enabled(menu);
        self.tray.set_click_opens_main(settings.click == ClickAction::MainWindow);
        self.popover.set_show_quit(!menu);
        self.popover.set_prefs(prefs.clone());
        self.popover.set_until_rows(self.until_rows.borrow().clone());
        if let Some(ui) = self.settings_ui.borrow().as_ref().and_then(slint::Weak::upgrade) {
            let panel = ui.global::<SettingsUi<'_>>();
            panel.set_prefs(prefs);
            panel.set_until_rows(self.until_rows.borrow().clone());
        }
        self.apply_floating(settings.floating)?;
        if let Some(f) = &*self.on_changed.borrow() {
            f(&settings);
        }
        self.refresh();
        Ok(())
    }

    fn apply_floating(self: &Rc<Self>, floating: Floating) -> Result<(), PlatformError> {
        if floating == Floating::Strip {
            if self.strip.borrow().is_none() {
                let strip = MiniStrip::new()?;
                crate::look::follow(&strip);
                strip.set_items(self.items.clone().into());
                place::at(&strip, Corner::TopRight);
                *self.strip.borrow_mut() = Some(strip);
            }
        } else if let Some(strip) = self.strip.take() {
            strip.hide()?;
        }
        if floating == Floating::Pill {
            if self.pill.borrow().is_none() {
                let pill = MiniPill::new()?;
                crate::look::follow(&pill);
                pill.set_items(self.items.clone().into());
                let weak = Rc::downgrade(self);
                pill.on_clicked(move || with(&weak, |i| i.toggle_popover()));
                place::at(&pill, Corner::BottomRight);
                *self.pill.borrow_mut() = Some(pill);
            }
        } else if let Some(pill) = self.pill.take() {
            pill.hide()?;
        }
        if let Some(strip) = &*self.strip.borrow() {
            crate::show(strip)?;
        }
        if let Some(pill) = &*self.pill.borrow() {
            crate::show(pill)?;
        }
        Ok(())
    }

    fn wire_tray(self: &Rc<Self>) {
        let t = &self.tray;
        let weak = Rc::downgrade(self);
        t.on_icon_clicked(move || {
            with(&weak, |i| match i.settings.borrow().click {
                ClickAction::Popover => i.toggle_popover(),
                ClickAction::MainWindow => {
                    (i.on_open_main)();
                    Ok(())
                }
            });
        });
        let weak = Rc::downgrade(self);
        t.on_open_popover(move || with(&weak, |i| i.show_popover()));
        let weak = Rc::downgrade(self);
        t.on_open_main(move || with(&weak, |i| i.open_main()));
        let weak = Rc::downgrade(self);
        t.on_pause_all(move || with(&weak, |i| i.pause_all()));
        let weak = Rc::downgrade(self);
        t.on_resume_all(move || with(&weak, |i| i.resume_all()));
        let weak = Rc::downgrade(self);
        t.on_open_settings(move || {
            with(&weak, |i| {
                if let Some(f) = &*i.on_open_settings.borrow() {
                    f();
                }
            });
        });
        t.on_quit(|| {
            let _ = slint::quit_event_loop();
        });
    }

    fn wire_popover(self: &Rc<Self>) {
        let p = &self.popover;
        p.set_items(self.items.clone().into());
        self.wire_actions(p);
        let weak = Rc::downgrade(self);
        p.on_dismiss(move || with(&weak, |i| i.dismiss()));
        p.on_quit(|| {
            let _ = slint::quit_event_loop();
        });
        let weak = Rc::downgrade(self);
        place::on_focus_lost(p.window(), move || with(&weak, |i| i.dismiss()));
    }

    /// The popover's buttons; the settings preview shares them.
    fn wire_actions<C: PopoverActions>(self: &Rc<Self>, c: &C) {
        let weak = Rc::downgrade(self);
        c.pause_all(Box::new(move || with(&weak, |i| i.pause_all())));
        let weak = Rc::downgrade(self);
        c.resume_all(Box::new(move || with(&weak, |i| i.resume_all())));
        let weak = Rc::downgrade(self);
        c.pause_until(Box::new(move |n| with(&weak, |i| i.pause_until(n))));
        let weak = Rc::downgrade(self);
        c.set_limit(Box::new(move |n| with(&weak, |i| i.set_limit(n))));
        let weak = Rc::downgrade(self);
        c.toggle_sleep(Box::new(move || with(&weak, |i| i.toggle_sleep())));
        let weak = Rc::downgrade(self);
        c.open_main(Box::new(move || with(&weak, |i| i.open_main())));
        let weak = Rc::downgrade(self);
        c.finish_by(Box::new(move |d, h, m| with(&weak, |i| i.finish_by(d, h, m))));
        let weak = Rc::downgrade(self);
        c.clear_finish(Box::new(move || with(&weak, |i| i.send(Command::FinishBy(None)))));
    }

    fn attach_settings(self: &Rc<Self>, ui: &AppWindow) {
        let panel = ui.global::<SettingsUi<'_>>();
        panel.set_items(self.items.clone().into());
        panel.set_prefs(self.settings.borrow().to_prefs());
        panel.set_until_rows(self.until_rows.borrow().clone());
        self.wire_actions(&panel);
        let weak = Rc::downgrade(self);
        panel.on_mini_changed(move |prefs| {
            with(&weak, |i| {
                *i.settings.borrow_mut() = MiniModeSettings::from_prefs(&prefs);
                i.apply_settings()
            });
        });
        *self.settings_ui.borrow_mut() = Some(ui.as_weak());
        self.refresh();
    }

    fn toggle_popover(&self) -> Result<(), PlatformError> {
        if self.popover.window().is_visible() {
            return self.popover.hide();
        }
        if self.dismissed_at.get().is_some_and(|t| t.elapsed() < REOPEN_GUARD) {
            return Ok(());
        }
        self.show_popover()
    }

    fn show_popover(&self) -> Result<(), PlatformError> {
        self.popover_shown.start();
        // The icon-only pace may have left it up to a second behind.
        let latest = self.client.borrow_mut().latest();
        *self.snapshot.borrow_mut() = latest;
        self.refresh();
        crate::show(&self.popover)?;
        place::at(&self.popover, if SPEED_IN_TITLE { Corner::TopRight } else { Corner::BottomRight });
        Ok(())
    }

    fn dismiss(&self) -> Result<(), PlatformError> {
        if self.popover.window().is_visible() {
            self.dismissed_at.set(Some(Instant::now()));
        }
        self.popover.hide()
    }

    fn open_main(&self) -> Result<(), PlatformError> {
        self.popover.hide()?;
        (self.on_open_main)();
        Ok(())
    }

    fn pause_all(&self) {
        self.send(Command::PauseAll);
    }

    fn resume_all(&self) {
        self.local.borrow_mut().until = None;
        self.send(Command::ResumeAll);
    }

    /// Clicking the active chip again resumes.
    fn pause_until(&self, index: i32) {
        let Some(&chip) = usize::try_from(index).ok().and_then(|i| PauseUntil::ALL.get(i)) else {
            return;
        };
        let current = self.snapshot.borrow().totals.paused_until;
        if current.is_some() && self.local.borrow().until.is_some_and(|(c, _)| c == chip) {
            self.resume_all();
            return;
        }
        let Some(until) = chip.resolve(&crate::clock::now()) else { return };
        self.local.borrow_mut().until = Some((chip, until));
        self.send(Command::PauseUntil(until));
    }

    fn finish_by(&self, day: i32, hour: i32, minute: i32) {
        let part = |n: i32| u32::try_from(n).ok();
        let (Some(day), Some(hour), Some(minute)) = (part(day), part(hour), part(minute)) else { return };
        if let Some(at) = crate::clock::at(&crate::clock::now(), day, hour, minute) {
            self.send(Command::FinishBy(Some(at)));
        }
    }

    fn set_limit(&self, index: i32) {
        let Some(&preset) = usize::try_from(index).ok().and_then(|i| LimitPreset::ALL.get(i)) else {
            return;
        };
        let limit = match preset {
            LimitPreset::Off => None,
            LimitPreset::HalfLink => match view::half_link(self.snapshot.borrow().totals.link_capacity) {
                Some(half) => Some(half),
                None => return,
            },
            LimitPreset::Fixed(rate) => Some(rate),
        };
        self.send(Command::SetLimit(limit));
    }

    fn toggle_sleep(&self) {
        let on = self.snapshot.borrow().totals.sleep_when_done;
        self.send(Command::SleepWhenDone(!on));
    }

    fn send(&self, command: Command) {
        // A closed host stops sending snapshots too; the surfaces simply stop moving.
        let _ = self.client.borrow().send(command);
    }
}

/// The callbacks the popover and the settings preview have in common.
trait PopoverActions {
    fn pause_all(&self, f: Box<dyn Fn()>);
    fn resume_all(&self, f: Box<dyn Fn()>);
    fn pause_until(&self, f: Box<dyn Fn(i32)>);
    fn set_limit(&self, f: Box<dyn Fn(i32)>);
    fn toggle_sleep(&self, f: Box<dyn Fn()>);
    fn open_main(&self, f: Box<dyn Fn()>);
    fn finish_by(&self, f: Box<dyn Fn(i32, i32, i32)>);
    fn clear_finish(&self, f: Box<dyn Fn()>);
}

macro_rules! popover_actions {
    ($t:ty, $on_set_limit:ident) => {
        impl PopoverActions for $t {
            fn pause_all(&self, f: Box<dyn Fn()>) {
                self.on_pause_all(move || f());
            }
            fn resume_all(&self, f: Box<dyn Fn()>) {
                self.on_resume_all(move || f());
            }
            fn pause_until(&self, f: Box<dyn Fn(i32)>) {
                self.on_pause_until(move |i| f(i));
            }
            fn set_limit(&self, f: Box<dyn Fn(i32)>) {
                self.$on_set_limit(move |i| f(i));
            }
            fn toggle_sleep(&self, f: Box<dyn Fn()>) {
                self.on_toggle_sleep(move || f());
            }
            fn open_main(&self, f: Box<dyn Fn()>) {
                self.on_open_main(move || f());
            }
            fn finish_by(&self, f: Box<dyn Fn(i32, i32, i32)>) {
                self.on_finish_by(move |d, h, m| f(d, h, m));
            }
            fn clear_finish(&self, f: Box<dyn Fn()>) {
                self.on_clear_finish(move || f());
            }
        }
    };
}

popover_actions!(TrayPopover, on_set_limit);
popover_actions!(SettingsUi<'_>, on_set_preview_limit);

/// Runs `f` if the tray is still alive.
fn with<R: Outcome>(weak: &Weak<Inner>, f: impl FnOnce(&Rc<Inner>) -> R) {
    if let Some(inner) = weak.upgrade() {
        f(&inner).report();
    }
}

/// Callbacks have no caller to hand an error to, so failures end up in the log.
trait Outcome {
    fn report(self);
}

impl Outcome for () {
    fn report(self) {}
}

impl Outcome for Result<(), PlatformError> {
    fn report(self) {
        if let Err(e) = self {
            tracing::warn!(error = %e, "mini-mode window");
        }
    }
}

/// Updates rows in place so repeaters keep their items.
fn sync<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    if model.row_count() != rows.len() {
        model.set_vec(rows);
        return;
    }
    for (i, row) in rows.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&row) {
            model.set_row_data(i, row);
        }
    }
}

#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0–255")]
fn quantize(fraction: f32) -> u8 {
    // Coarse steps: the icon is redrawn and resent to the panel only when a bar visibly moves.
    let step = (fraction.clamp(0.0, 1.0) * ICON_LEVELS).round();
    (step / ICON_LEVELS * 255.0).round() as u8
}

/// The speed as the icon draws it: whole MB/s, or tenths below one.
fn icon_digits(total: Rate) -> String {
    let tenths = total.0 / 100_000;
    if tenths >= 10 {
        ((total.0 + 500_000) / 1_000_000).min(999).to_string()
    } else {
        format!("0.{}", tenths.max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_digits_round() {
        assert_eq!(icon_digits(Rate(61_400_000)), "61");
        assert_eq!(icon_digits(Rate(61_600_000)), "62");
        assert_eq!(icon_digits(Rate(5_000_000_000)), "999");
        assert_eq!(icon_digits(Rate(420_000)), "0.4");
        assert_eq!(icon_digits(Rate(1)), "0.1");
    }
}
