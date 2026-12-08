//! The menu bar and Dock menu as data. The app describes them, with its translations; macOS builds
//! them with `AppKit` (`macos.rs`). The other platforms have no app-wide menu bar.

/// What a menu item asks the app to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(isize)]
pub enum MenuCommand {
    About = 1,
    Settings,
    CheckUpdates,
    Quit,
    AddDownload,
    OpenTorrent,
    PasteLinks,
    OpenDownloadFolder,
    Find,
    ShowLibrary,
    ShowNew,
    ShowSaving,
    ShowTools,
    ViewAsGrid,
    ViewAsList,
    ToggleInspector,
    /// The selected download: pause it or carry on.
    PauseOrResume,
    /// The selected download's file.
    Open,
    ShowInFinder,
    Remove,
    MoveUp,
    MoveDown,
    MoveToTop,
    MoveToBottom,
    PauseAll,
    ResumeAll,
    /// Brings the main window back, e.g. after it was closed to the menu bar.
    ShowMainWindow,
    Discord,
    Amazynk,
    ZoomIn,
    ZoomOut,
    ActualSize,
    Shortcuts,
}

impl MenuCommand {
    pub const ALL: [Self; 33] = [
        Self::About,
        Self::Settings,
        Self::CheckUpdates,
        Self::Quit,
        Self::AddDownload,
        Self::OpenTorrent,
        Self::PasteLinks,
        Self::OpenDownloadFolder,
        Self::Find,
        Self::ShowLibrary,
        Self::ShowNew,
        Self::ShowSaving,
        Self::ShowTools,
        Self::ViewAsGrid,
        Self::ViewAsList,
        Self::ToggleInspector,
        Self::PauseOrResume,
        Self::Open,
        Self::ShowInFinder,
        Self::Remove,
        Self::MoveUp,
        Self::MoveDown,
        Self::MoveToTop,
        Self::MoveToBottom,
        Self::PauseAll,
        Self::ResumeAll,
        Self::ShowMainWindow,
        Self::Discord,
        Self::Amazynk,
        Self::ZoomIn,
        Self::ZoomOut,
        Self::ActualSize,
        Self::Shortcuts,
    ];

    /// The command a menu item's tag stands for.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn from_tag(tag: isize) -> Option<Self> {
        Self::ALL.into_iter().find(|c| *c as isize == tag)
    }
}

/// A menu item's key equivalent: `key` with the modifiers that are on. Empty `key` for none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[expect(clippy::struct_excessive_bools, reason = "one for each modifier key")]
pub struct Shortcut {
    /// A character ("n", ",", " ") or one of [`Shortcut::UP`] and the like; lowercase letters,
    /// with `shift` for capitals.
    pub key: &'static str,
    pub command: bool,
    pub shift: bool,
    pub option: bool,
    pub control: bool,
}

impl Shortcut {
    pub const NONE: Self = Self { key: "", command: false, shift: false, option: false, control: false };
    pub const UP: &'static str = "\u{f700}";
    pub const DOWN: &'static str = "\u{f701}";
    pub const HOME: &'static str = "\u{f729}";
    pub const END: &'static str = "\u{f72b}";
    pub const BACKSPACE: &'static str = "\u{8}";
    pub const SPACE: &'static str = " ";

    /// ⌘ and `key`.
    pub const fn cmd(key: &'static str) -> Self {
        Self { key, command: true, ..Self::NONE }
    }

    /// `key` alone, e.g. Space.
    pub const fn key(key: &'static str) -> Self {
        Self { key, ..Self::NONE }
    }

    #[must_use]
    pub const fn and_shift(self) -> Self {
        Self { shift: true, ..self }
    }

    #[must_use]
    pub const fn and_option(self) -> Self {
        Self { option: true, ..self }
    }

    #[must_use]
    pub const fn and_control(self) -> Self {
        Self { control: true, ..self }
    }

    pub const fn is_none(&self) -> bool {
        self.key.is_empty()
    }
}

/// `AppKit`'s own actions, which go to whichever window or app should handle them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standard {
    Hide,
    HideOthers,
    ShowAll,
    CloseWindow,
    Minimize,
    Zoom,
    BringAllToFront,
    /// `AppKit` names it "Enter Full Screen" or "Exit Full Screen" as the window is.
    ToggleFullScreen,
}

/// Text editing in the window in front. Typed, the keys go to the window as they always did; chosen
/// from the menu, the window gets the same keys, so text fields and the list handle both alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edit {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
}

impl Edit {
    pub const fn shortcut(self) -> Shortcut {
        match self {
            Self::Undo => Shortcut::cmd("z"),
            Self::Redo => Shortcut::cmd("z").and_shift(),
            Self::Cut => Shortcut::cmd("x"),
            Self::Copy => Shortcut::cmd("c"),
            Self::Paste => Shortcut::cmd("v"),
            Self::SelectAll => Shortcut::cmd("a"),
        }
    }
}

/// One line of a menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuEntry {
    Command {
        title: String,
        command: MenuCommand,
        shortcut: Shortcut,
        /// Typed, the shortcut goes to the window in front instead, where it can mean something
        /// else (⌘⌫ in a text field). Chosen from the menu, it runs the command.
        to_window: bool,
    },
    Standard {
        title: String,
        action: Standard,
        shortcut: Shortcut,
    },
    Edit {
        title: String,
        edit: Edit,
    },
    /// The system's Services submenu.
    Services {
        title: String,
    },
    Separator,
}

impl MenuEntry {
    pub fn command(title: impl Into<String>, command: MenuCommand, shortcut: Shortcut) -> Self {
        Self::Command { title: title.into(), command, shortcut, to_window: false }
    }

    /// The shortcut, typed, goes to the window in front (see [`MenuEntry::Command`]).
    #[must_use]
    pub fn typed_to_window(self) -> Self {
        match self {
            Self::Command { title, command, shortcut, .. } => {
                Self::Command { title, command, shortcut, to_window: true }
            }
            other => other,
        }
    }

    pub fn standard(title: impl Into<String>, action: Standard, shortcut: Shortcut) -> Self {
        Self::Standard { title: title.into(), action, shortcut }
    }

    pub fn edit(title: impl Into<String>, edit: Edit) -> Self {
        Self::Edit { title: title.into(), edit }
    }

    pub fn services(title: impl Into<String>) -> Self {
        Self::Services { title: title.into() }
    }

    pub const fn shortcut(&self) -> Shortcut {
        match self {
            Self::Command { shortcut, .. } | Self::Standard { shortcut, .. } => *shortcut,
            Self::Edit { edit, .. } => edit.shortcut(),
            Self::Services { .. } | Self::Separator => Shortcut::NONE,
        }
    }
}

/// What `AppKit` should know a menu as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuRole {
    Plain,
    /// Lists the open windows.
    Window,
    /// Gets the system's help search field.
    Help,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Menu {
    pub title: String,
    pub role: MenuRole,
    pub entries: Vec<MenuEntry>,
}

/// The menu bar, the app's own menu first, and the Dock icon's menu.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MenuBar {
    pub menus: Vec<Menu>,
    pub dock: Vec<MenuEntry>,
}

impl MenuBar {
    /// Shortcuts more than one item of the menu bar has.
    pub fn clashes(&self) -> Vec<Shortcut> {
        let mut seen: Vec<Shortcut> = Vec::new();
        let mut twice = Vec::new();
        for shortcut in self.menus.iter().flat_map(|m| &m.entries).map(MenuEntry::shortcut) {
            if shortcut.is_none() {
                continue;
            }
            if seen.contains(&shortcut) {
                twice.push(shortcut);
            } else {
                seen.push(shortcut);
            }
        }
        twice
    }

    /// Every command the menu bar and Dock menu can send.
    pub fn commands(&self) -> Vec<MenuCommand> {
        self.menus
            .iter()
            .flat_map(|m| &m.entries)
            .chain(&self.dock)
            .filter_map(|e| match e {
                MenuEntry::Command { command, .. } => Some(*command),
                _ => None,
            })
            .collect()
    }
}

/// How a command's item looks when its menu opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuState {
    pub enabled: bool,
    /// A tick beside it.
    pub checked: bool,
    /// A title for now, e.g. "Resume" for "Pause". Items whose title changes give it every time.
    pub title: Option<String>,
}

impl Default for MenuState {
    fn default() -> Self {
        Self { enabled: true, checked: false, title: None }
    }
}

impl MenuState {
    pub fn enabled(enabled: bool) -> Self {
        Self { enabled, ..Self::default() }
    }

    pub fn checked(checked: bool) -> Self {
        Self { checked, ..Self::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_name_every_command() {
        for command in MenuCommand::ALL {
            assert_eq!(MenuCommand::from_tag(command as isize), Some(command));
        }
        assert_eq!(MenuCommand::from_tag(0), None);
        assert_eq!(MenuCommand::from_tag(MenuCommand::ALL.len().cast_signed() + 1), None);
    }

    #[test]
    fn finds_shortcuts_used_twice() {
        let menu = |entries| Menu { title: String::new(), role: MenuRole::Plain, entries };
        let bar = MenuBar {
            menus: vec![
                menu(vec![
                    MenuEntry::command("Add", MenuCommand::AddDownload, Shortcut::cmd("n")),
                    MenuEntry::edit("Copy", Edit::Copy),
                    MenuEntry::Separator,
                ]),
                menu(vec![
                    MenuEntry::command("Other", MenuCommand::Find, Shortcut::cmd("c")),
                    MenuEntry::command("Redo", MenuCommand::Find, Shortcut::cmd("z").and_shift()),
                    MenuEntry::command("None", MenuCommand::Open, Shortcut::NONE),
                    MenuEntry::command("None", MenuCommand::Open, Shortcut::NONE),
                ]),
            ],
            dock: vec![MenuEntry::command("Add", MenuCommand::AddDownload, Shortcut::cmd("n"))],
        };
        assert_eq!(bar.clashes(), vec![Shortcut::cmd("c")]);
        assert_eq!(bar.commands().len(), 6);
    }

    #[test]
    fn typed_to_window_only_changes_commands() {
        let entry = MenuEntry::command("Remove", MenuCommand::Remove, Shortcut::cmd(Shortcut::BACKSPACE));
        assert!(matches!(entry.typed_to_window(), MenuEntry::Command { to_window: true, .. }));
        assert_eq!(MenuEntry::Separator.typed_to_window(), MenuEntry::Separator);
    }
}
