//! The macOS menu bar and Dock menu, in the shown language. `haul-native` builds them with
//! `AppKit`; the app runs their commands (`app.rs`) and says how their items look
//! (`MainWindow::menu_state`). Shortcuts the window already has keep doing what they did: the
//! menus list them, and the ones that mean something else in a text field (⌘⌫, Space, ⌥↑) go to
//! the window when typed.

use haul_native::{Edit, Menu, MenuBar, MenuCommand as C, MenuEntry as E, MenuRole, Shortcut as K, Standard};

use crate::i18n::{tr, trc};

/// Haul's menus; `updates` adds "Check for Updates…" and `discord` the community link.
pub(crate) fn bar(updates: bool, discord: bool) -> MenuBar {
    let menu = |title: String, role, entries| Menu { title, role, entries };
    MenuBar {
        menus: vec![
            menu("Haul".into(), MenuRole::Plain, app(updates)),
            menu(trc!("menu bar", "File"), MenuRole::Plain, file()),
            menu(trc!("menu bar", "Edit"), MenuRole::Plain, edit()),
            menu(trc!("menu bar", "View"), MenuRole::Plain, view()),
            menu(tr!("Downloads"), MenuRole::Plain, downloads()),
            menu(tr!("Window"), MenuRole::Window, window()),
            menu(tr!("Help"), MenuRole::Help, help(discord)),
        ],
        dock: vec![
            E::command(tr!("Open Haul"), C::ShowMainWindow, K::NONE),
            E::Separator,
            E::command(tr!("Add Download…"), C::AddDownload, K::NONE),
            E::command(tr!("Add Links from Clipboard"), C::PasteLinks, K::NONE),
            E::Separator,
            E::command(tr!("Pause All"), C::PauseAll, K::NONE),
            E::command(tr!("Resume All"), C::ResumeAll, K::NONE),
        ],
    }
}

fn app(updates: bool) -> Vec<E> {
    let mut entries = vec![E::command(tr!("About Haul"), C::About, K::NONE)];
    if updates {
        entries.push(E::command(tr!("Check for Updates…"), C::CheckUpdates, K::NONE));
    }
    entries.extend([
        E::Separator,
        E::command(tr!("Settings…"), C::Settings, K::cmd(",")),
        E::Separator,
        E::services(tr!("Services")),
        E::Separator,
        E::standard(tr!("Hide Haul"), Standard::Hide, K::cmd("h")),
        E::standard(tr!("Hide Others"), Standard::HideOthers, K::cmd("h").and_option()),
        E::standard(tr!("Show All"), Standard::ShowAll, K::NONE),
        E::Separator,
        E::command(tr!("Quit Haul"), C::Quit, K::cmd("q")),
    ]);
    entries
}

fn file() -> Vec<E> {
    vec![
        E::command(tr!("Add Download…"), C::AddDownload, K::cmd("n")),
        E::command(tr!("Open Torrent File…"), C::OpenTorrent, K::cmd("o")),
        E::command(tr!("Add Links from Clipboard"), C::PasteLinks, K::cmd("v").and_shift()),
        E::Separator,
        E::command(tr!("Open Downloads Folder"), C::OpenDownloadFolder, K::cmd("l").and_option()),
        E::Separator,
        E::standard(tr!("Close Window"), Standard::CloseWindow, K::cmd("w")),
    ]
}

fn edit() -> Vec<E> {
    vec![
        E::edit(tr!("Undo"), Edit::Undo),
        E::edit(tr!("Redo"), Edit::Redo),
        E::Separator,
        E::edit(tr!("Cut"), Edit::Cut),
        E::edit(tr!("Copy"), Edit::Copy),
        E::edit(tr!("Paste"), Edit::Paste),
        E::edit(tr!("Select All"), Edit::SelectAll),
        E::Separator,
        E::command(tr!("Find"), C::Find, K::cmd("f")),
    ]
}

fn view() -> Vec<E> {
    vec![
        E::command(tr!("Library"), C::ShowLibrary, K::cmd("1")),
        E::command(tr!("New"), C::ShowNew, K::cmd("2")),
        E::command(tr!("Saving"), C::ShowSaving, K::cmd("3")),
        E::command(tr!("Tools"), C::ShowTools, K::cmd("4")),
        E::Separator,
        E::command(tr!("as Grid"), C::ViewAsGrid, K::NONE),
        E::command(tr!("as List"), C::ViewAsList, K::NONE),
        E::Separator,
        E::command(tr!("Show Details"), C::ToggleInspector, K::cmd("i")),
        E::Separator,
        E::command(tr!("Zoom In"), C::ZoomIn, K::cmd("+")),
        E::command(tr!("Zoom Out"), C::ZoomOut, K::cmd("-")),
        E::command(tr!("Actual Size"), C::ActualSize, K::cmd("0")),
        E::Separator,
        E::standard(tr!("Enter Full Screen"), Standard::ToggleFullScreen, K::cmd("f").and_control()),
    ]
}

fn downloads() -> Vec<E> {
    vec![
        E::command(tr!("Pause"), C::PauseOrResume, K::key(K::SPACE)).typed_to_window(),
        E::command(tr!("Open"), C::Open, K::NONE),
        E::command(tr!("Show in Finder"), C::ShowInFinder, K::NONE),
        E::Separator,
        E::command(tr!("Move Up"), C::MoveUp, K::key(K::UP).and_option()).typed_to_window(),
        E::command(tr!("Move Down"), C::MoveDown, K::key(K::DOWN).and_option()).typed_to_window(),
        E::command(tr!("Move to Top"), C::MoveToTop, K::key(K::HOME).and_option()).typed_to_window(),
        E::command(tr!("Move to Bottom"), C::MoveToBottom, K::key(K::END).and_option()).typed_to_window(),
        E::Separator,
        E::command(tr!("Remove"), C::Remove, K::cmd(K::BACKSPACE)).typed_to_window(),
        E::Separator,
        E::command(tr!("Pause All"), C::PauseAll, K::NONE),
        E::command(tr!("Resume All"), C::ResumeAll, K::NONE),
    ]
}

fn window() -> Vec<E> {
    vec![
        E::standard(tr!("Minimize"), Standard::Minimize, K::cmd("m")),
        E::standard(tr!("Zoom"), Standard::Zoom, K::NONE),
        E::Separator,
        E::command("Haul", C::ShowMainWindow, K::cmd("0").and_shift()),
        E::Separator,
        E::standard(tr!("Bring All to Front"), Standard::BringAllToFront, K::NONE),
    ]
}

fn help(discord: bool) -> Vec<E> {
    let mut entries = vec![E::command(tr!("Keyboard Shortcuts"), C::Shortcuts, K::cmd("/")), E::Separator];
    if discord {
        entries.push(E::command(tr!("Discord Community"), C::Discord, K::NONE));
    }
    entries.push(E::command("Amazynk.com", C::Amazynk, K::NONE));
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_shortcut_does_two_things() {
        assert_eq!(bar(true, true).clashes(), Vec::new());
    }

    #[test]
    fn every_command_has_an_item() {
        let commands = bar(true, true).commands();
        for command in C::ALL {
            assert!(commands.contains(&command), "{command:?} isn't in a menu");
        }
        let without = bar(false, false).commands();
        assert!(!without.contains(&C::CheckUpdates) && !without.contains(&C::Discord));
    }

    #[test]
    fn keys_text_fields_use_go_to_the_window() {
        let bar = bar(true, true);
        for entry in bar.menus.iter().flat_map(|m| &m.entries) {
            let E::Command { shortcut, to_window, command, .. } = entry else { continue };
            // Unmodified keys, ⌥ with arrows and ⌘⌫ edit text; the window decides what they do.
            let edits_text = !shortcut.is_none() && (!shortcut.command || shortcut.key == K::BACKSPACE);
            assert_eq!(*to_window, edits_text, "{command:?}");
        }
    }

    #[test]
    fn the_app_menu_comes_first_and_window_and_help_are_known() {
        let bar = bar(true, true);
        assert!(bar.menus[0].entries.iter().any(|e| matches!(e, E::Services { .. })));
        assert_eq!(bar.menus.iter().filter(|m| m.role == MenuRole::Window).count(), 1);
        assert_eq!(bar.menus.last().map(|m| m.role), Some(MenuRole::Help));
    }
}
