//! Reversible desktop queue edits. Records and checkpoints stay in the store while an
//! entry is hidden. The journal contains only IDs, ordering and editable queue options.
use std::collections::{BTreeSet, HashMap, HashSet};

use haul_ipc::{Command, Priority, QueueChange};
use haul_store::Store;
use haul_types::{Rate, TaskId};
use serde::{Deserialize, Serialize};

use super::Host;

const KEY: &str = "queue_history_v1";
const LIMIT: usize = 64;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) enum Edit {
    Visibility { ids: Vec<TaskId>, show: bool },
    Order(Vec<TaskId>),
    Priority(Vec<(TaskId, Option<Priority>)>),
    Queue(Vec<(TaskId, Option<String>)>),
    Rate(TaskId, Option<Rate>),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct QueueHistory {
    pub(super) hidden: BTreeSet<TaskId>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
}

impl QueueHistory {
    pub(super) fn last_added_batch(&self) -> &[TaskId] {
        match self.undo.last() {
            Some(Edit::Visibility { show: false, ids }) if ids.len() > 1 => ids,
            _ => &[],
        }
    }

    pub(super) fn load(store: &Store) -> Self {
        store
            .setting(KEY)
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "could not read queue history");
                None
            })
            .unwrap_or_default()
    }

    fn push(&mut self, edit: Edit) {
        self.redo.clear();
        self.undo.push(edit);
        if self.undo.len() > LIMIT {
            self.undo.remove(0);
        }
    }

    fn mark(&mut self, edit: &Edit) {
        if let Edit::Visibility { ids, show } = edit {
            if *show {
                for id in ids {
                    self.hidden.remove(id);
                }
            } else {
                self.hidden.extend(ids);
            }
        }
    }
}

pub(super) enum Before {
    Adds(usize),
    Change(Edit),
}

impl Host {
    pub(super) fn before_edit(&self, command: &Command) -> Option<Before> {
        Some(Before::Change(match command {
            Command::AddReviewed(_)
            | Command::AddPlaylist(_)
            | Command::AddList { .. }
            | Command::AddPattern { .. } => return Some(Before::Adds(self.tasks.len())),
            Command::Move { .. } | Command::Reorder { .. } => Edit::Order(self.ids()),
            Command::SetPriority { ids, .. } => {
                Edit::Priority(self.selected_options(ids.iter().copied(), |t| t.meta.priority))
            }
            Command::SetQueue { ids, .. } => {
                Edit::Queue(self.selected_options(ids.iter().copied(), |t| t.meta.queue.clone()))
            }
            Command::SetTaskLimit { id, .. } => Edit::Rate(
                *id,
                self.tasks.iter().find(|t| t.listed() && t.record.id == *id)?.meta.speed_limit,
            ),
            _ => return None,
        }))
    }

    fn selected_options<T>(
        &self,
        ids: impl Iterator<Item = TaskId>,
        value: impl Fn(&crate::task::Task) -> T,
    ) -> Vec<(TaskId, T)> {
        let selected: HashSet<_> = ids.collect();
        self.tasks
            .iter()
            .filter(|t| t.listed() && selected.contains(&t.record.id))
            .map(|t| (t.record.id, value(t)))
            .collect()
    }

    pub(super) fn after_edit(&mut self, before: Option<Before>) {
        match before {
            Some(Before::Adds(start)) => {
                self.record_added(self.tasks.iter().skip(start).map(|t| t.record.id).collect());
            }
            Some(Before::Change(edit)) if self.inverse(&edit) != edit => self.record_edit(edit),
            _ => {}
        }
    }

    pub(super) fn record_added(&mut self, ids: Vec<TaskId>) {
        if !ids.is_empty() {
            self.record_edit(Edit::Visibility { ids, show: false });
        }
    }

    fn record_edit(&mut self, edit: Edit) {
        let mut next = self.history.clone();
        next.push(edit);
        self.store_history(next);
    }

    pub(super) fn archive(&mut self, ids: &[TaskId]) {
        let ids: HashSet<_> = ids.iter().copied().collect();
        let ids: Vec<_> = self.ids().into_iter().filter(|id| ids.contains(id)).collect();
        if ids.is_empty() {
            return;
        }
        let edit = Edit::Visibility { ids, show: false };
        let mut next = self.history.clone();
        next.push(self.inverse(&edit));
        next.mark(&edit);
        if self.store_history(next) {
            self.apply_edit(edit);
        }
    }

    pub(super) fn travel_history(&mut self, redo: bool, expected: Option<&QueueChange>) {
        let mut next = self.history.clone();
        let Some(edit) = (if redo { &mut next.redo } else { &mut next.undo }).pop() else { return };
        if let Some(expected) = expected {
            let Edit::Visibility { ids, show } = &edit else { return };
            let expected_ids = match expected {
                QueueChange::Added(ids) if !show => ids,
                QueueChange::Removed(ids) if *show => ids,
                _ => return,
            };
            let matched: HashSet<_> = expected_ids.iter().collect();
            if ids.len() != matched.len() || !ids.iter().all(|id| matched.contains(id)) {
                return;
            }
        }
        let inverse = self.inverse(&edit);
        (if redo { &mut next.undo } else { &mut next.redo }).push(inverse);
        next.mark(&edit);
        if self.store_history(next) {
            self.apply_edit(edit);
        }
    }

    fn inverse(&self, edit: &Edit) -> Edit {
        match edit {
            Edit::Visibility { ids, show } => Edit::Visibility { ids: ids.clone(), show: !show },
            Edit::Order(_) => Edit::Order(self.ids()),
            Edit::Priority(items) => {
                Edit::Priority(self.selected_options(items.iter().map(|item| item.0), |t| t.meta.priority))
            }
            Edit::Queue(items) => {
                Edit::Queue(self.selected_options(items.iter().map(|item| item.0), |t| t.meta.queue.clone()))
            }
            Edit::Rate(id, _) => Edit::Rate(
                *id,
                self.tasks.iter().find(|t| t.record.id == *id).and_then(|t| t.meta.speed_limit),
            ),
        }
    }

    fn apply_edit(&mut self, edit: Edit) {
        match edit {
            Edit::Visibility { ids, show } => {
                let selected: HashSet<_> = ids.into_iter().collect();
                let slots: Vec<_> = self
                    .tasks
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.removed.is_none() && selected.contains(&t.record.id))
                    .map(|(i, _)| i)
                    .collect();
                for i in slots {
                    let task = &mut self.tasks[i];
                    let id = task.record.id;
                    task.archived = !show;
                    if show {
                        task.restart_seeder = task.seeder.is_some();
                        if let Some(deferred) = task.meta.deferred.take() {
                            self.save_meta();
                            match deferred {
                                super::meta::Deferred::Finish => self.finished(i, None),
                                super::meta::Deferred::Checked { infected } => self.after_check(i, infected),
                                super::meta::Deferred::Failed => self.failed_for_good(i),
                            }
                        }
                        self.resume_seed_if_due(i);
                    } else {
                        if let Some(job) = &mut task.job {
                            job.stop();
                        }
                        if let Some(seeder) = &mut task.seeder {
                            seeder.stop(false);
                        }
                        self.streaming.forget(id);
                    }
                }
                self.sync_catalog();
            }
            Edit::Order(order) => {
                // Keep later arrivals and hidden records in their existing slots.
                let ranked: HashSet<_> = order.iter().copied().collect();
                let slots: Vec<_> = self
                    .tasks
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| ranked.contains(&t.record.id))
                    .map(|(slot, _)| slot)
                    .collect();
                let mut positions: HashMap<_, _> =
                    self.tasks.iter().enumerate().map(|(slot, t)| (t.record.id, slot)).collect();
                let listed: Vec<_> = order.into_iter().filter(|id| positions.contains_key(id)).collect();
                positions.extend(listed.into_iter().zip(slots));
                self.tasks.sort_by_key(|t| positions[&t.record.id]);
                self.save_order();
            }
            Edit::Priority(items) => {
                for (id, priority) in items {
                    if let Some(t) = self.find(id) {
                        t.meta.priority = priority;
                    }
                }
                self.save_meta();
            }
            Edit::Queue(items) => {
                for (id, queue) in items {
                    if let Some(t) = self.find(id) {
                        t.meta.queue = queue;
                    }
                }
                self.save_meta();
            }
            Edit::Rate(id, limit) => self.set_task_limit(id, limit),
        }
    }

    fn store_history(&mut self, next: QueueHistory) -> bool {
        if let Err(error) = self.store.set_setting(KEY, &next) {
            tracing::warn!(%error, "could not save queue history");
            return false;
        }
        self.history = next;
        if self.history.hidden.is_empty() {
            return true;
        }
        let refs: HashSet<_> = self
            .history
            .undo
            .iter()
            .chain(&self.history.redo)
            .filter_map(|edit| match edit {
                Edit::Visibility { ids, .. } => Some(ids.iter().copied()),
                _ => None,
            })
            .flatten()
            .collect();
        let expired: Vec<_> = self.history.hidden.iter().copied().filter(|id| !refs.contains(id)).collect();
        if !expired.is_empty() {
            for id in expired {
                if let Some(task) = self.tasks.iter_mut().find(|t| t.record.id == id) {
                    task.archived = false;
                    if !self.remove(id, false) {
                        if let Some(t) = self.find(id) {
                            t.archived = true;
                        }
                        continue;
                    }
                }
                self.history.hidden.remove(&id);
            }
            if let Err(error) = self.store.set_setting(KEY, &self.history) {
                tracing::warn!(%error, "could not prune queue history");
            }
        }
        true
    }
}
