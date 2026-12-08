#![expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "rates are estimates"
)]

use haul_types::Rate;

/// Headroom over the exact rate, so small slowdowns don't miss the deadline.
const HEADROOM: f64 = 1.15;
/// Never pace below this; finishing early beats a crawl.
const FLOOR: Rate = Rate(16 << 10);

/// The rate that finishes `remaining` bytes just before `deadline` (Unix seconds, `now` likewise).
/// `None` (unlimited) when sizes are unknown, the deadline has passed or the link can't keep up.
pub(crate) fn pace(remaining: Option<u64>, now: f64, deadline: u64, link: Option<Rate>) -> Option<Rate> {
    let left = deadline as f64 - now;
    if left <= 0.0 {
        return None;
    }
    let rate = Rate((remaining? as f64 / left * HEADROOM) as u64).max(FLOOR);
    if link.is_some_and(|l| rate >= l) { None } else { Some(rate) }
}

/// The tighter of two optional limits.
pub(crate) fn tighter(a: Option<Rate>, b: Option<Rate>) -> Option<Rate> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paces_to_the_deadline() {
        assert_eq!(pace(Some(100_000_000), 0.0, 100, None), Some(Rate(1_150_000)));
        assert_eq!(pace(Some(0), 0.0, 100, None), Some(FLOOR));
    }

    #[test]
    fn unlimited_when_unknown_late_or_too_fast() {
        assert_eq!(pace(None, 0.0, 100, None), None);
        assert_eq!(pace(Some(1), 100.0, 100, None), None);
        assert_eq!(pace(Some(100_000_000), 0.0, 100, Some(Rate(1_000_000))), None);
    }

    #[test]
    fn tighter_is_min() {
        assert_eq!(tighter(Some(Rate(1)), Some(Rate(2))), Some(Rate(1)));
        assert_eq!(tighter(None, Some(Rate(2))), Some(Rate(2)));
        assert_eq!(tighter(None, None), None);
    }
}
