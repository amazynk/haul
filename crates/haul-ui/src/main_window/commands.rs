//! The menu bar's commands about the main window, and how their items look as a menu opens.

use haul_ipc::State;
use haul_native::{MenuCommand, MenuState};
use slint::ComponentHandle as _;

use super::{
    Controller, MainWindow, open_external,
    view::{self, Filter, Input},
};
use crate::i18n::tr;

impl MainWindow {
    /// How a menu bar command's item looks now: ticks for the view, titles for the selection.
    pub(crate) fn menu_state(&self, command: MenuCommand) -> MenuState {
        match command {
            MenuCommand::Shortcuts => return MenuState::enabled(self.ui.get_can_open_shortcuts()),
            MenuCommand::ZoomIn => return MenuState::enabled(self.ui.get_zoom_step() < super::MAX_ZOOM_STEP),
            MenuCommand::ZoomOut => {
                return MenuState::enabled(self.ui.get_zoom_step() > super::MIN_ZOOM_STEP);
            }
            MenuCommand::ActualSize => {
                return MenuState::enabled(self.ui.get_zoom_step() != 0 || !self.is_visible());
            }
            _ => {}
        }
        let Ok(s) = self.state.try_borrow() else { return MenuState::default() };
        if s.review.is_some()
            && !matches!(
                command,
                MenuCommand::Quit
                    | MenuCommand::ShowMainWindow
                    | MenuCommand::OpenDownloadFolder
                    | MenuCommand::CheckUpdates
                    | MenuCommand::Amazynk
                    | MenuCommand::Discord
            )
        {
            return MenuState::enabled(false);
        }
        let selected = s.selected.and_then(|id| s.task(id));
        let (up, down) =
            selected.map_or((false, false), |t| Controller::moves(&view::queued(&s.snapshot), t.id));
        let tasks = &s.snapshot.tasks;
        match command {
            MenuCommand::ShowLibrary => MenuState::checked(s.filter == Filter::Library),
            MenuCommand::ShowNew => MenuState::checked(s.filter == Filter::New),
            MenuCommand::ShowSaving => MenuState::checked(s.filter == Filter::Saving),
            MenuCommand::ShowTools => MenuState::checked(s.filter == Filter::Tools),
            MenuCommand::ViewAsGrid => MenuState::checked(!self.ui.get_compact()),
            MenuCommand::ViewAsList => MenuState::checked(self.ui.get_compact()),
            MenuCommand::ToggleInspector => MenuState {
                title: Some(if self.ui.get_details_visible() {
                    tr!("Hide Details")
                } else {
                    tr!("Show Details")
                }),
                enabled: self.ui.get_has_detail(),
                ..MenuState::default()
            },
            MenuCommand::PauseOrResume => {
                let seeding = selected.and_then(|t| t.torrent.as_ref()).is_some_and(|t| t.seeding);
                let (title, enabled) = match selected.map(|t| &t.state) {
                    Some(State::Paused | State::Failed(_)) => (tr!("Resume"), true),
                    Some(State::Done) => (tr!("Pause"), seeding),
                    Some(_) => (tr!("Pause"), true),
                    None => (tr!("Pause"), false),
                };
                MenuState { enabled, title: Some(title), ..MenuState::default() }
            }
            MenuCommand::Open => {
                MenuState::enabled(selected.is_some_and(|t| t.state == State::Done && t.path.is_some()))
            }
            MenuCommand::ShowInFinder => MenuState::enabled(selected.is_some_and(|t| t.path.is_some())),
            MenuCommand::Remove => MenuState::enabled(selected.is_some()),
            MenuCommand::MoveUp | MenuCommand::MoveToTop => MenuState::enabled(up),
            MenuCommand::MoveDown | MenuCommand::MoveToBottom => MenuState::enabled(down),
            MenuCommand::PauseAll => MenuState::enabled(tasks.iter().any(|t| {
                matches!(t.state, State::Running | State::Probing | State::Throttled(_) | State::Queued)
            })),
            MenuCommand::ResumeAll => {
                MenuState::enabled(tasks.iter().any(|t| matches!(t.state, State::Paused | State::Failed(_))))
            }
            MenuCommand::OpenDownloadFolder => {
                MenuState::enabled(!s.snapshot.totals.settings.download_dir.as_os_str().is_empty())
            }
            _ => MenuState::default(),
        }
    }

    /// Runs a menu bar command about what the main window shows.
    pub(crate) fn menu_command(&self, command: MenuCommand) {
        match command {
            MenuCommand::ShowLibrary => self.show_view("library"),
            MenuCommand::ShowNew => self.show_view("new"),
            MenuCommand::ShowSaving => self.show_view("saving"),
            MenuCommand::ShowTools => self.show_view("tools"),
            MenuCommand::ViewAsGrid => self.ui.set_compact(false),
            MenuCommand::ViewAsList => self.ui.set_compact(true),
            MenuCommand::ZoomIn => self.ui.invoke_adjust_zoom(1),
            MenuCommand::ZoomOut => self.ui.invoke_adjust_zoom(-1),
            MenuCommand::ActualSize => self.ui.invoke_adjust_zoom(0),
            MenuCommand::ToggleInspector => self.ui.invoke_toggle_inspector(),
            MenuCommand::Find => self.ui.invoke_focus_search(),
            _ => self.on_selected(command),
        }
    }

    /// A command about the selected download.
    fn on_selected(&self, command: MenuCommand) {
        let Ok(mut s) = self.state.try_borrow_mut() else { return };
        let Some(id) = s.selected else { return };
        let path = s.task(id).and_then(|t| t.path.clone());
        let what = match command {
            MenuCommand::PauseOrResume => {
                s.toggle(id);
                return;
            }
            MenuCommand::Open => {
                if let Some(path) = path {
                    open_external(path);
                }
                return;
            }
            MenuCommand::ShowInFinder => {
                s.open_folder(id);
                return;
            }
            MenuCommand::Remove => "remove",
            MenuCommand::MoveUp => "up",
            MenuCommand::MoveDown => "down",
            MenuCommand::MoveToTop => "top",
            MenuCommand::MoveToBottom => "bottom",
            _ => return,
        };
        s.act_on(&self.ui, id, what);
        s.render(&self.ui);
    }

    /// Asks for `.torrent` files and adds them (File › Open Torrent File…).
    pub(crate) fn open_torrents(&self) {
        let dialog = rfd::AsyncFileDialog::new()
            .set_title(tr!("Open Torrent File"))
            .add_filter(tr!("Torrent files"), &["torrent"]);
        let (state, ui) = (std::rc::Rc::downgrade(&self.state), self.ui.as_weak());
        let picked = slint::spawn_local(async move {
            let Some(files) = dialog.pick_files().await else { return };
            let (Some(state), Some(ui)) = (state.upgrade(), ui.upgrade()) else { return };
            let inputs = files.iter().map(|f| Input::Torrent(f.path().to_path_buf())).collect();
            if let Ok(mut s) = state.try_borrow_mut() {
                s.add_inputs(&ui, inputs);
            }
        });
        if let Err(e) = picked {
            tracing::warn!(error = %e, "could not open the file picker");
        }
    }
}
