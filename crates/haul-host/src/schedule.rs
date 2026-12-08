//! When scheduled starts come due.

use haul_ipc::ScheduledStart;

const DAY: u64 = 86_400;

/// The start's first time at or after `from`.
pub(crate) fn next(s: &ScheduledStart, from: u64) -> Option<u64> {
    if s.at >= from {
        return Some(s.at);
    }
    s.daily.then(|| s.at + (from - s.at).div_ceil(DAY) * DAY)
}

/// Whether `s` came due in `(after, now]`.
pub(crate) fn due(s: &ScheduledStart, after: u64, now: u64) -> bool {
    next(s, after + 1).is_some_and(|t| t <= now)
}

/// The next start after `now` that should wake the computer.
pub(crate) fn next_wake(schedule: &[ScheduledStart], now: u64) -> Option<u64> {
    schedule.iter().filter(|s| s.wake).filter_map(|s| next(s, now + 1)).min()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(at: u64, daily: bool, wake: bool) -> ScheduledStart {
        ScheduledStart { at, daily, wake, queue: None }
    }

    #[test]
    fn once_and_daily() {
        assert_eq!(next(&at(100, false, false), 50), Some(100));
        assert_eq!(next(&at(100, false, false), 101), None);
        assert_eq!(next(&at(100, true, false), 101), Some(100 + DAY));
        assert_eq!(next(&at(100, true, false), 100 + 3 * DAY), Some(100 + 3 * DAY));
        assert!(due(&at(100, false, false), 99, 100));
        assert!(!due(&at(100, false, false), 100, 200), "fired already");
        assert!(due(&at(100, true, false), 100 + DAY - 1, 100 + DAY + 5));
    }

    #[test]
    fn earliest_wake() {
        let s = [at(500, false, true), at(300, false, false), at(400, true, true)];
        assert_eq!(next_wake(&s, 0), Some(400));
        assert_eq!(next_wake(&s, 450), Some(500));
        assert_eq!(next_wake(&s, 600), Some(400 + DAY));
    }
}
