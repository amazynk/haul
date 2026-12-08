//! Window placement and focus, through winit where Slint has no API for it.
//!
//! Wayland ignores app-chosen positions, so there the compositor places our windows.

use std::time::Duration;

use slint::{
    ComponentHandle, PhysicalPosition,
    winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent},
};

#[derive(Debug, Clone, Copy)]
pub(super) enum Corner {
    /// Under a top menu bar (macOS, GNOME).
    TopRight,
    /// Above a bottom taskbar (Windows, KDE).
    BottomRight,
}

/// Room for the menu bar or taskbar, in logical pixels.
const TOP_BAR: f64 = if cfg!(target_os = "macos") { 32.0 } else { 28.0 };
const BOTTOM_BAR: f64 = 52.0;
const EDGE: f64 = 6.0;

/// Moves the window into `corner` of its monitor once it exists, and leaves its shadow to the
/// card it draws.
pub(super) fn at<C: ComponentHandle + 'static>(component: &C, corner: Corner) {
    if !try_place(component.window(), corner) {
        let weak = component.as_weak();
        // The winit window only appears once the event loop gets to it.
        slint::Timer::single_shot(Duration::from_millis(30), move || {
            if let Some(c) = weak.upgrade() {
                try_place(c.window(), corner);
            }
        });
    }
}

#[expect(clippy::cast_possible_truncation, reason = "screen coordinates")]
fn try_place(window: &slint::Window, corner: Corner) -> bool {
    let Some(Some(spot)) = window.with_winit_window(|w| {
        // These windows are a card on a clear background, and the card draws its own shadow.
        // macOS adds one of its own, traced from an earlier frame and never redrawn, which
        // shows as a second outline beside the card.
        #[cfg(target_os = "macos")]
        slint::winit_030::winit::platform::macos::WindowExtMacOS::set_has_shadow(w, false);
        let monitor = w.current_monitor().or_else(|| w.primary_monitor())?;
        let (origin, area, scale) = (monitor.position(), monitor.size(), monitor.scale_factor());
        let size = w.outer_size();
        let x = f64::from(origin.x) + f64::from(area.width) - f64::from(size.width) - EDGE * scale;
        let y = match corner {
            Corner::TopRight => f64::from(origin.y) + TOP_BAR * scale,
            Corner::BottomRight => {
                f64::from(origin.y) + f64::from(area.height) - f64::from(size.height) - BOTTOM_BAR * scale
            }
        };
        Some(PhysicalPosition::new(x as i32, y as i32))
    }) else {
        return false;
    };
    window.set_position(spot);
    true
}

/// Calls `f` when the window loses keyboard focus, e.g. a click elsewhere.
pub(super) fn on_focus_lost(window: &slint::Window, f: impl Fn() + Clone + 'static) {
    window.on_winit_window_event(move |_, event| {
        if matches!(event, WindowEvent::Focused(false)) {
            // Not from inside the window's own event dispatch.
            slint::Timer::single_shot(Duration::ZERO, f.clone());
        }
        EventResult::Propagate
    });
}
