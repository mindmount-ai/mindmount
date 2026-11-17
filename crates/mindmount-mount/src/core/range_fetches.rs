//! Ranges (and inline files read by range) being fetched right now, joined by every read of
//! the same one.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::content::ContentKey;
use crate::errno::Errno;

/// One range's fetch, shared by the reads that wait for it.
pub(crate) type RangeFetch = tokio::sync::OnceCell<Result<bytes::Bytes, FetchFailure>>;

/// A range or manifest fetch that failed, with the detail a foreground read logs (a
/// read-ahead nobody reads is not an error worth a line).
#[derive(Debug, Clone)]
pub(crate) struct FetchFailure {
    pub errno: Errno,
    pub detail: String,
}

/// The fetches in flight by key, behind one lock that is never held while another is taken.
#[derive(Default)]
pub(crate) struct RangeFetches {
    fetches: Mutex<HashMap<ContentKey, Arc<RangeFetch>>>,
}

impl RangeFetches {
    /// The range's fetch in flight, or a new one that later readers join.
    pub fn join(&self, key: ContentKey) -> Arc<RangeFetch> {
        self.fetches.lock().unwrap().entry(key).or_default().clone()
    }

    /// The range of `fetch` is cached: readers find it there, so the fetch is not joined any
    /// more (unless a newer fetch of the range replaced it).
    pub fn finish(&self, key: &ContentKey, fetch: &Arc<RangeFetch>) {
        let mut fetches = self.fetches.lock().unwrap();
        if fetches
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, fetch))
        {
            fetches.remove(key);
        }
    }

    /// A reader of `fetch` is done with it: it is removed once `settled` (failed, or its range
    /// cached) or once no other reader waits for it (every reader cancelled).
    pub fn leave(&self, key: &ContentKey, fetch: &Arc<RangeFetch>, settled: bool) {
        let mut fetches = self.fetches.lock().unwrap();
        let Some(current) = fetches.get(key) else {
            return;
        };
        // Joiners clone the entry under this lock: the map's reference plus the caller's
        // means nobody else waits.
        let abandoned = !fetch.initialized() && Arc::strong_count(fetch) <= 2;
        if Arc::ptr_eq(current, fetch) && (settled || abandoned) {
            fetches.remove(key);
        }
    }

    /// Ranges whose fetch is still tracked.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn in_flight(&self) -> usize {
        self.fetches.lock().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;

    fn key() -> ContentKey {
        ContentKey::range(Uuid::nil(), 0)
    }

    #[test]
    fn readers_of_one_range_join_one_fetch() {
        let fetches = RangeFetches::default();
        let first = fetches.join(key());
        let second = fetches.join(key());
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(fetches.in_flight(), 1);
    }

    #[test]
    fn an_unsettled_fetch_stays_while_another_reader_waits() {
        let fetches = RangeFetches::default();
        let first = fetches.join(key());
        let second = fetches.join(key());
        fetches.leave(&key(), &first, false);
        assert_eq!(fetches.in_flight(), 1);
        drop(first);
        fetches.leave(&key(), &second, false);
        assert_eq!(fetches.in_flight(), 0, "the last reader abandoned it");
    }

    #[test]
    fn a_settled_fetch_is_removed_when_its_reader_leaves() {
        let fetches = RangeFetches::default();
        let first = fetches.join(key());
        let _second = fetches.join(key());
        fetches.leave(&key(), &first, true);
        assert_eq!(fetches.in_flight(), 0);
    }

    #[test]
    fn finishing_an_older_fetch_keeps_the_newer_one() {
        let fetches = RangeFetches::default();
        let older = fetches.join(key());
        fetches.leave(&key(), &older, true);
        let _newer = fetches.join(key());
        fetches.finish(&key(), &older);
        assert_eq!(fetches.in_flight(), 1);
    }
}
