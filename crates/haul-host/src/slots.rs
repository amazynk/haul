//! "Auto" downloads at once: start one more while that raises the total speed, hold when it
//! doesn't, try again now and then, and search afresh when the speed falls (a slower network or
//! source). Downloads that are stuck (waiting out a server, or barely moving) don't hold a slot.

use std::time::{Duration, Instant};

pub(crate) const START: usize = 3;
const MIN: usize = 2;
const MAX: usize = 12;
/// Each download ramps its own connections up first; judge the total only after this.
const SETTLE: Duration = Duration::from_secs(8);
/// Rates are averaged over this long.
const WINDOW: Duration = Duration::from_secs(4);
/// One more download stays if the total rises by at least this factor.
const GAIN: f64 = 1.08;
/// While holding with more waiting, try one more this often.
const REPROBE: Duration = Duration::from_secs(60);
/// While holding, search again once a window's total falls below this share of the peak.
const DROP: f64 = 0.6;
/// No more downloads once the total uses this share of the measured link.
const LINK_SHARE: f64 = 0.85;

/// What the main queue's downloads are doing, sampled at the host's balance interval.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Observation {
    /// Running downloads that are moving.
    pub working: usize,
    /// Running downloads waiting out a server or barely moving.
    pub stalled: usize,
    /// A task could start if there were a slot.
    pub waiting: bool,
    /// Bytes per second of the main queue's downloads.
    pub rate: f64,
    /// The link, or one of Haul's own limits, is already full.
    pub saturated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    /// Testing `target` against the `(count, rate)` before it.
    Probe { base: (usize, f64) },
    /// Keeping `target`; `since` is `None` to probe at the first chance.
    Hold { since: Option<Instant>, peak: f64 },
}

#[derive(Debug)]
pub(crate) struct Slots {
    target: usize,
    stalled: usize,
    phase: Phase,
    /// Since when `working == target`.
    settled_at: Option<Instant>,
    /// Start of the current window, the sum of its rates and their count.
    window: Option<(Instant, f64, u32)>,
}

impl Default for Slots {
    fn default() -> Self {
        Self {
            target: START,
            stalled: 0,
            phase: Phase::Hold { since: None, peak: 0.0 },
            settled_at: None,
            window: None,
        }
    }
}

/// The share of the link that counts as full.
pub(crate) fn full(rate: f64, cap: Option<f64>) -> bool {
    cap.is_some_and(|c| c > 0.0 && rate >= c * LINK_SHARE)
}

impl Slots {
    /// Downloads the main queue may run: the working ones plus the stuck ones.
    pub(crate) fn limit(&self) -> usize {
        self.target + self.stalled
    }

    /// Feeds one observation; true when [`Slots::limit`] changed.
    pub(crate) fn update(&mut self, o: Observation, now: Instant) -> bool {
        let before = self.limit();
        self.stalled = o.stalled;
        self.measure(o, now);
        self.limit() != before
    }

    fn measure(&mut self, o: Observation, now: Instant) {
        if o.working != self.target {
            // Too few to fill the slots, or more than wanted until one finishes: not comparable.
            self.settled_at = None;
            self.window = None;
            return;
        }
        let settled = *self.settled_at.get_or_insert(now);
        if now.duration_since(settled) < SETTLE {
            return;
        }
        let (start, sum, n) = self.window.get_or_insert((now, 0.0, 0));
        *sum += o.rate;
        *n += 1;
        if now.duration_since(*start) < WINDOW {
            return;
        }
        let rate = *sum / f64::from(*n);
        self.window = None;
        self.evaluate(rate, o, now);
    }

    fn evaluate(&mut self, rate: f64, o: Observation, now: Instant) {
        let room = o.waiting && !o.saturated && self.target < MAX;
        match self.phase {
            Phase::Probe { base } if rate >= base.1 * GAIN => {
                tracing::debug!(at = self.target, rate, "another download helped");
                if room {
                    self.grow(rate);
                } else {
                    self.phase = Phase::Hold { since: Some(now), peak: rate };
                }
            }
            Phase::Probe { base } => {
                tracing::debug!(back_to = base.0, rate, "another download didn't help");
                self.target = base.0.max(MIN);
                self.settled_at = None;
                self.phase = Phase::Hold { since: Some(now), peak: base.1.max(rate) };
            }
            Phase::Hold { since, peak } => {
                let dropped = rate < peak * DROP;
                let due = since.is_none_or(|s| now.duration_since(s) >= REPROBE);
                if room && (dropped || due) {
                    tracing::debug!(at = self.target, rate, dropped, "trying another download");
                    self.grow(rate);
                } else if dropped || due {
                    // Conditions changed, or it's been a while: compare against now.
                    self.phase = Phase::Hold { since: Some(now), peak: rate };
                } else {
                    self.phase = Phase::Hold { since, peak: peak.max(rate) };
                }
            }
        }
    }

    fn grow(&mut self, rate: f64) {
        self.phase = Phase::Probe { base: (self.target, rate) };
        self.target += 1;
        self.settled_at = None;
    }
}

#[cfg(test)]
#[expect(clippy::cast_precision_loss, reason = "small counts")]
mod tests {
    use super::*;

    /// Runs `slots` for `secs` seconds with a total rate given by `rate(working)`.
    fn run(slots: &mut Slots, at: &mut Instant, secs: u64, waiting: bool, rate: impl Fn(usize) -> f64) {
        for _ in 0..secs * 2 {
            *at += Duration::from_millis(500);
            let working = slots.target;
            slots
                .update(Observation { working, waiting, rate: rate(working), ..Observation::default() }, *at);
        }
    }

    #[test]
    fn grows_while_each_download_adds_speed() {
        let (mut s, mut at) = (Slots::default(), Instant::now());
        // Every source is capped at 1 MB/s: more downloads, more speed, up to the link at 7.
        run(&mut s, &mut at, 300, true, |n| n.min(7) as f64 * 1e6);
        assert_eq!(s.limit(), 7);
    }

    #[test]
    fn holds_when_the_link_is_full() {
        let (mut s, mut at) = (Slots::default(), Instant::now());
        run(&mut s, &mut at, 300, true, |_| 50e6);
        assert_eq!(s.limit(), START);
    }

    #[test]
    fn grows_again_when_the_speed_falls() {
        let (mut s, mut at) = (Slots::default(), Instant::now());
        run(&mut s, &mut at, 120, true, |_| 50e6);
        assert_eq!(s.limit(), START);
        // The sources slow down to 1 MB/s each.
        run(&mut s, &mut at, 200, true, |n| n as f64 * 1e6);
        assert!(s.limit() > START + 2, "{}", s.limit());
    }

    #[test]
    fn nothing_waiting_means_no_probes() {
        let (mut s, mut at) = (Slots::default(), Instant::now());
        run(&mut s, &mut at, 200, false, |n| n as f64 * 1e6);
        assert_eq!(s.limit(), START);
    }

    #[test]
    fn saturated_means_no_probes() {
        let (mut s, mut at) = (Slots::default(), Instant::now());
        for _ in 0..400 {
            at += Duration::from_millis(500);
            let o = Observation { working: s.target, waiting: true, rate: 1e6, saturated: true, stalled: 0 };
            s.update(o, at);
        }
        assert_eq!(s.limit(), START);
    }

    #[test]
    fn stuck_downloads_free_their_slot() {
        let mut s = Slots::default();
        let o = Observation { working: 1, stalled: 2, waiting: true, rate: 1e6, saturated: false };
        assert!(s.update(o, Instant::now()));
        assert_eq!(s.limit(), START + 2);
    }

    #[test]
    fn never_exceeds_the_ceiling() {
        let (mut s, mut at) = (Slots::default(), Instant::now());
        run(&mut s, &mut at, 2000, true, |n| n as f64 * 1e6);
        assert_eq!(s.limit(), MAX);
    }

    #[test]
    fn link_share() {
        assert!(full(90.0, Some(100.0)));
        assert!(!full(50.0, Some(100.0)));
        assert!(!full(50.0, None));
    }
}
