//! When a growing table is scanned for stale entries.

use std::time::{Duration, Instant};

/// Entries are not pruned below this many.
pub(crate) const PRUNE_AT: usize = 1024;
/// Above `PRUNE_AT`, a table is pruned when it has doubled since the last prune, or after
/// this long, so a bulk write never scans it on every store.
const PRUNE_INTERVAL: Duration = Duration::from_secs(1);

pub(crate) struct PruneSchedule {
    last_prune: Instant,
    len_after_last_prune: usize,
}

impl PruneSchedule {
    pub(crate) fn new() -> Self {
        Self {
            last_prune: Instant::now(),
            len_after_last_prune: 0,
        }
    }

    /// Whether a table of `len` entries is to be pruned at `now`.
    pub(crate) fn is_due(&self, len: usize, now: Instant) -> bool {
        if len <= PRUNE_AT {
            return false;
        }
        let doubled = len >= self.len_after_last_prune.max(PRUNE_AT) * 2;
        let interval_passed = now.saturating_duration_since(self.last_prune) >= PRUNE_INTERVAL;
        doubled || interval_passed
    }

    /// The table was pruned at `now` and holds `len` entries.
    pub(crate) fn pruned(&mut self, len: usize, now: Instant) {
        self.last_prune = now;
        self.len_after_last_prune = len;
    }
}
