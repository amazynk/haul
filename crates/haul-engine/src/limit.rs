#![expect(clippy::cast_precision_loss, reason = "token counts are estimates")]

use std::{
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use haul_types::Rate;
use tokio::{sync::Notify, time::Instant};

/// Tokens may pile up for this long while idle, bounding bursts.
const BURST: Duration = Duration::from_millis(100);
/// A wait within this long means the limit, not the network, sets the pace.
const LIMITING_FOR: Duration = Duration::from_secs(1);
/// How often a wait checks whether a parent's limit changed.
const PARENT_POLL: Duration = Duration::from_millis(200);

/// A token bucket shared by every connection it limits, e.g. all downloads for the global limit.
///
/// Callers are charged after reading and wait off any debt, so the long-run rate is exact and
/// every connection pays for what it took: none is starved.
///
/// Limiters nest: one made [`Limiter::under`] others also charges them, so a task's limit sits
/// under its queue's, which sits under the global one.
#[derive(Debug, Clone, Default)]
pub struct Limiter {
    inner: Arc<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    bucket: Mutex<Bucket>,
    changed: Notify,
    parents: Vec<Limiter>,
    /// Bumped on every rate change.
    epoch: AtomicU64,
    /// Whether a rate is set: lets unlimited reads skip the lock (it's taken on every chunk).
    limited: AtomicBool,
}

#[derive(Debug, Default)]
struct Bucket {
    rate: Option<Rate>,
    /// Negative when callers are in debt.
    tokens: f64,
    at: Option<Instant>,
    waited_at: Option<Instant>,
}

impl Bucket {
    /// Adds the tokens earned since the last charge; returns how many there are now.
    fn refill(&mut self, now: Instant) -> f64 {
        let per_sec = self.rate.map_or(0.0, |r| r.0 as f64);
        let elapsed = self.at.map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
        self.tokens = (self.tokens + per_sec * elapsed.as_secs_f64()).min(per_sec * BURST.as_secs_f64());
        self.at = Some(now);
        self.tokens
    }
}

impl Limiter {
    pub fn new(rate: Option<Rate>) -> Self {
        let limiter = Self::default();
        limiter.set_rate(rate);
        limiter
    }

    /// A limiter that also charges `parents`: bytes wait for whichever is tightest.
    pub fn under(rate: Option<Rate>, parents: Vec<Limiter>) -> Self {
        let limiter = Self { inner: Arc::new(Inner { parents, ..Inner::default() }) };
        limiter.set_rate(rate);
        limiter
    }

    pub fn rate(&self) -> Option<Rate> {
        self.bucket().rate
    }

    /// Changes the limit; `None` or zero is unlimited. Debt carries over to a new rate, so a
    /// limit that changes often is still kept; lifting the limit clears it.
    pub fn set_rate(&self, rate: Option<Rate>) {
        let rate = rate.filter(|r| r.0 > 0);
        {
            let mut b = self.bucket();
            if b.rate == rate {
                return;
            }
            let carried = rate.and(b.rate).map(|_| Instant::now());
            let debt = carried.map_or(0.0, |now| b.refill(now).min(0.0));
            *b = Bucket { rate, tokens: debt, at: carried, waited_at: b.waited_at };
            self.inner.limited.store(rate.is_some(), Ordering::Relaxed);
        }
        self.inner.epoch.fetch_add(1, Ordering::Relaxed);
        self.inner.changed.notify_waiters();
    }

    /// Accounts for `bytes` just received, waiting as long as the limit requires.
    pub async fn acquire(&self, bytes: usize) {
        if !self.any_limited() {
            return;
        }
        let mut epoch = self.epochs();
        let now = Instant::now();
        let mut deadline = now + self.charge_all(bytes, now);
        loop {
            let changed = self.inner.changed.notified();
            tokio::pin!(changed);
            let (seen, now) = (self.epochs(), Instant::now());
            if seen != epoch {
                // A limit changed, here or above. One lifted or raised ends this wait sooner; a
                // lower one counts from the next charge, so a new share is felt at once.
                epoch = seen;
                deadline = deadline.min(now + self.charge_all(0, now));
            }
            if now >= deadline {
                return;
            }
            let until =
                if self.inner.parents.is_empty() { deadline } else { deadline.min(now + PARENT_POLL) };
            tokio::select! {
                () = tokio::time::sleep_until(until) => {}
                () = &mut changed => {}
            }
        }
    }

    /// Whether callers recently had to wait, here or in a parent: throughput is set by a
    /// limit, not the network.
    pub fn limiting(&self) -> bool {
        self.limiting_here() || self.inner.parents.iter().any(Self::limiting)
    }

    /// Whether callers recently waited on this limiter's own rate, not a parent's.
    pub fn limiting_here(&self) -> bool {
        let now = Instant::now();
        self.bucket().waited_at.is_some_and(|t| now.saturating_duration_since(t) < LIMITING_FOR)
    }

    /// Whether this limiter or a parent has a rate set.
    fn any_limited(&self) -> bool {
        self.inner.limited.load(Ordering::Relaxed) || self.inner.parents.iter().any(Self::any_limited)
    }

    /// Charges this limiter and its parents; the longest wait wins.
    fn charge_all(&self, bytes: usize, now: Instant) -> Duration {
        let own = self.charge(bytes, now);
        self.inner.parents.iter().map(|p| p.charge_all(bytes, now)).fold(own, Duration::max)
    }

    /// Changes here or above.
    fn epochs(&self) -> u64 {
        self.inner.epoch.load(Ordering::Relaxed) + self.inner.parents.iter().map(Self::epochs).sum::<u64>()
    }

    /// Charges `bytes`; returns how long the caller must wait.
    fn charge(&self, bytes: usize, now: Instant) -> Duration {
        let mut b = self.bucket();
        let Some(rate) = b.rate else { return Duration::ZERO };
        let per_sec = rate.0 as f64;
        b.tokens = b.refill(now) - bytes as f64;
        if b.tokens >= 0.0 {
            return Duration::ZERO;
        }
        b.waited_at = Some(now);
        Duration::from_secs_f64(-b.tokens / per_sec)
    }

    fn bucket(&self) -> MutexGuard<'_, Bucket> {
        self.inner.bucket.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlimited_never_waits() {
        let l = Limiter::new(None);
        assert_eq!(l.charge(1 << 30, Instant::now()), Duration::ZERO);
        assert!(!l.limiting());
    }

    #[test]
    fn debt_is_paid_in_time() {
        let l = Limiter::new(Some(Rate(1_000_000)));
        let t0 = Instant::now();
        assert_eq!(l.charge(500_000, t0), Duration::from_millis(500));
        // A second caller queues behind the first one's debt.
        assert_eq!(l.charge(500_000, t0), Duration::from_secs(1));
        assert!(l.limiting());
        // After the debt is paid, idle time only builds a small burst.
        let later = t0 + Duration::from_secs(10);
        assert_eq!(l.charge(100_000, later), Duration::ZERO);
        assert!(l.charge(1, later) > Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn holds_rate_across_callers() {
        let l = Limiter::new(Some(Rate(2_000_000)));
        let start = tokio::time::Instant::now();
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let l = l.clone();
            tasks.push(tokio::spawn(async move {
                for _ in 0..100 {
                    l.acquire(16 << 10).await;
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let secs = start.elapsed().as_secs_f64();
        let rate = (4.0 * 100.0 * f64::from(16 << 10)) / secs;
        assert!((rate - 2e6).abs() < 2e6 * 0.05, "{rate}");
    }

    #[tokio::test(start_paused = true)]
    async fn holds_a_rate_that_keeps_changing() {
        let l = Limiter::new(Some(Rate(1_000_000)));
        let nudging = tokio::spawn({
            let l = l.clone();
            async move {
                for rate in [1_100_000, 1_000_000].into_iter().cycle() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    l.set_rate(Some(Rate(rate)));
                }
            }
        });
        let start = tokio::time::Instant::now();
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let l = l.clone();
            tasks.push(tokio::spawn(async move {
                for _ in 0..100 {
                    l.acquire(50_000).await;
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        nudging.abort();
        let rate = (4.0 * 100.0 * 50_000.0) / start.elapsed().as_secs_f64();
        assert!((1e6 * 0.95..1.1e6 * 1.05).contains(&rate), "{rate}");
    }

    #[tokio::test(start_paused = true)]
    async fn children_wait_for_the_tightest() {
        let global = Limiter::new(Some(Rate(1_000_000)));
        let a = Limiter::under(Some(Rate(250_000)), vec![global.clone()]);
        let b = Limiter::under(None, vec![global.clone()]);
        let t0 = Instant::now();
        assert_eq!(a.charge_all(250_000, t0), Duration::from_secs(1), "its own limit is tighter");
        // `a` took a quarter of the global budget too.
        assert_eq!(b.charge_all(750_000, t0), Duration::from_secs(1));
        assert!(b.limiting(), "limited by the parent");
        let start = tokio::time::Instant::now();
        let waiting = tokio::spawn({
            let a = a.clone();
            async move { a.acquire(10_000_000).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        global.set_rate(None);
        a.set_rate(None);
        tokio::time::timeout(Duration::from_secs(1), waiting).await.unwrap().unwrap();
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_child_holds_its_rate() {
        let global = Limiter::new(None);
        let child = Limiter::under(Some(Rate(1_000_000)), vec![global]);
        let start = tokio::time::Instant::now();
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let l = child.clone();
            tasks.push(tokio::spawn(async move {
                for _ in 0..50 {
                    l.acquire(16 << 10).await;
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let rate = (8.0 * 50.0 * f64::from(16 << 10)) / start.elapsed().as_secs_f64();
        assert!((rate - 1e6).abs() < 1e6 * 0.05, "{rate}");
    }

    #[tokio::test(start_paused = true)]
    async fn lifting_a_parent_ends_waits() {
        let global = Limiter::new(Some(Rate(1000)));
        let child = Limiter::under(None, vec![global.clone()]);
        let waiting = tokio::spawn({
            let child = child.clone();
            async move { child.acquire(1_000_000).await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        global.set_rate(None);
        tokio::time::timeout(Duration::from_secs(1), waiting).await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn lifting_the_limit_ends_waits() {
        let l = Limiter::new(Some(Rate(1000)));
        let waiting = tokio::spawn({
            let l = l.clone();
            async move { l.acquire(1_000_000).await }
        });
        tokio::task::yield_now().await;
        l.set_rate(None);
        tokio::time::timeout(Duration::from_secs(1), waiting).await.unwrap().unwrap();
    }
}
