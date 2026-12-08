use std::{
    hash::{BuildHasher as _, RandomState},
    time::{Duration, Instant},
};

use haul_ipc::Retry;

use crate::until::unix_now;

/// How a whole download is tried again after a temporary failure.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub first: Duration,
    /// Each wait doubles up to this.
    pub max_delay: Duration,
    /// Retries in a row without progress before giving up.
    pub max_attempts: u32,
    /// Gives up once failures without progress have gone on this long.
    pub give_up_after: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            first: Duration::from_secs(1),
            max_delay: Duration::from_mins(5),
            max_attempts: 10,
            give_up_after: Duration::from_hours(1),
        }
    }
}

impl RetryPolicy {
    /// Starting to seed again: 30 s, doubling to 10 min, 6 tries within 2 h.
    pub fn seeding() -> Self {
        Self {
            first: Duration::from_secs(30),
            max_delay: Duration::from_mins(10),
            max_attempts: 6,
            give_up_after: Duration::from_hours(2),
        }
    }
}

/// A task waiting to try again.
#[derive(Debug, Clone)]
pub(crate) struct Retrying {
    pub(crate) attempt: u32,
    pub(crate) at: Instant,
    at_unix: u64,
    /// When this run of failures began.
    since: Instant,
    reason: haul_ipc::Msg,
    /// Bytes done when it last failed; progress since resets the count.
    done: u64,
}

impl Retrying {
    /// The next retry after a failure, or `None` to give up.
    pub(crate) fn next(
        previous: Option<&Self>,
        policy: &RetryPolicy,
        reason: haul_ipc::Msg,
        server_wait: Option<Duration>,
        done: u64,
    ) -> Option<Self> {
        let now = Instant::now();
        let streak = previous.filter(|p| done <= p.done);
        let attempt = streak.map_or(1, |p| p.attempt + 1);
        let since = streak.map_or(now, |p| p.since);
        if attempt > policy.max_attempts || now.duration_since(since) > policy.give_up_after {
            return None;
        }
        let backoff = jitter(policy.first.saturating_mul(1 << (attempt - 1).min(20)).min(policy.max_delay));
        // The server knows best when it will be ready, within reason.
        let wait = server_wait.map_or(backoff, |w| w.max(policy.first)).min(policy.give_up_after);
        Some(Self {
            attempt,
            at: now + wait,
            at_unix: unix_now() + wait.as_secs() + u64::from(wait.subsec_nanos() > 0),
            since,
            reason,
            done,
        })
    }

    pub(crate) fn due(&self) -> bool {
        self.at <= Instant::now()
    }

    pub(crate) fn view(&self) -> Retry {
        Retry { attempt: self.attempt, at: self.at_unix, reason: self.reason.clone() }
    }
}

/// ±25%, so many clients failing together don't come back together.
fn jitter(wait: Duration) -> Duration {
    let unit =
        f64::from(u16::try_from(RandomState::new().hash_one(Instant::now()) % 1001).unwrap_or(500)) / 1000.0;
    wait.mul_f64(0.75 + unit / 2.0)
}

#[cfg(test)]
mod tests {
    use haul_ipc::Msg;

    use super::*;

    fn policy() -> RetryPolicy {
        RetryPolicy { max_attempts: 4, ..RetryPolicy::default() }
    }

    #[test]
    fn backs_off_then_gives_up() {
        let p = policy();
        let mut prev: Option<Retrying> = None;
        let mut waits = Vec::new();
        for _ in 0..4 {
            let r = Retrying::next(prev.as_ref(), &p, Msg::text("reset"), None, 0).unwrap();
            waits.push(r.at.duration_since(Instant::now()).as_secs_f64());
            prev = Some(r);
        }
        assert_eq!(prev.as_ref().unwrap().attempt, 4);
        assert!(waits[0] <= 1.3 && waits[3] >= 5.9 && waits[3] <= 10.1, "{waits:?}");
        assert!(Retrying::next(prev.as_ref(), &p, Msg::text("reset"), None, 0).is_none());
        // Progress since the last failure starts a fresh streak.
        let fresh = Retrying::next(prev.as_ref(), &p, Msg::text("reset"), None, 10).unwrap();
        assert_eq!(fresh.attempt, 1);
    }

    #[test]
    fn honours_retry_after_and_caps() {
        let p = RetryPolicy { max_delay: Duration::from_secs(4), max_attempts: 30, ..policy() };
        let r = Retrying::next(None, &p, Msg::text("503"), Some(Duration::from_secs(90)), 0).unwrap();
        assert!(r.at.duration_since(Instant::now()) > Duration::from_secs(89));
        let mut prev = None;
        for _ in 0..12 {
            prev = Retrying::next(prev.as_ref(), &p, Msg::text("x"), None, 0);
        }
        assert!(prev.unwrap().at.duration_since(Instant::now()) <= Duration::from_secs(5));
    }
}
