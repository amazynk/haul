#![expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "rates and counts are estimates"
)]

use std::time::{Duration, Instant};

use haul_types::Rate;

/// Thresholds for the connection controller.
#[derive(Debug, Clone)]
pub struct RampConfig {
    /// After a change, measure once all connections are warm, but wait at least `min_warm`
    /// and at most `warm`.
    pub min_warm: Duration,
    pub warm: Duration,
    /// A measurement ends after `window`, or after `min_window` once each connection
    /// delivered `window_bytes`.
    pub min_window: Duration,
    pub window: Duration,
    pub window_bytes: u64,
    /// Growing is cheap to get wrong, shrinking is not: with a known RTT, anything but growth
    /// waits for a window of `window_rtts` round trips (up to `max_window`), so the loss
    /// sawtooth averages out.
    pub window_rtts: u32,
    pub max_window: Duration,
    /// Keep growing while each step gains at least this factor.
    pub fast_gain: f64,
    /// A step that achieves this share of its ideal (linear) gain grows ×4 next instead of ×2.
    pub linear_share: f64,
    /// Keep a +1 probe if it gains at least this factor.
    pub fine_gain: f64,
    /// Keep a −1 trim if throughput stays above this fraction.
    pub trim_keep: f64,
    pub reprobe_every: Duration,
    /// Slow start inflates early rates, so search again once, this long after the start.
    pub resettle_after: Duration,
    /// While holding, search again if throughput falls below this fraction of its peak.
    pub hold_drop: f64,
    /// Stop growing above this fraction of known link capacity.
    pub link_share: f64,
    /// From this round trip up, new connections spend seconds in slow start, so measured steps
    /// are slow and misleading: the first step multiplies by `far_step` unmeasured instead.
    pub far_rtt: Duration,
    pub far_step: usize,
    /// After the server pushed back, one more connection is allowed this long after the last
    /// pushback, so a temporary limit doesn't hold the count down for good.
    pub throttle_relax: Duration,
}

impl Default for RampConfig {
    fn default() -> Self {
        Self {
            min_warm: Duration::from_millis(150),
            warm: Duration::from_millis(750),
            min_window: Duration::from_millis(300),
            window: Duration::from_secs(1),
            window_bytes: 1 << 20,
            window_rtts: 20,
            max_window: Duration::from_secs(4),
            fast_gain: 1.30,
            linear_share: 0.8,
            fine_gain: 1.05,
            trim_keep: 0.97,
            reprobe_every: Duration::from_secs(15),
            hold_drop: 0.6,
            resettle_after: Duration::from_secs(6),
            link_share: 0.9,
            far_rtt: Duration::from_millis(150),
            far_step: 4,
            throttle_relax: Duration::from_secs(30),
        }
    }
}

/// One controller observation.
#[derive(Debug, Clone, Copy)]
pub struct Sample {
    /// Connections currently able to take work.
    pub active: usize,
    /// Total bytes received so far (monotonic).
    pub received: u64,
    /// Whether another connection would find work.
    pub can_grow: bool,
    /// Every active connection is past slow start.
    pub warm: bool,
    pub link: Option<Rate>,
    pub rtt: Option<Duration>,
    /// A rate limit, not the network, is setting the pace: the link is full for our purposes.
    pub limited: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    /// Multiplying from the seed by `step`.
    Fast { step: usize },
    /// Removing connections that don't contribute.
    Trim,
    /// Holding; probing +1 now and then, or searching again if throughput falls well below `peak`.
    Hold { since: Instant, peak: f64 },
    /// Testing a +1 probe from `Hold`.
    Probe,
}

/// Finds the connection count that maximises a file's throughput, and keeps tracking it.
#[derive(Debug)]
pub struct Ramp {
    cfg: RampConfig,
    target: usize,
    cap: usize,
    /// The configured cap, which `cap` returns to after a server's pushback.
    limit: usize,
    throttled_at: Option<Instant>,
    /// The first round trip seen, which decides on a long-distance start.
    first_rtt: Option<Duration>,
    /// Count and throughput the current step is compared against.
    base: Option<(usize, f64)>,
    phase: Phase,
    settled_at: Option<Instant>,
    mark: Option<(Instant, u64)>,
    fixed: bool,
    /// Best per-connection rate seen in the current search.
    per_conn: f64,
    /// First measurement, and whether the post-slow-start search has happened.
    started: Option<Instant>,
    resettled: bool,
    /// Held by a rate limit; searching starts afresh once it lifts.
    limited: bool,
}

impl Ramp {
    pub fn new(seed: usize, cap: usize, cfg: RampConfig) -> Self {
        let cap = cap.max(1);
        Self {
            cfg,
            target: seed.clamp(1, cap),
            cap,
            limit: cap,
            throttled_at: None,
            first_rtt: None,
            base: None,
            phase: Phase::Fast { step: 2 },
            settled_at: None,
            mark: None,
            fixed: false,
            per_conn: 0.0,
            started: None,
            resettled: false,
            limited: false,
        }
    }

    /// Always `count` connections, unless the server pushes back.
    pub fn fixed(count: usize) -> Self {
        Self { fixed: true, ..Self::new(count, count, RampConfig::default()) }
    }

    pub fn target(&self) -> usize {
        self.target
    }

    /// The count it settled on, ignoring an in-flight probe or trim.
    pub fn best(&self) -> usize {
        self.base.map_or(self.target, |b| b.0)
    }

    /// Server pushed back (429/503/refused). With some connections `working`, that's its limit:
    /// stay there until it has been quiet for `throttle_relax`, then try one more at a time.
    /// With none left working it's a pause, not a limit: start again from one and search
    /// upwards to the configured cap.
    pub fn throttled(&mut self, working: usize, now: Instant) {
        tracing::debug!(working, "throttled");
        if working == 0 {
            self.cap = self.limit;
            self.throttled_at = None;
            self.base = None;
            self.per_conn = 0.0;
            self.change(1, Phase::Fast { step: 2 });
            return;
        }
        self.cap = working;
        self.throttled_at = Some(now);
        self.target = self.target.min(self.cap);
        self.hold(now);
    }

    pub fn update(&mut self, s: Sample, now: Instant) -> usize {
        if !self.fixed && !s.limited && self.far_start(s.rtt) {
            return self.target;
        }
        if self.limit(s.limited) || self.fixed || s.active != self.target {
            self.settled_at = None;
            self.mark = None;
            return self.target;
        }
        let settled = now.duration_since(*self.settled_at.get_or_insert(now));
        let warm = (s.warm && settled >= self.cfg.min_warm) || settled >= self.cfg.warm;
        if !warm && self.mark.is_none() {
            return self.target;
        }
        let (t0, b0) = *self.mark.get_or_insert((now, s.received));
        let elapsed = now.duration_since(t0);
        let enough = s.received - b0 >= self.cfg.window_bytes * s.active as u64;
        if elapsed < self.cfg.window && !(enough && elapsed >= self.cfg.min_window) {
            return self.target;
        }
        let rate = s.received.saturating_sub(b0) as f64 / elapsed.as_secs_f64();
        let long = s.rtt.map_or(Duration::ZERO, |r| (r * self.cfg.window_rtts).min(self.cfg.max_window));
        if elapsed < long && !self.grows(rate, &s) {
            return self.target;
        }
        self.mark = Some((now, s.received));
        self.evaluate(rate, s, now);
        self.target
    }

    /// While a rate limit holds, neither grow (more connections can't help) nor trim (the
    /// measurements say nothing about the server); afterwards search again from here.
    fn limit(&mut self, limited: bool) -> bool {
        if limited && !self.limited {
            tracing::debug!(at = self.target, "rate limited; holding the connection count");
        }
        if self.limited && !limited && !self.fixed {
            self.base = None;
            self.per_conn = 0.0;
            self.change(self.target.min(self.cap), Phase::Fast { step: 2 });
        }
        self.limited = limited;
        limited
    }

    /// Skips ahead once if the first round trip shows a long-distance path.
    fn far_start(&mut self, rtt: Option<Duration>) -> bool {
        let Some(rtt) = rtt.filter(|_| self.first_rtt.is_none()) else { return false };
        self.first_rtt = Some(rtt);
        let to = (self.target * self.cfg.far_step).min(self.cap);
        if rtt < self.cfg.far_rtt || self.started.is_some() || to <= self.target {
            return false;
        }
        tracing::debug!(?rtt, "long round trip: skipping ahead");
        self.change(to, Phase::Fast { step: 2 });
        true
    }

    /// Lets one more connection through once the server has been quiet long enough.
    fn relax(&mut self, now: Instant) {
        let quiet = self.throttled_at.is_some_and(|t| now.duration_since(t) >= self.cfg.throttle_relax);
        if quiet && self.cap < self.limit {
            self.cap += 1;
            self.throttled_at = (self.cap < self.limit).then_some(now);
            tracing::debug!(cap = self.cap, "server quiet; allowing another connection");
        }
    }

    fn can_grow(&self, rate: f64, s: &Sample) -> bool {
        let saturated = s.link.is_some_and(|l| rate >= l.0 as f64 * self.cfg.link_share);
        s.can_grow && !saturated && self.target < self.cap
    }

    fn gain(&self, rate: f64) -> f64 {
        self.base.map_or(f64::INFINITY, |(_, b)| rate / b.max(1.0))
    }

    /// Whether this measurement would add connections.
    fn grows(&self, rate: f64, s: &Sample) -> bool {
        let threshold = match self.phase {
            Phase::Fast { .. } => self.cfg.fast_gain,
            Phase::Probe => self.cfg.fine_gain,
            Phase::Trim | Phase::Hold { .. } => return false,
        };
        self.gain(rate) >= threshold && self.can_grow(rate, s)
    }

    fn evaluate(&mut self, rate: f64, s: Sample, now: Instant) {
        self.relax(now);
        let can_grow = self.can_grow(rate, &s);
        let started = *self.started.get_or_insert(now);
        if !self.resettled && now.duration_since(started) >= self.cfg.resettle_after {
            self.resettled = true;
            if can_grow {
                self.search_again(rate);
                return;
            }
        }
        let gain = self.gain(rate);
        if matches!(self.phase, Phase::Fast { .. }) {
            self.per_conn = self.per_conn.max(rate / self.target as f64);
        }
        match self.phase {
            Phase::Fast { step } if gain >= self.cfg.fast_gain && can_grow => {
                let linear = self.base.is_some() && gain >= step as f64 * self.cfg.linear_share;
                let step = if linear { 4 } else { 2 };
                let per_conn = rate / self.target as f64;
                // With a known link, jump straight to the count that should fill it.
                let next = match s.link {
                    Some(link) => (link.0 as f64 * self.cfg.link_share / per_conn.max(1.0)).ceil() as usize,
                    None => self.target * step,
                };
                self.base = Some((self.target, rate));
                self.change(next.clamp(self.target + 1, self.cap), Phase::Fast { step });
            }
            Phase::Fast { .. } if gain >= self.cfg.fast_gain => {
                // Still scaling but blocked by the cap, the link or lack of work: nothing to trim.
                self.base = Some((self.target, rate));
                self.hold(now);
            }
            Phase::Fast { .. } => {
                // Overshot: jump to the count the best per-connection rate needs, then trim
                // one at a time.
                let best = match self.base {
                    Some(base) if gain < self.cfg.fine_gain => base,
                    _ => (self.target, rate),
                };
                let estimate = (1.1 * best.1 / self.per_conn.max(1.0)).ceil() as usize;
                self.base = Some(best);
                if estimate < best.0 {
                    self.change(estimate.max(1), Phase::Trim);
                } else {
                    self.trim_from(best.0, now);
                }
            }
            Phase::Trim if gain >= self.cfg.trim_keep => {
                self.base = Some((self.target, rate.max(self.base.map_or(0.0, |b| b.1))));
                self.trim_from(self.target, now);
            }
            Phase::Probe if gain >= self.cfg.fine_gain => {
                self.base = Some((self.target, rate));
                if can_grow { self.change(self.target + 1, Phase::Probe) } else { self.hold(now) }
            }
            Phase::Trim | Phase::Probe => {
                self.target = self.base.map_or(self.target, |b| b.0);
                self.hold(now);
            }
            Phase::Hold { since, peak } => {
                self.base = Some((self.target, rate));
                if can_grow && rate < peak * self.cfg.hold_drop {
                    // Conditions changed: search again rather than creep up one at a time.
                    self.search_again(rate);
                } else if can_grow && now.duration_since(since) >= self.cfg.reprobe_every {
                    self.change(self.target + 1, Phase::Probe);
                } else {
                    self.phase = Phase::Hold { since, peak: peak.max(rate) };
                }
            }
        }
    }

    /// Doubles from the current count, measured against `rate`.
    fn search_again(&mut self, rate: f64) {
        self.base = Some((self.target, rate));
        self.per_conn = rate / self.target as f64;
        self.change((self.target * 2).min(self.cap), Phase::Fast { step: 2 });
    }

    fn trim_from(&mut self, count: usize, now: Instant) {
        if count > 1 {
            self.change(count - 1, Phase::Trim);
        } else {
            self.target = count;
            self.hold(now);
        }
    }

    fn change(&mut self, target: usize, phase: Phase) {
        tracing::debug!(from = self.target, to = target, ?phase, base = ?self.base, "connection target");
        self.target = target;
        self.phase = phase;
        self.settled_at = None;
        self.mark = None;
    }

    fn hold(&mut self, now: Instant) {
        self.phase = Phase::Hold { since: now, peak: 0.0 };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: f64 = 1_000_000.0;
    const TICK: Duration = Duration::from_millis(100);

    /// Runs the controller against a server delivering `model(connections, second)` bytes/s.
    fn simulate(link: Option<Rate>, secs: u64, model: impl Fn(usize, u64) -> f64) -> (Ramp, Vec<usize>) {
        let mut ramp = Ramp::new(2, 32, RampConfig::default());
        let mut now = Instant::now();
        let mut received = 0.0;
        let mut history = vec![ramp.target()];
        for tick in 0..secs * 10 {
            now += TICK;
            let active = ramp.target();
            received += model(active, tick / 10) * TICK.as_secs_f64();
            #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let sample = Sample {
                active,
                received: received as u64,
                can_grow: true,
                warm: true,
                link,
                rtt: None,
                limited: false,
            };
            let next = ramp.update(sample, now);
            if history.last() != Some(&next) {
                history.push(next);
            }
        }
        (ramp, history)
    }

    fn capped(per_conn: f64, total: f64) -> impl Fn(usize, u64) -> f64 {
        move |n, _| (n as f64 * per_conn).min(total) * MB
    }

    #[test]
    fn finds_server_per_connection_cap() {
        let (ramp, history) = simulate(None, 60, capped(1.0, 5.0));
        assert_eq!(ramp.best(), 5, "history: {history:?}");
        assert_eq!(history[..3], [2, 4, 16], "history: {history:?}");
    }

    #[test]
    fn stays_low_when_one_connection_saturates() {
        let (ramp, history) = simulate(None, 30, capped(50.0, 50.0));
        assert_eq!(ramp.best(), 1, "history: {history:?}");
    }

    #[test]
    fn link_capacity_stops_growth_early() {
        let (ramp, history) = simulate(Some(Rate(3_000_000)), 30, capped(1.0, 3.0));
        assert_eq!(ramp.best(), 3, "history: {history:?}");
        assert_eq!(history[..2], [2, 3], "jumps straight to link / per-connection rate");
    }

    #[test]
    fn grows_again_when_server_improves() {
        let model = |n: usize, sec: u64| (n as f64).min(if sec < 40 { 3.0 } else { 6.0 }) * MB;
        let (ramp, history) = simulate(None, 120, model);
        assert_eq!(ramp.best(), 6, "history: {history:?}");
    }

    #[test]
    fn regrows_soon_after_per_connection_rate_collapses() {
        // Each connection drops from 3 to 1 MB/s at 20 s; the total stays capped at 6.
        let model = |n: usize, sec: u64| (n as f64 * if sec < 20 { 3.0 } else { 1.0 }).min(6.0) * MB;
        let (ramp, history) = simulate(None, 30, model);
        assert_eq!(ramp.best(), 6, "history: {history:?}");
    }

    #[test]
    fn searches_again_after_slow_start() {
        // Slow start: 8 MB/s per connection for 3 s, then 4; the link carries 20. A count
        // trimmed on the early rates keeps 60% of its peak, so only the re-search finds 5.
        let model = |n: usize, sec: u64| (n as f64 * if sec < 3 { 8.0 } else { 4.0 }).min(20.0) * MB;
        let (ramp, history) = simulate(None, 12, model);
        assert!(ramp.best() >= 5, "history: {history:?}");
    }

    #[test]
    fn long_rtt_stretches_window_unless_growing() {
        // 150 ms RTT, and a flat 1 MB/s whatever the count: growth is decided on the usual
        // 1 s window, the overshoot only after 3 s.
        let cfg = RampConfig { far_rtt: Duration::from_secs(1), ..RampConfig::default() };
        let mut ramp = Ramp::new(2, 32, cfg);
        let start = Instant::now();
        let (mut now, mut received, mut changes) = (start, 0, Vec::new());
        while changes.len() < 2 {
            now += TICK;
            received += 100_000;
            let before = ramp.target();
            let sample = Sample {
                active: before,
                received,
                can_grow: true,
                warm: true,
                link: None,
                rtt: Some(Duration::from_millis(150)),
                limited: false,
            };
            if ramp.update(sample, now) != before {
                changes.push(now - start);
            }
        }
        assert!(changes[0] < Duration::from_millis(1500), "grew after {:?}", changes[0]);
        let shrank = changes[1].saturating_sub(changes[0]);
        assert!(shrank >= Duration::from_secs(3), "shrank after {shrank:?}");
    }

    #[test]
    fn rate_limit_holds_then_search_resumes() {
        // 1 MB/s per connection, but a 2 MB/s limit holds for the first 20 s.
        let mut ramp = Ramp::new(2, 32, RampConfig::default());
        let mut now = Instant::now();
        let mut received = 0.0;
        for tick in 0..400_u32 {
            now += TICK;
            let limited = tick < 200;
            let active = ramp.target();
            let rate = if limited { 2.0 } else { active as f64 };
            received += rate * MB * TICK.as_secs_f64();
            #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let sample = Sample {
                active,
                received: received as u64,
                can_grow: true,
                warm: true,
                link: None,
                rtt: None,
                limited,
            };
            ramp.update(sample, now);
            if limited {
                assert_eq!(ramp.target(), 2, "held while limited (tick {tick})");
            }
        }
        assert!(ramp.best() >= 8, "searched again after the limit lifted: {}", ramp.best());
    }

    #[test]
    fn throttle_caps_at_working_count() {
        let mut ramp = Ramp::new(8, 32, RampConfig::default());
        ramp.throttled(2, Instant::now());
        assert_eq!(ramp.target(), 2);
        assert_eq!(ramp.cap, 2);
        ramp.throttled(0, Instant::now());
        assert_eq!((ramp.target(), ramp.cap), (1, 32), "a pause, not a limit of zero");
    }

    #[test]
    fn throttle_cap_relaxes_when_server_is_quiet() {
        // 1 MB/s per connection; only one was allowed at first.
        let mut ramp = Ramp::new(4, 8, RampConfig::default());
        let mut now = Instant::now();
        ramp.throttled(1, now);
        let mut received = 0.0;
        for _ in 0..1200 {
            now += TICK;
            let active = ramp.target();
            received += active as f64 * MB * TICK.as_secs_f64();
            #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let sample = Sample {
                active,
                received: received as u64,
                can_grow: true,
                warm: true,
                link: None,
                rtt: None,
                limited: false,
            };
            ramp.update(sample, now);
        }
        assert!(ramp.best() >= 4, "back up after two quiet minutes: {}", ramp.best());
    }

    #[test]
    fn regrows_after_everything_was_refused() {
        let mut ramp = Ramp::new(4, 16, RampConfig::default());
        let mut now = Instant::now();
        ramp.throttled(0, now);
        assert_eq!(ramp.target(), 1);
        let mut received = 0.0;
        for _ in 0..100 {
            now += TICK;
            let active = ramp.target();
            received += active as f64 * MB * TICK.as_secs_f64();
            #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let sample = Sample {
                active,
                received: received as u64,
                can_grow: true,
                warm: true,
                link: None,
                rtt: None,
                limited: false,
            };
            ramp.update(sample, now);
        }
        assert!(ramp.target() >= 8, "searched upwards again: {}", ramp.target());
    }

    #[test]
    fn long_rtt_skips_ahead_once() {
        let sample = |active, rtt| Sample {
            active,
            received: 0,
            can_grow: true,
            warm: false,
            link: None,
            rtt: Some(rtt),
            limited: false,
        };
        let now = Instant::now();
        let mut far = Ramp::new(4, 16, RampConfig::default());
        assert_eq!(far.update(sample(4, Duration::from_millis(250)), now), 16);
        assert_eq!(far.update(sample(16, Duration::from_millis(250)), now), 16);
        let mut near = Ramp::new(4, 16, RampConfig::default());
        assert_eq!(near.update(sample(4, Duration::from_millis(40)), now), 4);
        assert_eq!(near.update(sample(4, Duration::from_millis(400)), now), 4, "only the first RTT counts");
    }
}
