#![expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "rates are estimates"
)]

use std::time::{Duration, Instant};

use haul_types::Rate;

const WINDOW: Duration = Duration::from_millis(100);
const HALF_LIFE_SECS: f64 = 2.0;

/// Exponentially weighted throughput estimate.
#[derive(Debug, Clone)]
pub(crate) struct Meter {
    started: Instant,
    folded_at: Instant,
    pending: u64,
    total: u64,
    rate: f64,
}

impl Meter {
    pub(crate) fn new(now: Instant) -> Self {
        Self { started: now, folded_at: now, pending: 0, total: 0, rate: 0.0 }
    }

    pub(crate) fn record(&mut self, bytes: u64, now: Instant) {
        self.pending += bytes;
        self.total += bytes;
        self.fold(now);
    }

    /// Call periodically too, so a stalled connection's rate decays.
    pub(crate) fn fold(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.folded_at);
        if elapsed < WINDOW {
            return;
        }
        let secs = elapsed.as_secs_f64();
        let sample = self.pending as f64 / secs;
        let alpha = 1.0 - (-secs * std::f64::consts::LN_2 / HALF_LIFE_SECS).exp();
        // Seed with the first window so young connections aren't judged against zero.
        self.rate =
            if self.folded_at == self.started { sample } else { self.rate + alpha * (sample - self.rate) };
        self.pending = 0;
        self.folded_at = now;
    }

    pub(crate) fn rate(&self) -> Rate {
        Rate(self.rate as u64)
    }

    /// The rate, or for a connection younger than one window, what it has averaged so far.
    pub(crate) fn estimate(&self, now: Instant) -> Rate {
        if self.rate > 0.0 || self.total == 0 {
            return self.rate();
        }
        Rate::measured(self.total, self.age(now).max(Duration::from_millis(1)))
    }

    pub(crate) fn total(&self) -> u64 {
        self.total
    }

    pub(crate) fn age(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.started)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converges_and_decays() {
        let t0 = Instant::now();
        let mut m = Meter::new(t0);
        for i in 1..=100 {
            m.record(100_000, t0 + Duration::from_millis(100 * i));
        }
        assert!((990_000..=1_010_000).contains(&m.rate().0));
        m.fold(t0 + Duration::from_secs(15));
        assert!(m.rate().0 < 250_000);
    }
}
