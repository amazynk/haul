use std::{fmt, time::Duration};

use serde::{Deserialize, Serialize};

/// Throughput in bytes per second.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Rate(pub u64);

impl Rate {
    pub fn measured(bytes: u64, elapsed: Duration) -> Self {
        let nanos = elapsed.as_nanos().max(1);
        let per_sec = u128::from(bytes) * 1_000_000_000 / nanos;
        Self(u64::try_from(per_sec).unwrap_or(u64::MAX))
    }
}

impl fmt::Display for Rate {
    #[expect(clippy::cast_precision_loss, reason = "display only")]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const UNITS: [&str; 5] = ["B/s", "kB/s", "MB/s", "GB/s", "TB/s"];
        let mut value = self.0 as f64;
        let mut unit = 0;
        while value >= 1000.0 && unit < UNITS.len() - 1 {
            value /= 1000.0;
            unit += 1;
        }
        if unit == 0 { write!(f, "{} {}", self.0, UNITS[0]) } else { write!(f, "{value:.1} {}", UNITS[unit]) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures() {
        assert_eq!(Rate::measured(500, Duration::from_millis(250)), Rate(2000));
        assert_eq!(Rate::measured(1, Duration::ZERO), Rate(1_000_000_000));
    }

    #[test]
    fn displays_si() {
        assert_eq!(Rate(999).to_string(), "999 B/s");
        assert_eq!(Rate(6_100_000).to_string(), "6.1 MB/s");
        assert_eq!(Rate(u64::MAX).to_string(), "18446744.1 TB/s");
    }
}
