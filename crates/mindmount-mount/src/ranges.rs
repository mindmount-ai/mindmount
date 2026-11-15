//! Byte ranges of a file, as the partial buffer tracks them: the parts it holds and the parts
//! written since its base (large-file writes spec, "The mount: one partial buffer").

use std::collections::BTreeMap;
use std::ops::Range;

/// A set of byte offsets, kept as disjoint ranges: ranges that overlap or touch are joined,
/// so a run of writes side by side is one range, whatever their order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RangeSet {
    /// Start → end (exclusive) of each range; no two overlap or touch.
    ranges: BTreeMap<u64, u64>,
}

impl RangeSet {
    pub fn insert(&mut self, range: Range<u64>) {
        if range.is_empty() {
            return;
        }
        let (mut start, mut end) = (range.start, range.end);
        // Ranges starting at or before `end`, latest first: they join while they reach
        // `start`, and the ranges before the first that does not cannot either.
        let joined: Vec<(u64, u64)> = self
            .ranges
            .range(..=end)
            .rev()
            .take_while(|&(_, &their_end)| their_end >= start)
            .map(|(&their_start, &their_end)| (their_start, their_end))
            .collect();
        for (their_start, their_end) in joined {
            self.ranges.remove(&their_start);
            start = start.min(their_start);
            end = end.max(their_end);
        }
        self.ranges.insert(start, end);
    }

    /// Drops every offset at or past `len` (the file was cut to `len`).
    pub fn cut(&mut self, len: u64) {
        self.ranges.split_off(&len);
        if let Some((_, end)) = self.ranges.iter_mut().next_back() {
            *end = (*end).min(len);
        }
    }

    /// The parts of `range` the set does not hold, in order.
    pub fn missing_in(&self, range: Range<u64>) -> Vec<Range<u64>> {
        let mut missing = Vec::new();
        if range.is_empty() {
            return missing;
        }
        // The range that starts before `range` may reach into it.
        let mut next = match self.ranges.range(..range.start).next_back() {
            Some((_, &end)) => end.max(range.start),
            None => range.start,
        };
        for (&start, &end) in self.ranges.range(range.start..range.end) {
            if start > next {
                missing.push(next..start);
            }
            next = next.max(end);
        }
        if next < range.end {
            missing.push(next..range.end);
        }
        missing
    }

    pub fn clear(&mut self) {
        self.ranges.clear();
    }
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the delta save task is their first caller")
)]
impl RangeSet {
    /// Every offset of `range` is in the set (an empty range always is).
    pub fn covers(&self, range: Range<u64>) -> bool {
        self.missing_in(range).is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = Range<u64>> + '_ {
        self.ranges.iter().map(|(&start, &end)| start..end)
    }

    /// The number of offsets in the set.
    pub fn total(&self) -> u64 {
        self.iter().map(|range| range.end - range.start).sum()
    }
}

#[cfg(test)]
#[expect(
    clippy::single_range_in_vec_init,
    reason = "a list of one range is the expected set, not a range of numbers"
)]
mod tests {
    use super::*;

    /// A case: its name, the ranges it starts from, and the ranges it expects.
    type Case<'a> = (&'a str, &'a [Range<u64>], &'a [Range<u64>]);

    fn set_of(ranges: &[Range<u64>]) -> RangeSet {
        let mut set = RangeSet::default();
        for range in ranges {
            set.insert(range.clone());
        }
        set
    }

    fn listed(set: &RangeSet) -> Vec<Range<u64>> {
        set.iter().collect()
    }

    #[test]
    fn overlapping_and_touching_ranges_merge() {
        let cases: [Case<'_>; 7] = [
            ("one range", &[2..5], &[2..5]),
            ("an empty range is nothing", &[3..3], &[]),
            ("apart", &[0..2, 5..8], &[0..2, 5..8]),
            ("touching", &[0..2, 2..4], &[0..4]),
            ("touching, inserted in reverse", &[2..4, 0..2], &[0..4]),
            ("one spans three", &[0..1, 3..4, 6..7, 0..7], &[0..7]),
            ("overlap at both ends", &[0..3, 5..9, 2..6], &[0..9]),
        ];
        for (name, inserted, expected) in cases {
            let set = set_of(inserted);
            assert_eq!(listed(&set), expected, "{name}");
            let total: u64 = expected.iter().map(|r| r.end - r.start).sum();
            assert_eq!(set.total(), total, "{name}");
        }
    }

    #[test]
    fn a_cut_drops_everything_at_or_past_it() {
        let cases: [(&str, u64, &[Range<u64>]); 4] = [
            ("inside a range", 6, &[0..2, 4..6]),
            ("at a range's start", 4, &[0..2]),
            ("between ranges", 3, &[0..2]),
            ("past the end", 20, &[0..2, 4..8]),
        ];
        for (name, len, expected) in cases {
            let mut set = set_of(&[0..2, 4..8]);
            set.cut(len);
            assert_eq!(listed(&set), expected, "{name}");
        }
        let mut set = set_of(&[0..2]);
        set.cut(0);
        assert_eq!(set.total(), 0, "a cut to 0 empties it");
    }

    #[test]
    fn missing_parts_are_the_gaps_inside_the_range() {
        let set = set_of(&[2..4, 6..8]);
        let cases: [(Range<u64>, &[Range<u64>]); 7] = [
            (0..10, &[0..2, 4..6, 8..10]),
            (2..4, &[]),
            (3..7, &[4..6]),
            (0..2, &[0..2]),
            (5..5, &[]),
            (7..12, &[8..12]),
            (1..3, &[1..2]),
        ];
        for (range, expected) in cases {
            assert_eq!(set.missing_in(range.clone()), expected, "{range:?}");
        }
        assert_eq!(RangeSet::default().missing_in(1..3), [1..3]);
    }

    #[test]
    fn covers_only_ranges_held_whole() {
        let set = set_of(&[2..4, 4..6]);
        assert!(set.covers(2..6));
        assert!(set.covers(3..5));
        assert!(set.covers(9..9), "an empty range");
        assert!(!set.covers(1..3));
        assert!(!set.covers(5..7));
    }
}
