//! Frequent upkeep while downloading: weighted shares, polite mode and slowness diagnostics.

use std::{
    sync::{Arc, PoisonError},
    time::{Duration, Instant},
};

use haul_ipc::Kind;
use haul_types::Rate;

use super::Host;
use crate::{
    diag::{self, Signals},
    fetch, polite,
};

/// Samples from a download's first moments are ramp-up, not its pace.
const WARMING: Duration = Duration::from_secs(2);

impl Host {
    /// Reshares bandwidth, keeps polite mode's probe pointed at a server and refreshes
    /// diagnoses; true if clients should hear.
    pub(crate) fn balance(&mut self) -> bool {
        self.reshare();
        self.upkeep_polite();
        self.sync_catalog();
        let slots = self.upkeep_slots();
        self.diagnose() || slots
    }

    fn diagnose(&mut self) -> bool {
        let now = Instant::now();
        let total = Rate(
            self.tasks
                .iter()
                .filter(|t| t.running() && t.kind == Kind::Http)
                .map(|t| t.progress.rate.0)
                .sum(),
        );
        let mut changed = false;
        for i in 0..self.tasks.len() {
            let task = &self.tasks[i];
            if !task.running() || task.kind != Kind::Http || task.progress.path.is_none() {
                continue;
            }
            let held = self.held(i);
            let link_capacity = self.link_capacity;
            let task = &mut self.tasks[i];
            let p = &task.progress;
            let disk_wait = task.history.disk_share(now, p.disk_wait, p.connections);
            let signals = Signals {
                rate: p.rate,
                connections: p.connections,
                max_connections: task.max_connections,
                lanes: p.segments.iter().filter(|s| s.owner.is_some()).map(|s| s.rate).collect(),
                throttle: p.throttle,
                held,
                total,
                link_capacity,
                rtt: p.rtt,
                disk_wait,
                culls: p.culls.iter().filter(|c| now.duration_since(c.at) < Duration::from_secs(20)).count(),
            };
            let warm = task.started.is_some_and(|t| now.duration_since(t) >= WARMING);
            if held.is_some() || p_throttled(&signals) {
                task.history.clear();
            } else if warm {
                task.history.record(now, signals.rate, signals.connections);
            }
            let verdict = if warm || held.is_some() { diag::diagnose(&signals, &task.history) } else { None };
            if verdict.as_ref().map(|d| d.bottleneck) != task.diagnosis.as_ref().map(|d| d.bottleneck) {
                changed = true;
            }
            task.diagnosis = verdict;
        }
        changed
    }

    /// Starts or stops the latency probe and points it at the top running download's server.
    fn upkeep_polite(&mut self) {
        let target = self.settings.polite.enabled.then(|| self.polite_target()).flatten();
        self.polite_target.lock().unwrap_or_else(PoisonError::into_inner).clone_from(&target);
        match (&self.prober, self.settings.polite.enabled) {
            (None, true) => {
                self.prober = Some(polite::watch(
                    Arc::clone(&self.config.latency),
                    Arc::clone(&self.polite_target),
                    self.config.probe_every,
                    self.events.clone(),
                ));
            }
            (Some(prober), false) => {
                prober.abort();
                self.prober = None;
                if self.polite.reset() {
                    self.share_limit();
                }
            }
            _ => {}
        }
        let watch_user = self.settings.polite.enabled && self.settings.polite.when_active;
        match (&self.idler, watch_user) {
            (None, true) => {
                self.idler = Some(polite::watch_idle(
                    Arc::clone(&self.config.system),
                    Arc::clone(&self.polite_target),
                    self.config.probe_every,
                    self.events.clone(),
                ));
            }
            (Some(idler), false) => {
                idler.abort();
                self.idler = None;
                if self.polite.forget_user() {
                    self.share_limit();
                }
            }
            _ => {}
        }
    }

    fn polite_target(&self) -> Option<(String, u16)> {
        let task = self
            .run_order()
            .into_iter()
            .map(|i| &self.tasks[i])
            .find(|t| t.running() && t.kind == Kind::Http)?;
        let url = url::Url::parse(&task.record.url).ok()?;
        Some((fetch::host(&task.record.url)?, url.port_or_known_default()?))
    }

    /// The user's idle time, from polite mode's watch.
    pub(super) fn user_idle(&mut self, idle: Option<Duration>) {
        let polite = &self.settings.polite;
        if !(polite.enabled && polite.when_active) {
            return;
        }
        let threshold = Duration::from_secs(u64::from(polite.idle_after_s.max(1)));
        let rate = Rate(self.tasks.iter().filter(|t| t.running()).map(|t| t.progress.rate.0).sum());
        if self.polite.idle(idle, threshold, rate) {
            tracing::debug!(cap = ?self.polite.cap(), ?idle, "polite mode: user activity");
            self.share_limit();
        }
    }

    /// A round trip from polite mode's probe.
    pub(super) fn latency(&mut self, rtt: Duration) {
        let rate = Rate(self.tasks.iter().filter(|t| t.running()).map(|t| t.progress.rate.0).sum());
        let rise = Duration::from_millis(u64::from(self.settings.polite.rise_ms.max(1)));
        if self.settings.polite.enabled && self.polite.sample(rtt, rate, rise, Instant::now()) {
            tracing::debug!(cap = ?self.polite.cap(), ?rtt, "polite mode");
            self.share_limit();
        }
    }
}

fn p_throttled(s: &Signals) -> bool {
    s.throttle.is_some_and(|t| t.resume_at.is_some())
}
