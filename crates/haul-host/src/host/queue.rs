//! Applies rate limits at the global, queue, host and task levels. The first tasks in each
//! queue run. Moving a task above a running one gives it that slot immediately.

#![expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "rates"
)]

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use haul_engine::Limiter;
use haul_ipc::{Kind, Position, Priority, PriorityMode};
use haul_types::{Rate, TaskId};

use super::Host;
use crate::{
    diag::Held,
    fetch, hosts, pace,
    slots::{self, Observation},
    task::Task,
};

/// No weighted share goes below this.
const SHARE_FLOOR: Rate = Rate(32 << 10);
/// Weighted shares are left alone for a task's first seconds, while its connections ramp up.
const SETTLE: std::time::Duration = std::time::Duration::from_secs(3);

/// A running task's limiters: its own, and the queue's and host's above it.
#[derive(Debug, Clone)]
pub(crate) struct Limits {
    pub(crate) own: Limiter,
    pub(crate) queue: Option<Limiter>,
    pub(crate) host: Option<Limiter>,
    /// Its weighted share, when priority is weighted.
    pub(crate) share: Option<Rate>,
}

impl Host {
    /// Moves `ids` (in their current order) to `to`; running tasks yield to tasks moved above.
    pub(super) fn reorder(&mut self, ids: &[TaskId], to: Position) {
        let moving: Vec<Task> = {
            let mut out = Vec::new();
            let mut i = 0;
            while i < self.tasks.len() {
                if ids.contains(&self.tasks[i].record.id) && self.tasks[i].listed() {
                    out.push(self.tasks.remove(i));
                } else {
                    i += 1;
                }
            }
            out
        };
        if moving.is_empty() {
            return;
        }
        let anchor = |id: TaskId| self.tasks.iter().position(|t| t.record.id == id);
        let at = match to {
            Position::Top => 0,
            Position::Bottom => self.tasks.len(),
            Position::Before(id) => anchor(id).unwrap_or(self.tasks.len()),
            Position::After(id) => anchor(id).map_or(self.tasks.len(), |i| i + 1),
        };
        for (k, task) in moving.into_iter().enumerate() {
            self.tasks.insert(at + k, task);
        }
        self.save_order();
    }

    pub(super) fn save_order(&self) {
        let order: Vec<_> = self.tasks.iter().filter(|t| t.removed.is_none()).map(|t| t.record.id).collect();
        if let Err(e) = self.store.save_order(&order) {
            tracing::warn!(error = %e, "could not save queue order");
        }
    }

    pub(super) fn set_priority(&mut self, ids: &[TaskId], priority: Priority) {
        for task in self.tasks.iter_mut().filter(|t| t.listed() && ids.contains(&t.record.id)) {
            task.meta.priority = Some(priority);
        }
        self.save_meta();
    }

    pub(super) fn set_queue(&mut self, ids: &[TaskId], queue: Option<String>) {
        let queue = queue.filter(|q| !q.is_empty());
        for task in self.tasks.iter_mut().filter(|t| t.listed() && ids.contains(&t.record.id)) {
            task.meta.queue.clone_from(&queue);
        }
        self.save_meta();
    }

    pub(super) fn set_task_limit(&mut self, id: TaskId, limit: Option<Rate>) {
        let Some(task) = self.find(id) else { return };
        task.meta.speed_limit = limit.filter(|r| r.0 > 0);
        if let Some(limits) = &task.limits {
            limits.own.set_rate(pace::tighter(task.meta.speed_limit, limits.share));
        }
        self.save_meta();
    }

    /// Task indices in the order they get slots: priority first, then queue position.
    pub(super) fn run_order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.tasks.len()).filter(|&i| self.tasks[i].listed()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(self.tasks[i].meta.priority.unwrap_or_default()));
        order
    }

    /// Which tasks should be downloading now: in run order, up to each queue's `max_active`.
    pub(super) fn wanted(&self) -> Vec<bool> {
        let mut free: HashMap<&str, usize> = HashMap::new();
        let mut wanted = vec![false; self.tasks.len()];
        // A playlist's videos download one after another, to go easy on the site.
        let mut groups = std::collections::HashSet::new();
        for i in self.run_order() {
            let task = &self.tasks[i];
            if !(task.running() || task.startable()) {
                continue;
            }
            if let Some(group) = &task.meta.group
                && groups.contains(&group.id)
            {
                continue;
            }
            let queue = self.queue_name(task);
            let slots = free.entry(queue).or_insert_with(|| self.queue_max(queue));
            if *slots > 0 {
                *slots -= 1;
                wanted[i] = true;
                if let Some(group) = &task.meta.group {
                    groups.insert(group.id);
                }
            }
        }
        wanted
    }

    /// The task's queue if it still exists, else the main queue (`""`).
    fn queue_name<'a>(&'a self, task: &'a Task) -> &'a str {
        match task.meta.queue.as_deref() {
            Some(q) if self.settings.queues.iter().any(|c| c.name == q) => q,
            _ => "",
        }
    }

    pub(super) fn queue_max(&self, queue: &str) -> usize {
        if queue.is_empty() && self.settings.auto_active {
            // Auto never stops a download to shrink; it just doesn't start the next one.
            return self.slots.limit().max(self.running_in(""));
        }
        let configured = self.settings.queues.iter().find(|c| c.name == queue).map(|c| c.max_active);
        configured.map_or_else(|| self.max_active(), |m| usize::try_from(m).unwrap_or(usize::MAX).max(1))
    }

    /// Limiters for a download starting now.
    pub(super) fn limits_for(&mut self, i: usize) -> Limits {
        let queue = self.queue_name(&self.tasks[i]).to_owned();
        let queue = (!queue.is_empty()).then(|| {
            let limit = self.settings.queues.iter().find(|c| c.name == queue).and_then(|c| c.limit);
            let global = self.limiter.clone();
            self.queue_limiters.entry(queue).or_insert_with(|| Limiter::under(limit, vec![global])).clone()
        });
        let host = fetch::host(&self.tasks[i].record.url)
            .and_then(|h| {
                hosts::profile_for(&self.settings.host_profiles, &h).map(|p| (p.host.clone(), p.speed_limit))
            })
            .map(|(name, limit)| {
                self.profile_limiters.entry(name).or_insert_with(|| Limiter::new(limit)).clone()
            });
        let mut parents = vec![queue.clone().unwrap_or_else(|| self.limiter.clone())];
        parents.extend(host.clone());
        Limits { own: Limiter::under(self.tasks[i].meta.speed_limit, parents), queue, host, share: None }
    }

    /// Applies changed queue and host limits to their limiters.
    pub(super) fn sync_limiters(&mut self) {
        for (name, limiter) in &self.queue_limiters {
            limiter.set_rate(self.settings.queues.iter().find(|c| &c.name == name).and_then(|c| c.limit));
        }
        for (name, limiter) in &self.profile_limiters {
            limiter.set_rate(
                self.settings.host_profiles.iter().find(|p| &p.host == name).and_then(|p| p.speed_limit),
            );
        }
    }

    /// Weighted priority: each running download after the first may use a share of the first's
    /// rate that halves with each place (50/25/12...). Strict priority lifts the shares.
    pub(super) fn reshare(&mut self) {
        let running: Vec<usize> = self
            .run_order()
            .into_iter()
            .filter(|&i| self.tasks[i].running() && self.tasks[i].limits.is_some())
            .collect();
        let weighted = self.settings.priority_mode == PriorityMode::Weighted && running.len() > 1;
        let now = Instant::now();
        let reference = running.first().map_or(Rate(0), |&i| {
            let top = &self.tasks[i];
            let budget = pace::tighter(self.effective_limit(), self.link_capacity);
            let total_weight: f64 = (0..running.len()).map(weight).sum();
            let fair = budget.map_or(0.0, |b| b.0 as f64 / total_weight);
            Rate(top.progress.rate.0.max(fair as u64))
        });
        for (rank, &i) in running.iter().enumerate() {
            let task = &mut self.tasks[i];
            let settled = task.started.is_some_and(|t| now.duration_since(t) >= SETTLE);
            let share = (weighted && rank > 0 && settled && reference.0 > 0)
                .then(|| Rate((reference.0 as f64 * weight(rank) * 1.1) as u64).max(SHARE_FLOOR));
            let Some(limits) = &mut task.limits else { continue };
            limits.share = share;
            let rate = pace::tighter(task.meta.speed_limit, share);
            let close =
                matches!((limits.own.rate(), rate), (Some(a), Some(b)) if a.0.abs_diff(b.0) * 20 < a.0);
            if !close {
                limits.own.set_rate(rate);
            }
        }
    }

    /// The global limit in force: the user's, "finish by" pacing and polite mode's, tightest.
    pub(super) fn effective_limit(&self) -> Option<Rate> {
        pace::tighter(pace::tighter(self.saved.limit, self.pace), self.polite.cap())
    }

    /// Which of Haul's limits held task `i` back just now.
    /// The tightest limiter is checked first: a task held by its own share isn't also blamed
    /// on the global limit others run into.
    pub(super) fn held(&self, i: usize) -> Option<Held> {
        let limits = self.tasks[i].limits.as_ref()?;
        if limits.own.limiting_here() {
            let by_share = limits.share.is_some_and(|s| self.tasks[i].meta.speed_limit.is_none_or(|l| s < l));
            return Some(if by_share { Held::Share } else { Held::Limit });
        }
        if limits.queue.as_ref().is_some_and(Limiter::limiting_here)
            || limits.host.as_ref().is_some_and(Limiter::limiting_here)
        {
            return Some(Held::Limit);
        }
        if !self.limiter.limiting_here() {
            return None;
        }
        let polite = self.polite.cap();
        let theirs = pace::tighter(self.saved.limit, self.pace);
        Some(if polite.is_some() && pace::tighter(theirs, polite) == polite {
            Held::Polite
        } else {
            Held::Limit
        })
    }

    /// Connections a download from task `i`'s host may use, and where to start.
    pub(super) fn connections_for(&self, i: usize) -> (usize, usize) {
        let task = &self.tasks[i];
        let host = fetch::host(&task.record.url);
        let profile = host.as_deref().and_then(|h| hosts::profile_for(&self.settings.host_profiles, h));
        let learned = host.as_deref().and_then(|h| self.hosts.get(h));
        let mut max = if self.settings.auto_connections {
            usize::try_from(haul_ipc::AUTO_CONNECTIONS).unwrap_or(usize::MAX)
        } else {
            usize::try_from(self.settings.max_connections).unwrap_or(usize::MAX).max(1)
        };
        let caps = [
            profile.and_then(|p| p.max_connections),
            task.meta.connections,
            // A user's profile overrides what the server allowed last time.
            learned
                .and_then(|l| l.server_cap)
                .filter(|_| profile.is_none_or(|p| p.max_connections.is_none())),
        ];
        for cap in caps.into_iter().flatten() {
            max = max.min(usize::try_from(cap).unwrap_or(usize::MAX).max(1));
        }
        if self.settings.polite.enabled
            && let Some(per_host) = self.settings.polite.max_per_host
        {
            let used: usize = self
                .tasks
                .iter()
                .filter(|t| t.running() && t.kind == Kind::Http && fetch::host(&t.record.url) == host)
                .map(|t| t.max_connections)
                .sum();
            max = max.min(usize::try_from(per_host).unwrap_or(usize::MAX).saturating_sub(used).max(1));
        }
        let seed = learned
            .and_then(|l| l.best_connections)
            .map_or(self.config.options.seed_connections, |b| usize::try_from(b).unwrap_or(1));
        (max, seed.clamp(1, max))
    }

    /// Downloads running in `queue` (`""` is the main one).
    fn running_in(&self, queue: &str) -> usize {
        self.tasks.iter().filter(|t| t.running() && self.queue_name(t) == queue).count()
    }

    /// Feeds Auto's downloads-at-once controller; true (after rescheduling) if its limit moved.
    pub(super) fn upkeep_slots(&mut self) -> bool {
        if !self.settings.auto_active || self.closing {
            return false;
        }
        let now = Instant::now();
        let total: u64 = self.tasks.iter().filter(|t| t.running()).map(|t| t.progress.rate.0).sum();
        let mut o = Observation::default();
        for (i, task) in self.tasks.iter().enumerate() {
            if !self.queue_name(task).is_empty() {
                continue;
            }
            if !task.running() {
                o.waiting |= task.startable();
                continue;
            }
            let rate = task.progress.rate.0;
            let waiting_out = task.progress.throttle.is_some_and(|t| t.resume_at.is_some_and(|at| at > now));
            // Barely moving on its own account: not held back by Haul, nor a share of a busy link.
            let crawling = task.started.is_some_and(|s| now.duration_since(s) >= STALL_AFTER)
                && rate < STALL_RATE
                && rate.saturating_mul(20) < total
                && self.held(i).is_none();
            if waiting_out || crawling {
                o.stalled += 1;
            } else {
                o.working += 1;
                o.rate += rate as f64;
            }
        }
        let budget = pace::tighter(self.effective_limit(), self.link_capacity).map(|r| r.0 as f64);
        o.saturated = slots::full(total as f64, budget);
        let changed = self.slots.update(o, now);
        if changed {
            tracing::debug!(limit = self.slots.limit(), "auto downloads at once");
            self.schedule();
        }
        changed
    }
}

/// A download that has run this long below [`STALL_RATE`] stops holding an Auto slot.
const STALL_AFTER: Duration = Duration::from_secs(15);
const STALL_RATE: u64 = 16 << 10;

/// 1, ½, ¼... by place, never below 1/32.
fn weight(rank: usize) -> f64 {
    0.5_f64.powi(i32::try_from(rank.min(5)).unwrap_or(5))
}

#[cfg(test)]
mod tests {
    use super::weight;

    #[test]
    fn weights_halve() {
        assert!((weight(0) - 1.0).abs() < f64::EPSILON);
        assert!((weight(2) - 0.25).abs() < f64::EPSILON);
        assert!((weight(9) - weight(5)).abs() < f64::EPSILON);
    }
}
