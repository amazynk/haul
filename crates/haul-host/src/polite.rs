//! Polite mode: a `LEDBAT`-style latency watch. When round trips to the server rise above their
//! quiet baseline, someone else needs the connection, so Haul's rate drops; it comes back once
//! they're done. Optionally it also holds back while the user is at the computer, going by how
//! long since the last keyboard or mouse input.

#![expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "rates are estimates"
)]

use std::{
    collections::VecDeque,
    fmt,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use haul_ipc::PoliteState;
use haul_platform::System;
use haul_types::Rate;
use tokio::{sync::mpsc, task::AbortHandle};

use crate::runner::Event;

/// Samples kept for the baseline: the quietest recent round trip.
const BASE_SAMPLES: usize = 120;
/// Never back off below this.
const FLOOR: Rate = Rate(64 << 10);
/// Cuts at most this often, so one cut takes effect before the next.
const CUT_EVERY: Duration = Duration::from_secs(2);
/// Quiet for this long with room to spare: stop holding back.
const RELEASE_AFTER: Duration = Duration::from_secs(10);
/// While the user is active, Haul keeps to this share of the rate it had when they came back.
const ACTIVE_SHARE: f64 = 0.5;

/// Measures the round trip to a host; tests use a fake.
pub trait LatencyProbe: fmt::Debug + Send + Sync {
    fn rtt(&self, host: String, port: u16) -> Pin<Box<dyn Future<Output = Option<Duration>> + Send + '_>>;
}

/// Times a TCP handshake: a SYN round trip, queued behind whatever fills the link.
#[derive(Debug, Default)]
pub struct TcpProbe;

impl LatencyProbe for TcpProbe {
    fn rtt(&self, host: String, port: u16) -> Pin<Box<dyn Future<Output = Option<Duration>> + Send + '_>> {
        Box::pin(async move {
            let started = Instant::now();
            let connect = tokio::net::TcpStream::connect((host.as_str(), port));
            match tokio::time::timeout(Duration::from_secs(3), connect).await {
                Ok(Ok(_)) => Some(started.elapsed()),
                _ => None,
            }
        })
    }
}

/// Where the probe measures to, set by the host as downloads come and go.
pub(crate) type Target = Arc<Mutex<Option<(String, u16)>>>;

/// Probes `target` every `every`, reporting each round trip.
pub(crate) fn watch(
    probe: Arc<dyn LatencyProbe>,
    target: Target,
    every: Duration,
    events: mpsc::UnboundedSender<Event>,
) -> AbortHandle {
    tokio::spawn(async move {
        loop {
            let current = target.lock().unwrap_or_else(PoisonError::into_inner).clone();
            if let Some((host, port)) = current
                && let Some(rtt) = probe.rtt(host, port).await
                && events.send(Event::Latency(rtt)).is_err()
            {
                break;
            }
            tokio::time::sleep(every).await;
        }
    })
    .abort_handle()
}

/// Asks how long the user has been idle every `every` while something downloads (`target` is
/// set), reporting each answer (`None` when the desktop doesn't say). The question blocks, so
/// it's asked off the runtime's threads.
pub(crate) fn watch_idle(
    system: Arc<dyn System>,
    target: Target,
    every: Duration,
    events: mpsc::UnboundedSender<Event>,
) -> AbortHandle {
    tokio::spawn(async move {
        loop {
            if target.lock().unwrap_or_else(PoisonError::into_inner).is_some() {
                let system = Arc::clone(&system);
                let idle = tokio::task::spawn_blocking(move || system.idle_time()).await.ok().flatten();
                if events.send(Event::Idle(idle)).is_err() {
                    break;
                }
            }
            tokio::time::sleep(every).await;
        }
    })
    .abort_handle()
}

/// Decides how much Haul may use from the round trips it sees and whether the user is active.
#[derive(Debug, Default)]
pub(crate) struct Controller {
    samples: VecDeque<Duration>,
    latest: Option<Duration>,
    /// From latency.
    cap: Option<Rate>,
    cut_at: Option<Instant>,
    /// Whether the user is active; `None` when unknown or not watched.
    active: Option<bool>,
    /// While they are.
    active_cap: Option<Rate>,
}

impl Controller {
    /// Takes a round trip with downloads at `rate`; true if the cap changed.
    pub(crate) fn sample(&mut self, rtt: Duration, rate: Rate, rise: Duration, now: Instant) -> bool {
        if self.samples.len() == BASE_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(rtt);
        self.latest = Some(rtt);
        let Some(base) = self.baseline() else { return false };
        let before = self.cap;
        if rtt > base + rise {
            if self.cut_at.is_none_or(|t| now.duration_since(t) >= CUT_EVERY) {
                let from = self.cap.map_or(rate, |c| c.min(rate)).max(FLOOR);
                self.cap = Some(Rate((from.0 as f64 * 0.7) as u64).max(FLOOR));
                self.cut_at = Some(now);
            }
        } else if let Some(cap) = self.cap
            && rtt <= base + rise / 2
        {
            let quiet = self.cut_at.is_none_or(|t| now.duration_since(t) >= RELEASE_AFTER);
            let grown = Rate((cap.0 as f64 * 1.1) as u64 + (32 << 10));
            // Once downloads no longer use what they're allowed, the cap does nothing.
            self.cap = if quiet && rate.0 as f64 * 1.5 < grown.0 as f64 { None } else { Some(grown) };
        }
        self.cap != before
    }

    /// Takes the user's idle time with downloads at `rate`: active below `threshold`, unknown
    /// when `None` (then only latency counts). True if the cap changed.
    pub(crate) fn idle(&mut self, idle: Option<Duration>, threshold: Duration, rate: Rate) -> bool {
        let before = self.cap();
        self.active = idle.map(|d| d < threshold);
        self.active_cap = match (self.active, self.active_cap) {
            (Some(true), Some(cap)) => Some(cap),
            (Some(true), None) => Some(Rate((rate.0 as f64 * ACTIVE_SHARE) as u64).max(FLOOR)),
            _ => None,
        };
        self.cap() != before
    }

    /// Stops watching the user; true if the cap changed.
    pub(crate) fn forget_user(&mut self) -> bool {
        let before = self.cap();
        (self.active, self.active_cap) = (None, None);
        self.cap() != before
    }

    /// The tighter of the latency cap and the user-activity cap.
    pub(crate) fn cap(&self) -> Option<Rate> {
        match (self.cap, self.active_cap) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub(crate) fn reset(&mut self) -> bool {
        let had = self.cap().is_some();
        *self = Self::default();
        had
    }

    pub(crate) fn state(&self) -> PoliteState {
        PoliteState {
            cap: self.cap(),
            baseline_ms: self.baseline().map(ms),
            latest_ms: self.latest.map(ms),
            user_active: self.active,
        }
    }

    fn baseline(&self) -> Option<Duration> {
        // A few samples first, so a busy start doesn't become the baseline.
        (self.samples.len() >= 3).then(|| self.samples.iter().min().copied()).flatten()
    }
}

fn ms(d: Duration) -> u32 {
    u32::try_from(d.as_millis()).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn backs_off_on_latency_then_recovers() {
        let mut c = Controller::default();
        let t0 = Instant::now();
        let rise = 40 * MS;
        let rate = Rate(10_000_000);
        for i in 0..3 {
            assert!(!c.sample(20 * MS, rate, rise, t0 + i * 100 * MS));
        }
        assert!(c.sample(200 * MS, rate, rise, t0 + Duration::from_secs(1)));
        assert_eq!(c.cap(), Some(Rate(7_000_000)));
        assert!(
            !c.sample(200 * MS, rate, rise, t0 + Duration::from_millis(1500)),
            "waits before cutting again"
        );
        assert!(c.sample(200 * MS, Rate(7_000_000), rise, t0 + Duration::from_secs(4)));
        assert_eq!(c.cap(), Some(Rate(4_900_000)));
        assert!(c.sample(25 * MS, Rate(4_900_000), rise, t0 + Duration::from_secs(5)), "grows back");
        assert!(c.cap().unwrap() > Rate(4_900_000));
        // Quiet for long and downloads far under the cap: released.
        let later = t0 + Duration::from_secs(30);
        assert!(c.sample(20 * MS, Rate(1_000_000), rise, later));
        assert_eq!(c.cap(), None);
        assert_eq!(c.state().baseline_ms, Some(20));
    }

    #[test]
    fn holds_back_while_the_user_is_active() {
        let mut c = Controller::default();
        let after = Duration::from_secs(120);
        let rate = Rate(10_000_000);
        assert!(!c.idle(Some(Duration::from_secs(600)), after, rate), "away: nothing changes");
        assert_eq!(c.state().user_active, Some(false));
        assert!(c.idle(Some(Duration::from_secs(3)), after, rate));
        assert_eq!((c.cap(), c.state().user_active), (Some(Rate(5_000_000)), Some(true)));
        assert!(!c.idle(Some(Duration::ZERO), after, Rate(5_000_000)), "kept while still active");
        assert_eq!(c.cap(), Some(Rate(5_000_000)));
        // Latency cuts below it win; the tighter cap applies.
        for _ in 0..3 {
            c.sample(20 * MS, rate, 40 * MS, Instant::now());
        }
        assert!(c.sample(200 * MS, Rate(5_000_000), 40 * MS, Instant::now()));
        assert_eq!(c.cap(), Some(Rate(3_500_000)));
        assert!(!c.idle(Some(Duration::from_secs(300)), after, rate), "the latency cap still holds");
        assert_eq!(c.cap(), Some(Rate(3_500_000)));
        assert!(c.idle(Some(Duration::ZERO), after, Rate(100)));
        assert_eq!(c.cap(), Some(FLOOR), "never below the floor");
        assert!(c.forget_user());
        assert_eq!((c.cap(), c.state().user_active), (Some(Rate(3_500_000)), None));
    }

    #[test]
    fn unknown_idle_time_falls_back_to_latency_alone() {
        let mut c = Controller::default();
        let after = Duration::from_secs(120);
        assert!(c.idle(Some(Duration::ZERO), after, Rate(1_000_000)));
        assert!(c.idle(None, after, Rate(1_000_000)), "unknown: the activity cap goes");
        assert_eq!((c.cap(), c.state().user_active), (None, None));
    }
}
