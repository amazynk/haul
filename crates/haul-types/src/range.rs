use serde::{Deserialize, Serialize};

/// Half-open byte interval `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ByteRange {
    start: u64,
    end: u64,
}

impl ByteRange {
    pub const fn new(start: u64, end: u64) -> Option<Self> {
        if start <= end { Some(Self { start, end }) } else { None }
    }

    /// `[0, len)`.
    pub const fn up_to(len: u64) -> Self {
        Self { start: 0, end: len }
    }

    pub const fn start(self) -> u64 {
        self.start
    }

    pub const fn end(self) -> u64 {
        self.end
    }

    pub const fn len(self) -> u64 {
        self.end - self.start
    }

    pub const fn is_empty(self) -> bool {
        self.start == self.end
    }

    pub const fn contains(self, offset: u64) -> bool {
        self.start <= offset && offset < self.end
    }

    /// Splits at the midpoint, or `None` if a half would be shorter than `min`.
    pub const fn split_mid(self, min: u64) -> Option<(Self, Self)> {
        let half = self.len() / 2;
        if half == 0 || half < min {
            return None;
        }
        let mid = self.start + half;
        Some((Self { start: self.start, end: mid }, Self { start: mid, end: self.end }))
    }

    /// Splits at `at`, or `None` unless `start < at < end`.
    pub const fn split_at(self, at: u64) -> Option<(Self, Self)> {
        if self.start < at && at < self.end {
            Some((Self { start: self.start, end: at }, Self { start: at, end: self.end }))
        } else {
            None
        }
    }

    /// HTTP `Range` header value, or `None` for an empty range.
    pub fn to_header(self) -> Option<String> {
        (!self.is_empty()).then(|| format!("bytes={}-{}", self.start, self.end - 1))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn rejects_inverted() {
        assert_eq!(ByteRange::new(5, 4), None);
    }

    #[test]
    fn header_is_inclusive() {
        assert_eq!(ByteRange::up_to(10).to_header().as_deref(), Some("bytes=0-9"));
        assert_eq!(ByteRange::up_to(0).to_header(), None);
    }

    proptest! {
        #[test]
        fn split_covers_exactly(start in 0u64..1 << 40, len in 0u64..1 << 30, min in 0u64..1 << 20) {
            let r = ByteRange::new(start, start + len).unwrap();
            match r.split_mid(min) {
                Some((a, b)) => {
                    prop_assert_eq!(a.start(), r.start());
                    prop_assert_eq!(a.end(), b.start());
                    prop_assert_eq!(b.end(), r.end());
                    prop_assert!(a.len() >= min.max(1) && b.len() >= a.len());
                }
                None => prop_assert!(len / 2 < min.max(1)),
            }
        }
    }
}
