//! Notes at the bottom of the window: at most three, each gone after a few seconds.

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

use haul_types::TaskId;
use haul_ui_markup::main::{AppWindow, ToastData, Tone};
use slint::{Model, ModelRc, Timer, TimerMode, VecModel};

const SHOWN_FOR: Duration = Duration::from_secs(4);
const MAX: usize = 3;

/// What a toast's button does.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Action {
    Undo(haul_ipc::QueueChange),
    Resume(TaskId),
    /// Downloads a task stopped as a duplicate anyway.
    AllowDuplicate(TaskId),
    /// Shows the task in the detail panel.
    Select(TaskId),
    Open(PathBuf),
    Reveal(PathBuf),
    /// Opens an external URL (e.g., Zynk download page).
    OpenUrl(String),
    /// Downloads links offered from the clipboard.
    Links(Vec<String>),
    /// Shows a playlist's videos (by group).
    Playlist(u64),
}

#[derive(Debug)]
pub(crate) struct Toast {
    pub text: String,
    pub tone: Tone,
    /// Up to two buttons, in order.
    pub actions: Vec<(String, Action)>,
}

impl Toast {
    pub(crate) fn note(text: impl Into<String>) -> Self {
        Self { text: text.into(), tone: Tone::Normal, actions: Vec::new() }
    }
}

/// Cheap to clone; every clone is the same stack.
#[derive(Clone)]
pub(crate) struct Toasts(Rc<Inner>);

struct Inner {
    model: Rc<VecModel<ToastData>>,
    entries: RefCell<Vec<Entry>>,
    timer: Timer,
    next_id: Cell<i32>,
}

struct Entry {
    id: i32,
    until: Instant,
    actions: Vec<Action>,
}

impl Toasts {
    pub(super) fn attach(ui: &AppWindow) -> Self {
        let toasts = Self::new();
        ui.set_toasts(ModelRc::from(toasts.0.model.clone()));
        toasts
    }

    fn new() -> Self {
        Self(Rc::new(Inner {
            model: Rc::new(VecModel::default()),
            entries: RefCell::default(),
            timer: Timer::default(),
            next_id: Cell::new(1),
        }))
    }

    pub(super) fn push(&self, toast: Toast) {
        self.push_for(toast, SHOWN_FOR);
    }

    pub(super) fn push_for(&self, toast: Toast, shown_for: Duration) {
        let i = &self.0;
        let id = i.next_id.get();
        i.next_id.set(id.wrapping_add(1));
        let mut labels = toast.actions.iter().map(|a| a.0.as_str().into());
        i.model.push(ToastData {
            id,
            text: toast.text.into(),
            tone: toast.tone,
            action: labels.next().unwrap_or_default(),
            second: labels.next().unwrap_or_default(),
        });
        let actions = toast.actions.into_iter().map(|a| a.1).collect();
        i.entries.borrow_mut().push(Entry { id, until: Instant::now() + shown_for, actions });
        while i.model.row_count() > MAX {
            i.model.remove(0);
            i.entries.borrow_mut().remove(0);
        }
        self.arm();
    }

    /// Closes the toast and hands back what its button `which` does.
    pub(super) fn take(&self, id: i32, which: usize) -> Option<Action> {
        let entry = self.remove(id)?;
        entry.actions.into_iter().nth(which)
    }

    pub(super) fn dismiss(&self, id: i32) {
        self.remove(id);
    }

    fn remove(&self, id: i32) -> Option<Entry> {
        let i = &self.0;
        let at = i.entries.borrow().iter().position(|e| e.id == id)?;
        i.model.remove(at);
        let entry = i.entries.borrow_mut().remove(at);
        self.arm();
        Some(entry)
    }

    /// Drops what has expired and sleeps until the next one does; no timer runs while empty.
    fn expire(&self, now: Instant) {
        let i = &self.0;
        let expired: Vec<usize> =
            i.entries.borrow().iter().enumerate().filter(|(_, e)| e.until <= now).map(|(at, _)| at).collect();
        for at in expired.into_iter().rev() {
            i.entries.borrow_mut().remove(at);
            i.model.remove(at);
        }
        self.arm();
    }

    fn arm(&self) {
        let i = &self.0;
        let Some(next) = i.entries.borrow().iter().map(|e| e.until).min() else {
            i.timer.stop();
            return;
        };
        let weak: Weak<Inner> = Rc::downgrade(i);
        let wait = next.saturating_duration_since(Instant::now());
        i.timer.start(TimerMode::SingleShot, wait, move || {
            if let Some(inner) = weak.upgrade() {
                Self(inner).expire(Instant::now());
            }
        });
    }

    #[cfg(test)]
    fn texts(&self) -> Vec<String> {
        self.0.model.iter().map(|t| t.text.to_string()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_three_and_hands_back_actions() {
        let toasts = Toasts::new();
        for n in 0..4 {
            toasts.push(Toast {
                text: format!("t{n}"),
                tone: Tone::Ok,
                actions: vec![
                    ("Undo".into(), Action::Undo(haul_ipc::QueueChange::Added(vec![TaskId(n)]))),
                    ("Open".into(), Action::Resume(TaskId(n))),
                ],
            });
        }
        assert_eq!(toasts.texts(), ["t1", "t2", "t3"]);
        let id = toasts.0.model.row_data(1).unwrap().id;
        assert_eq!(toasts.take(id, 1), Some(Action::Resume(TaskId(2))));
        assert_eq!(toasts.texts(), ["t1", "t3"]);
        assert_eq!(toasts.take(id, 0), None);
    }

    #[test]
    fn expiry_removes_old_ones() {
        let toasts = Toasts::new();
        toasts.push(Toast::note("a"));
        toasts.expire(Instant::now());
        assert_eq!(toasts.texts(), ["a"]);
        toasts.push_for(Toast::note("long"), SHOWN_FOR * 3);
        toasts.push(Toast::note("b"));
        toasts.expire(Instant::now() + SHOWN_FOR * 2);
        assert_eq!(toasts.texts(), ["long"]);
    }
}
