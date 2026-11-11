//! Range chunks being fetched right now, joined by every read of the same chunk.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::content::ContentKey;
use crate::errno::Errno;

/// One chunk's fetch, shared by the reads that wait for it.
pub(crate) type ChunkFetch = tokio::sync::OnceCell<Result<bytes::Bytes, ChunkFailure>>;

/// A chunk fetch that failed, with the detail a foreground read logs (a read-ahead nobody
/// reads is not an error worth a line).
#[derive(Debug, Clone)]
pub(crate) struct ChunkFailure {
    pub errno: Errno,
    pub detail: String,
}

/// The fetches in flight by chunk, behind one lock that is never held while another is taken.
#[derive(Default)]
pub(crate) struct ChunkFetches {
    fetches: Mutex<HashMap<ContentKey, Arc<ChunkFetch>>>,
}

impl ChunkFetches {
    /// The chunk's fetch in flight, or a new one that later readers join.
    pub fn join(&self, key: ContentKey) -> Arc<ChunkFetch> {
        self.fetches.lock().unwrap().entry(key).or_default().clone()
    }

    /// The chunk of `fetch` is cached: readers find it there, so the fetch is not joined any
    /// more (unless a newer fetch of the chunk replaced it).
    pub fn finish(&self, key: &ContentKey, fetch: &Arc<ChunkFetch>) {
        let mut fetches = self.fetches.lock().unwrap();
        if fetches
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, fetch))
        {
            fetches.remove(key);
        }
    }

    /// A reader of `fetch` is done with it: it is removed once `settled` (failed, or its chunk
    /// cached) or once no other reader waits for it (every reader cancelled).
    pub fn leave(&self, key: &ContentKey, fetch: &Arc<ChunkFetch>, settled: bool) {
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

    /// Chunks whose fetch is still tracked.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn in_flight(&self) -> usize {
        self.fetches.lock().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use mindmount_proto::ids::{NodeId, Version};
    use uuid::Uuid;

    use super::*;

    fn key() -> ContentKey {
        ContentKey::chunk(NodeId::new(Uuid::nil()), Version::new(1), 0)
    }

    #[test]
    fn readers_of_one_chunk_join_one_fetch() {
        let fetches = ChunkFetches::default();
        let first = fetches.join(key());
        let second = fetches.join(key());
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(fetches.in_flight(), 1);
    }

    #[test]
    fn an_unsettled_fetch_stays_while_another_reader_waits() {
        let fetches = ChunkFetches::default();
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
        let fetches = ChunkFetches::default();
        let first = fetches.join(key());
        let _second = fetches.join(key());
        fetches.leave(&key(), &first, true);
        assert_eq!(fetches.in_flight(), 0);
    }

    #[test]
    fn finishing_an_older_fetch_keeps_the_newer_one() {
        let fetches = ChunkFetches::default();
        let older = fetches.join(key());
        fetches.leave(&key(), &older, true);
        let _newer = fetches.join(key());
        fetches.finish(&key(), &older);
        assert_eq!(fetches.in_flight(), 1);
    }
}
