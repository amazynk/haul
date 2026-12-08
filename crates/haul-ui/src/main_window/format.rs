//! Short human-readable numbers, matching the Mission Control mock, with the shown language's
//! decimal separator.

use crate::i18n::{self, tr};

const BYTE_UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];

#[expect(clippy::cast_precision_loss, reason = "display only")]
fn scaled(value: u64) -> (f64, usize) {
    let mut v = value as f64;
    let mut unit = 0;
    while v >= 1000.0 && unit < BYTE_UNITS.len() - 1 {
        v /= 1000.0;
        unit += 1;
    }
    (v, unit)
}

/// `value` with `places` decimals and the language's separator.
pub(crate) fn fixed(value: f64, places: usize) -> String {
    let text = format!("{value:.places$}");
    match i18n::decimal() {
        '.' => text,
        sep => text.replace('.', sep.encode_utf8(&mut [0; 4])),
    }
}

pub(crate) fn bytes(value: u64) -> String {
    let (v, unit) = scaled(value);
    format!("{} {}", fixed(v, usize::from(unit >= 3)), BYTE_UNITS[unit])
}

/// Bytes per second; an em dash when idle.
pub(crate) fn rate(per_sec: u64) -> String {
    if per_sec == 0 {
        return "—".into();
    }
    let (v, unit) = scaled(per_sec);
    format!("{} {}/s", fixed(v, usize::from(v < 10.0 && unit > 0)), BYTE_UNITS[unit])
}

/// Time left at `per_sec`, if it can be known.
pub(crate) fn eta(remaining: u64, per_sec: u64) -> Option<String> {
    if per_sec == 0 || remaining == 0 {
        return None;
    }
    let secs = remaining.div_ceil(per_sec);
    Some(duration(secs))
}

#[expect(clippy::cast_precision_loss, reason = "display only")]
pub(crate) fn duration(secs: u64) -> String {
    match secs {
        0..60 => tr!("{} s", secs),
        60..3600 => tr!("{} min", (secs + 30) / 60),
        _ => tr!("{} h", fixed(secs as f64 / 3600.0, 1)),
    }
}

/// A running time as a clock: "4:05", "1:02:03".
pub(crate) fn clock(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// "49%" in English; German and Spanish put a no-break space before the sign.
pub(crate) fn percent(fraction: f32) -> String {
    let gap = if i18n::current() == "en" { "" } else { "\u{a0}" };
    format!("{:.0}{gap}%", (fraction * 100.0).floor())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(bytes(512), "512 B");
        assert_eq!(bytes(412_000_000), "412 MB");
        assert_eq!(bytes(5_800_000_000), "5.8 GB");
    }

    #[test]
    fn rates() {
        assert_eq!(rate(0), "—");
        assert_eq!(rate(61_000_000), "61 MB/s");
        assert_eq!(rate(9_200_000), "9.2 MB/s");
        assert_eq!(rate(800), "800 B/s");
    }

    #[test]
    fn etas() {
        assert_eq!(eta(100, 0), None);
        assert_eq!(eta(90, 2).as_deref(), Some("45 s"));
        assert_eq!(eta(600, 1).as_deref(), Some("10 min"));
        assert_eq!(eta(5400, 1).as_deref(), Some("1.5 h"));
    }

    #[test]
    fn percents() {
        assert_eq!(percent(0.999), "99%");
        assert_eq!(percent(1.0), "100%");
    }
}
