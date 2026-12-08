//! Desktop selection follows the displayed sections and their grid columns.
use std::{cell::RefCell, collections::BTreeSet, path::PathBuf, rc::Rc};

use haul_types::TaskId;
use haul_ui_markup::main::{AppWindow, DesktopUi};
use slint::{ComponentHandle, Model};

use super::{Controller, Filter, Toast, view};
use crate::i18n::tr;

#[derive(Default)]
pub(super) struct Selection {
    pub(super) members: BTreeSet<TaskId>,
    anchor: Option<TaskId>,
    empty: bool,
}

impl Controller {
    fn displayed_rows(&self, columns: usize) -> Vec<Vec<TaskId>> {
        if self.filter == Filter::Saving {
            return self
                .models
                .save_items
                .iter()
                .filter(|r| !r.header)
                .filter_map(|r| view::parse_id(&r.row.id))
                .map(|id| vec![id])
                .collect();
        }
        self.models
            .sections
            .iter()
            .flat_map(|section| {
                let ids: Vec<_> = section.items.iter().filter_map(|item| view::parse_id(&item.id)).collect();
                ids.chunks(columns.max(1)).map(<[_]>::to_vec).collect::<Vec<_>>()
            })
            .collect()
    }

    pub(super) fn reconcile_selection(&mut self, kept: bool) {
        if !kept && !self.selection.empty {
            self.selected = self.first_shown();
            self.selection.anchor = self.selected;
        }
        if !self.selection.members.is_empty() {
            let visible: BTreeSet<_> = self.displayed_rows(1).into_iter().flatten().collect();
            self.selection.members.retain(|id| visible.contains(id));
        }
    }

    pub(super) fn action_ids(&self, id: TaskId) -> Vec<TaskId> {
        if self.selection.members.contains(&id) {
            self.displayed_rows(1)
                .into_iter()
                .flatten()
                .filter(|id| self.selection.members.contains(id))
                .collect()
        } else {
            vec![id]
        }
    }

    fn select_item(&mut self, ui: &AppWindow, id: TaskId, extend: bool, toggle: bool) {
        let order: Vec<_> = self.displayed_rows(1).into_iter().flatten().collect();
        let Some(at) = order.iter().position(|&item| item == id) else { return };
        let anchor = self.selection.anchor.or(self.selected).unwrap_or(id);
        if extend {
            let start = order.iter().position(|&item| item == anchor).unwrap_or(at);
            if !toggle {
                self.selection.members.clear();
            }
            self.selection.members.extend(&order[start.min(at)..=start.max(at)]);
            self.selection.anchor = Some(anchor);
            self.selected = Some(id);
        } else if toggle {
            self.selection.members.extend(self.selected);
            if !self.selection.members.remove(&id) {
                self.selection.members.insert(id);
                self.selected = Some(id);
            } else if self.selected == Some(id) {
                self.selected = order.iter().copied().find(|item| self.selection.members.contains(item));
            }
            self.selection.anchor = self.selected;
        } else {
            self.selection.members.clear();
            self.selected = Some(id);
            self.selection.anchor = Some(id);
        }
        self.selection.empty = self.selected.is_none();
        if let Some(id) = self.selected {
            self.look(id);
        }
        self.render(ui);
    }

    fn navigate(&mut self, ui: &AppWindow, direction: &str, extend: bool) {
        let desktop = ui.global::<DesktopUi>();
        let columns = usize::try_from(desktop.get_columns()).unwrap_or(1);
        let rows = self.displayed_rows(columns);
        let Some(first) = rows.first().and_then(|r| r.first()).copied() else { return };
        let (row, col) = rows
            .iter()
            .enumerate()
            .find_map(|(r, ids)| ids.iter().position(|&id| Some(id) == self.selected).map(|c| (r, c)))
            .unwrap_or((0, 0));
        let order: Vec<_> = rows.iter().flatten().copied().collect();
        let at = order.iter().position(|id| Some(*id) == self.selected).unwrap_or(0);
        let vertical = |r: usize| rows[r][col.min(rows[r].len() - 1)];
        let id = if self.selected.is_none() {
            first
        } else {
            match direction {
                "first" => first,
                "last" => *order.last().unwrap_or(&first),
                "left" => order[at.saturating_sub(1)],
                "right" => order[(at + 1).min(order.len() - 1)],
                "up" => vertical(row.saturating_sub(1)),
                "down" => vertical((row + 1).min(rows.len() - 1)),
                _ => return,
            }
        };
        if self.filter == Filter::Saving {
            let mut top = 0.;
            for item in self.models.save_items.iter() {
                if !item.header && view::parse_id(&item.row.id) == Some(id) {
                    desktop.set_queue_target(top);
                    break;
                }
                top += if item.header { 38. } else { 70. };
            }
        }
        self.select_item(ui, id, extend, false);
        desktop.set_focus_id(view::id_key(id));
    }

    pub(super) fn file_paths(&self, id: TaskId) -> Vec<PathBuf> {
        self.action_ids(id)
            .iter()
            .filter_map(|&id| self.task(id))
            .filter(|t| t.state == haul_ipc::State::Done)
            .filter_map(|t| t.path.clone())
            .collect()
    }

    pub(super) fn copy_files(&self, id: TaskId) {
        let selected = self.file_paths(id);
        let paths: Vec<_> = selected.iter().filter(|path| path.exists()).collect();
        if paths.is_empty() {
            if !selected.is_empty() {
                self.toasts.push(Toast::note(tr!("That file is no longer on disk.")));
            }
            return;
        }
        thread_local! { static CLIPBOARD: RefCell<Option<arboard::Clipboard>> = const { RefCell::new(None) }; }
        let copied = CLIPBOARD.with_borrow_mut(|slot| {
            if slot.is_none() {
                *slot = Some(arboard::Clipboard::new()?);
            }
            match slot.as_mut() {
                Some(clipboard) => clipboard.set().file_list(&paths),
                None => Err(arboard::Error::ClipboardNotSupported),
            }
        });
        if let Err(error) = copied {
            self.toasts.push(Toast::note(tr!("Could not copy files: {}", error)));
        }
    }
}

pub(super) fn wire(ui: &AppWindow, state: &Rc<RefCell<Controller>>) {
    let desktop = ui.global::<DesktopUi>();
    let callback = |f: fn(&mut Controller, &AppWindow)| {
        let (state, ui) = (Rc::clone(state), ui.as_weak());
        move || {
            if let (Ok(mut s), Some(ui)) = (state.try_borrow_mut(), ui.upgrade()) {
                f(&mut s, &ui);
            }
        }
    };
    let zoom = ui.as_weak();
    desktop.on_adjust_zoom(move |step| {
        if let Some(ui) = zoom.upgrade() {
            ui.invoke_adjust_zoom(step);
        }
    });
    desktop.on_undo(callback(|s, _| s.send(haul_ipc::Command::UndoQueue { expected: None })));
    desktop.on_redo(callback(|s, _| s.send(haul_ipc::Command::RedoQueue)));
    desktop.on_select_all(callback(|s, ui| {
        let order: Vec<_> = s.displayed_rows(1).into_iter().flatten().collect();
        s.selected = s.selected.or_else(|| order.first().copied());
        s.selection.anchor = s.selected;
        s.selection.members = order.into_iter().collect();
        s.render(ui);
    }));
    desktop.on_copy_files(callback(|s, _| {
        if let Some(id) = s.selected {
            s.copy_files(id);
        }
    }));
    desktop.on_preview(callback(|s, _| {
        #[cfg(target_os = "macos")]
        if let Some(id) = s.selected {
            let files = s.file_paths(id);
            let files: Vec<_> = files.into_iter().filter(|p| p.exists()).collect();
            if !files.is_empty() {
                std::thread::spawn(move || {
                    if let Err(e) = std::process::Command::new("/usr/bin/qlmanage")
                        .arg("-p")
                        .args(files)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                    {
                        tracing::warn!(error=%e,"Quick Look");
                    }
                });
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = s;
    }));
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    desktop.on_pick(move |key, extend, toggle| {
        if let (Some(id), Ok(mut s), Some(ui)) = (view::parse_id(&key), s.try_borrow_mut(), weak.upgrade()) {
            s.select_item(&ui, id, extend, toggle);
        }
    });
    let (s, weak) = (Rc::clone(state), ui.as_weak());
    desktop.on_navigate(move |direction, extend| {
        if let (Ok(mut s), Some(ui)) = (s.try_borrow_mut(), weak.upgrade()) {
            s.navigate(&ui, &direction, extend);
        }
    });
}
