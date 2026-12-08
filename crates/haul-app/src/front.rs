//! What a bare `haul` (no links, no command, no `--headless` or `--background`) opens: the
//! window, or a summary on the command line.
//!
//! 1. `--gui` or `--cli` decides.
//! 2. Without a display (Linux and the BSDs: neither `DISPLAY` nor `WAYLAND_DISPLAY`), the
//!    command line: there's nowhere to draw a window.
//! 3. Typed in a terminal (standard input and output both are one), the command line.
//! 4. Otherwise (the applications menu, a desktop file, a double-click), the window.

use std::{ffi::OsString, io::IsTerminal};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Front {
    Window,
    Cli,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Platform {
    /// Always has a desktop to draw on.
    Windows,
    MacOs,
    /// Linux and the BSDs: a desktop only with an X11 or Wayland display.
    Unix,
}

impl Platform {
    pub(crate) const CURRENT: Self = if cfg!(windows) {
        Self::Windows
    } else if cfg!(target_os = "macos") {
        Self::MacOs
    } else {
        Self::Unix
    };
}

/// What `haul` was started in, passed in so the choice can be tested.
pub(crate) struct Surroundings {
    pub(crate) platform: Platform,
    pub(crate) var: fn(&str) -> Option<OsString>,
    pub(crate) stdin_tty: bool,
    pub(crate) stdout_tty: bool,
}

impl Surroundings {
    pub(crate) fn current() -> Self {
        Self {
            platform: Platform::CURRENT,
            var: |name| std::env::var_os(name),
            stdin_tty: std::io::stdin().is_terminal(),
            stdout_tty: std::io::stdout().is_terminal(),
        }
    }

    fn has_display(&self) -> bool {
        match self.platform {
            Platform::Windows | Platform::MacOs => true,
            Platform::Unix => ["DISPLAY", "WAYLAND_DISPLAY"]
                .iter()
                .any(|name| (self.var)(name).is_some_and(|v| !v.is_empty())),
        }
    }
}

/// The window or the command line, for `--gui` and `--cli` as given (at most one is set).
pub(crate) fn choose(gui: bool, cli: bool, around: &Surroundings) -> Front {
    if gui {
        return Front::Window;
    }
    if cli || !around.has_display() || (around.stdin_tty && around.stdout_tty) {
        return Front::Cli;
    }
    Front::Window
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &str) -> Option<OsString> {
        None
    }

    fn x11(name: &str) -> Option<OsString> {
        (name == "DISPLAY").then(|| ":0".into())
    }

    fn wayland(name: &str) -> Option<OsString> {
        (name == "WAYLAND_DISPLAY").then(|| "wayland-0".into())
    }

    #[expect(clippy::unnecessary_wraps, reason = "the same type as the other lookups")]
    fn empty(_: &str) -> Option<OsString> {
        Some(OsString::new())
    }

    fn around(platform: Platform, var: fn(&str) -> Option<OsString>, tty: (bool, bool)) -> Surroundings {
        Surroundings { platform, var, stdin_tty: tty.0, stdout_tty: tty.1 }
    }

    #[test]
    fn from_a_menu_the_window() {
        for var in [x11, wayland] {
            assert_eq!(choose(false, false, &around(Platform::Unix, var, (false, false))), Front::Window);
        }
        assert_eq!(choose(false, false, &around(Platform::Windows, none, (false, false))), Front::Window);
        assert_eq!(choose(false, false, &around(Platform::MacOs, none, (false, false))), Front::Window);
    }

    #[test]
    fn in_a_terminal_the_command_line() {
        for platform in [Platform::Unix, Platform::Windows, Platform::MacOs] {
            assert_eq!(choose(false, false, &around(platform, x11, (true, true))), Front::Cli);
        }
    }

    /// Piped in or out, it's a script or a launcher, not someone at a prompt.
    #[test]
    fn half_a_terminal_isnt_one() {
        assert_eq!(choose(false, false, &around(Platform::Unix, x11, (true, false))), Front::Window);
        assert_eq!(choose(false, false, &around(Platform::Unix, x11, (false, true))), Front::Window);
    }

    #[test]
    fn without_a_display_the_command_line() {
        for var in [none, empty] {
            assert_eq!(choose(false, false, &around(Platform::Unix, var, (false, false))), Front::Cli);
        }
    }

    /// Windows and macOS always have a desktop, whatever the variables say.
    #[test]
    fn display_variables_only_count_on_unix() {
        assert_eq!(choose(false, false, &around(Platform::Windows, empty, (false, false))), Front::Window);
        assert_eq!(choose(false, false, &around(Platform::MacOs, empty, (false, false))), Front::Window);
    }

    #[test]
    fn the_flags_win() {
        for var in [none, x11] {
            for tty in [(false, false), (true, true)] {
                assert_eq!(choose(true, false, &around(Platform::Unix, var, tty)), Front::Window);
                assert_eq!(choose(false, true, &around(Platform::Unix, var, tty)), Front::Cli);
            }
        }
    }
}
