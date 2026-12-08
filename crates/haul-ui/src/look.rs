//! Light or dark: every window's `Theme.mode` and native titlebar chrome follow one choice,
//! which can change while they're open.

use std::cell::{Cell, OnceCell, RefCell};

#[cfg(any(target_os = "macos", windows))]
use haul_native::WindowAppearance;
use haul_ui_markup::{main, tray};
#[cfg(any(target_os = "macos", windows))]
use raw_window_handle::HasWindowHandle as _;
use serde::{Deserialize, Serialize};
use slint::{
    ComponentHandle,
    winit_030::{WinitWindowAccessor, winit},
};

/// What Settings → Appearance offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeChoice {
    /// Follows the OS, dark when it doesn't say.
    #[default]
    System,
    Dark,
    Light,
}

impl ThemeChoice {
    pub(crate) const ALL: [Self; 3] = [Self::System, Self::Dark, Self::Light];

    #[cfg(target_os = "macos")]
    fn native(self) -> WindowAppearance {
        match self {
            Self::System => WindowAppearance::System,
            Self::Dark => WindowAppearance::Dark,
            Self::Light => WindowAppearance::Light,
        }
    }
}

type Apply = Box<dyn Fn(ThemeChoice) -> bool>;

thread_local! {
    static ACCESS: Cell<(bool, bool)> = const { Cell::new((false, false)) };
    static WATCH: OnceCell<mundy::Subscription> = const { OnceCell::new() };
    static CHOICE: Cell<ThemeChoice> = const { Cell::new(ThemeChoice::System) };
    static WINDOWS: RefCell<Vec<Apply>> = const { RefCell::new(Vec::new()) };
}

/// A window whose markup has a `Theme` global.
pub(crate) trait Themed: ComponentHandle + 'static {
    fn set_mode(&self, choice: ThemeChoice);
}

/// Applies the current choice to `window` now and on every later change, until it's dropped.
pub(crate) fn follow<W: Themed>(window: &W) {
    window.set_mode(CHOICE.get());
    let weak = window.as_weak();
    WINDOWS.with_borrow_mut(|w| {
        w.push(Box::new(move |choice| weak.upgrade().map(|w| w.set_mode(choice)).is_some()));
    });
}

/// The main window is Haul's only decorated window. Its controls and its title use the same palette.
pub(crate) fn bind_title_bar(ui: &main::AppWindow) {
    let weak = ui.as_weak();
    ui.on_title_bar_changed(move || {
        if let Some(ui) = weak.upgrade() {
            ui.window().with_winit_window(|native| apply_title_bar(&ui, native));
        }
    });
}

pub(crate) fn show_main(ui: &main::AppWindow) -> Result<(), slint::PlatformError> {
    crate::show(ui)?;
    if ui.window().with_winit_window(|native| apply_title_bar(ui, native)).is_none() {
        // show() before the event loop starts only queues the native window's creation.
        let weak = ui.as_weak();
        let _ = slint::spawn_local(async move {
            if let Some(ui) = weak.upgrade()
                && ui.window().is_visible()
                && let Ok(native) = ui.window().winit_window().await
            {
                apply_title_bar(&ui, &native);
            }
        });
    }
    Ok(())
}

fn apply_title_bar(ui: &main::AppWindow, native: &winit::window::Window) {
    // The native window exists on the main thread, as AppKit requires for observation.
    WATCH.with(|watch| {
        watch.get_or_init(|| {
            mundy::Preferences::subscribe(
                mundy::Interest::Contrast | mundy::Interest::ReducedMotion,
                |prefs| {
                    let access = (
                        prefs.reduced_motion == mundy::ReducedMotion::Reduce,
                        matches!(prefs.contrast, mundy::Contrast::More | mundy::Contrast::Custom),
                    );
                    let _ = slint::invoke_from_event_loop(move || apply_access(access));
                },
            )
        });
    });
    let palette = ui.global::<main::Theme>();
    #[cfg(any(target_os = "macos", windows))]
    let background = palette.get_header();
    #[cfg(target_os = "macos")]
    if let Ok(handle) = native.window_handle() {
        haul_native::install_link_drops(handle.as_raw());
        haul_native::set_title_bar_color(
            handle.as_raw(),
            [background.red(), background.green(), background.blue()],
        );
    }
    #[cfg(windows)]
    {
        use winit::platform::windows::{Color, WindowExtWindows as _};
        if let Ok(handle) = native.window_handle() {
            let appearance =
                if palette.get_dark() { WindowAppearance::Dark } else { WindowAppearance::Light };
            haul_native::sync_window_appearance(handle.as_raw(), appearance);
        }
        let text = palette.get_text();
        native.set_title_background_color(Some(Color::from_rgb(
            background.red(),
            background.green(),
            background.blue(),
        )));
        native.set_title_text_color(Color::from_rgb(text.red(), text.green(), text.blue()));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let theme = if palette.get_dark() { winit::window::Theme::Dark } else { winit::window::Theme::Light };
        native.set_theme(Some(theme));
    }
}

fn apply_access(access: (bool, bool)) {
    if ACCESS.replace(access) != access {
        WINDOWS.with_borrow_mut(|windows| windows.retain(|apply| apply(CHOICE.get())));
    }
}

pub(crate) fn set(choice: ThemeChoice) {
    CHOICE.set(choice);
    #[cfg(target_os = "macos")]
    haul_native::set_application_appearance(choice.native());
    WINDOWS.with_borrow_mut(|w| w.retain(|apply| apply(choice)));
}

macro_rules! themed {
    ($unit:ident: $($window:ident),+) => {$(
        impl Themed for $unit::$window {
            fn set_mode(&self, choice: ThemeChoice) {
                let theme = self.global::<$unit::Theme>();
                let (motion, contrast) = ACCESS.get();
                theme.set_reduce_motion(motion);
                theme.set_high_contrast(contrast);
                theme.set_mode(match choice {
                    ThemeChoice::System => $unit::ThemeMode::System,
                    ThemeChoice::Dark => $unit::ThemeMode::Dark,
                    ThemeChoice::Light => $unit::ThemeMode::Light,
                });
            }
        }
    )+};
}

themed!(main: AppWindow);
themed!(tray: TrayPopover, MiniStrip, MiniPill);

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use i_slint_core::{items::ColorScheme, window::WindowInner};

    use super::*;

    #[test]
    #[allow(clippy::unwrap_used, reason = "test windows")]
    fn accessibility_preferences_reach_existing_and_new_windows() {
        i_slint_backend_testing::init_no_event_loop();
        let window = main::AppWindow::new().unwrap();
        follow(&window);
        let theme = window.global::<main::Theme>();
        let normal_line = theme.get_line();
        apply_access((true, true));
        assert!(theme.get_reduce_motion() && theme.get_high_contrast());
        assert_ne!(theme.get_line(), normal_line);
        let tray = tray::MiniPill::new().unwrap();
        follow(&tray);
        let pill = tray.global::<tray::Theme>();
        assert!(pill.get_reduce_motion() && pill.get_high_contrast());
        apply_access((false, false));
        assert!(!pill.get_reduce_motion() && !theme.get_high_contrast());
        assert_eq!(theme.get_line(), normal_line);
    }

    #[test]
    #[allow(clippy::unwrap_used, reason = "test window")]
    fn title_bar_follows_both_the_selected_palette_and_desktop_changes() {
        i_slint_backend_testing::init_no_event_loop();
        let (client, _host) = haul_ipc::channel();
        let app = crate::App::with_prefs_file(client, None).unwrap();
        let ui = app.main_window().ui();
        let desktop = WindowInner::from_pub(ui.window()).context();
        let updates = Rc::new(RefCell::new(Vec::new()));
        let log = Rc::clone(&updates);
        let weak = ui.as_weak();
        ui.on_title_bar_changed(move || {
            let ui = weak.upgrade().unwrap();
            log.borrow_mut().push(ui.global::<main::Theme>().get_header());
        });
        ui.show().unwrap();
        desktop.set_color_scheme(ColorScheme::Light);
        slint::platform::update_timers_and_animations();
        let light = ui.global::<main::Theme>().get_header();
        updates.borrow_mut().clear();

        app.set_look(ThemeChoice::Dark, None);
        slint::platform::update_timers_and_animations();
        let dark = ui.global::<main::Theme>().get_header();
        assert_ne!(dark, light);
        // The desktop can replace its decoration even when Haul still wants the same colour.
        for scheme in [ColorScheme::Dark, ColorScheme::Light] {
            desktop.set_color_scheme(scheme);
            slint::platform::update_timers_and_animations();
        }
        app.set_look(ThemeChoice::System, None);
        slint::platform::update_timers_and_animations();
        assert_eq!(*updates.borrow(), [dark, dark, dark, light]);
    }
}
