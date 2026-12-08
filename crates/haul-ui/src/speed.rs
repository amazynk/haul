//! Speed-limit choices shared by the main window's speed menu and Settings.

use haul_types::Rate;

use crate::{i18n::tr, main_window::format};

/// Half the measured link, when it is known.
pub(crate) fn half_link(capacity: Option<Rate>) -> Option<Rate> {
    capacity.map(|c| Rate(c.0 / 2)).filter(|r| r.0 > 0)
}

/// "No limit", "Half link" if the link is known, then `fixed` megabytes per second.
pub(crate) fn choices(capacity: Option<Rate>, fixed: &[u64]) -> Vec<(String, Option<Rate>)> {
    let mut out = vec![(tr!("No limit"), None)];
    if let Some(half) = half_link(capacity) {
        out.push((tr!("Half link"), Some(half)));
    }
    out.extend(fixed.iter().map(|&mb| (tr!("{} MB/s", mb), Some(Rate(mb * 1_000_000)))));
    out
}

/// Which choice is in effect; -1 for a custom limit.
pub(crate) fn index_of(choices: &[(String, Option<Rate>)], limit: Option<Rate>) -> i32 {
    choices.iter().position(|c| c.1 == limit).and_then(|i| i32::try_from(i).ok()).unwrap_or(-1)
}

/// Not a number of megabytes per second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BadLimit;

/// A typed limit in MB/s; empty or zero means none.
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "checked positive and finite")]
pub(crate) fn parse_mb(text: &str) -> Result<Option<Rate>, BadLimit> {
    let text = text.trim().trim_end_matches("MB/s").trim().replace(',', ".");
    if text.is_empty() {
        return Ok(None);
    }
    let mb: f64 = text.parse().ok().filter(|v: &f64| v.is_finite() && *v >= 0.0).ok_or(BadLimit)?;
    let bytes = (mb * 1e6).round() as u64;
    Ok((bytes > 0).then_some(Rate(bytes)))
}

/// A limit as Settings and the detail panel show it in their MB/s fields: "2.5", "10".
#[expect(clippy::cast_precision_loss, reason = "display only")]
pub(crate) fn mb_text(rate: Rate) -> String {
    let mb = rate.0 as f64 / 1e6;
    let places = match mb {
        _ if mb >= 10.0 || mb.fract() == 0.0 => 0,
        _ if mb >= 0.1 => 1,
        _ => 2,
    };
    format::fixed(mb, places)
}

/// "940 Mbit/s · 118 MB/s".
#[expect(clippy::cast_precision_loss, reason = "display only")]
pub(crate) fn capacity(rate: Rate) -> String {
    format!(
        "{} Mbit/s · {} MB/s",
        format::fixed(rate.0 as f64 * 8.0 / 1e6, 0),
        format::fixed(rate.0 as f64 / 1e6, 0)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_link_only_when_measured() {
        assert_eq!(choices(None, &[10]).len(), 2);
        let c = choices(Some(Rate(100_000_000)), &[10, 2]);
        assert_eq!(c[1], ("Half link".into(), Some(Rate(50_000_000))));
        assert_eq!(index_of(&c, Some(Rate(2_000_000))), 3);
        assert_eq!(index_of(&c, None), 0);
        assert_eq!(index_of(&c, Some(Rate(7))), -1);
    }

    #[test]
    fn typed_limits() {
        assert_eq!(parse_mb(" 2,5 MB/s"), Ok(Some(Rate(2_500_000))));
        assert_eq!(parse_mb(""), Ok(None));
        assert_eq!(parse_mb("0"), Ok(None));
        assert_eq!(parse_mb("fast"), Err(BadLimit));
        assert_eq!(parse_mb("-1"), Err(BadLimit));
        assert_eq!(capacity(Rate(117_500_000)), "940 Mbit/s · 118 MB/s");
        assert_eq!(mb_text(Rate(2_500_000)), "2.5");
        assert_eq!(mb_text(Rate(25_000_000)), "25");
        assert_eq!(parse_mb(&mb_text(Rate(40_000))), Ok(Some(Rate(40_000))));
    }
}
