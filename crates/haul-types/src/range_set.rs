use serde::{Deserialize, Serialize};

use crate::ByteRange;

/// Sorted, non-overlapping, non-adjacent set of byte ranges.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeSet {
    ranges: Vec<ByteRange>,
}

impl RangeSet {
    pub const fn new() -> Self {
        Self { ranges: Vec::new() }
    }

    pub fn ranges(&self) -> &[ByteRange] {
        &self.ranges
    }

    /// Total bytes covered.
    pub fn covered(&self) -> u64 {
        self.ranges.iter().map(|r| r.len()).sum()
    }

    pub fn insert(&mut self, range: ByteRange) {
        if range.is_empty() {
            return;
        }
        let first = self.ranges.partition_point(|r| r.end() < range.start());
        let last = self.ranges.partition_point(|r| r.start() <= range.end());
        let merged = self.ranges[first..last].iter().fold(range, |acc, r| {
            ByteRange::new(acc.start().min(r.start()), acc.end().max(r.end())).unwrap_or(acc)
        });
        self.ranges.splice(first..last, [merged]);
    }

    /// Parts of `within` not covered by this set.
    pub fn gaps(&self, within: ByteRange) -> Vec<ByteRange> {
        let mut gaps = Vec::new();
        let mut cursor = within.start();
        for r in &self.ranges {
            if r.end() <= cursor {
                continue;
            }
            if r.start() >= within.end() {
                break;
            }
            gaps.extend(ByteRange::new(cursor, r.start().min(within.end())).filter(|g| !g.is_empty()));
            cursor = r.end();
        }
        gaps.extend(ByteRange::new(cursor, within.end()).filter(|g| !g.is_empty()));
        gaps
    }

    /// Uncovers `range`.
    pub fn remove(&mut self, range: ByteRange) {
        let kept = self.ranges.iter().flat_map(|r| {
            let before = ByteRange::new(r.start(), r.end().min(range.start()));
            let after = ByteRange::new(r.start().max(range.end()), r.end());
            [before, after].into_iter().flatten().filter(|p| !p.is_empty())
        });
        self.ranges = kept.collect();
    }

    /// End of the contiguous run starting at `from`, or `from` if it isn't covered.
    pub fn contiguous_end(&self, from: u64) -> u64 {
        self.ranges.iter().find(|r| r.start() <= from && from < r.end()).map_or(from, |r| r.end())
    }
}

#[cfg(test)]
mod tests {
    use proptest::{collection::vec, prelude::*};

    use super::*;

    fn r(s: u64, e: u64) -> ByteRange {
        ByteRange::new(s, e).unwrap()
    }

    #[test]
    fn removes() {
        let mut set = RangeSet::new();
        set.insert(r(0, 10));
        set.insert(r(20, 30));
        set.remove(r(5, 25));
        assert_eq!(set.ranges(), [r(0, 5), r(25, 30)]);
        set.remove(r(0, 100));
        assert_eq!(set.covered(), 0);
    }

    #[test]
    fn merges_overlapping_and_adjacent() {
        let mut set = RangeSet::new();
        set.insert(r(10, 20));
        set.insert(r(30, 40));
        set.insert(r(20, 25));
        assert_eq!(set.ranges(), [r(10, 25), r(30, 40)]);
        set.insert(r(5, 35));
        assert_eq!(set.ranges(), [r(5, 40)]);
    }

    #[test]
    fn gaps_and_contiguous() {
        let mut set = RangeSet::new();
        set.insert(r(10, 20));
        set.insert(r(30, 40));
        assert_eq!(set.gaps(r(0, 50)), [r(0, 10), r(20, 30), r(40, 50)]);
        assert_eq!(set.gaps(r(12, 35)), [r(20, 30)]);
        assert_eq!(set.contiguous_end(10), 20);
        assert_eq!(set.contiguous_end(25), 25);
    }

    proptest! {
        #[test]
        fn matches_bitmap(inserts in vec((0u64..200, 0u64..40), 0..30)) {
            let mut set = RangeSet::new();
            let mut bits = [false; 240];
            for (s, len) in inserts {
                set.insert(r(s, s + len));
                bits[usize::try_from(s).unwrap()..usize::try_from(s + len).unwrap()].fill(true);
            }
            prop_assert_eq!(set.covered(), bits.iter().filter(|&&b| b).count() as u64);
            for w in set.ranges().windows(2) {
                prop_assert!(w[0].end() < w[1].start());
            }
            let gap_bytes: u64 = set.gaps(r(0, 240)).iter().map(|g| g.len()).sum();
            prop_assert_eq!(gap_bytes + set.covered(), 240);
        }
    }
}
