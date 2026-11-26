//! Recursive-walk prefetch (spec "Recursive reads"): a walk spotted from its `opendir`s reads
//! its root's whole subtree in one go, and the published read answers the walk's listings.

use std::collections::HashSet;
#[cfg(any(test, feature = "test-seams"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use mindmount_proto::api::ReadBatchItem;
use mindmount_proto::path::FsPath;

use super::MountCore;
use super::tables::Metadata;
use crate::config::PREFETCH_INLINE_MAX_BYTES;
use crate::content::ContentKey;
use crate::feed::{Asks, Feed, InFlightGuard};
use crate::prefetch::{RecursiveDetector, SUBTREE_RETRY_BACKOFF, SubtreeSnapshot};

/// The prefetch state, behind one lock. Lock order: this, then `meta` (`install`), a
/// snapshot's `stale` lock or the feed's state; never the reverse, and nothing else while held.
pub(crate) struct SubtreePrefetcher {
    /// Whether a subtree read is still valid, per folder: the trust check, with the read's
    /// `taken` time as its request time.
    feed: Arc<Feed>,
    state: Mutex<PrefetchState>,
    /// Subtree pages requested without content (a test seam for repeat walks).
    #[cfg(any(test, feature = "test-seams"))]
    pages_without_content: AtomicU64,
}

struct PrefetchState {
    detector: RecursiveDetector,
    /// Subtree reads still fresh enough to answer `opendir`.
    published: Vec<Arc<SubtreeSnapshot>>,
    /// The last subtree read that failed or was too large.
    abandoned: Option<AbandonedSubtree>,
    /// Roots being read right now: a second walk does not start a duplicate read.
    reading: HashSet<FsPath>,
    /// Roots whose subtree was read with inline content, with the content cache's eviction
    /// count before that read (see `content_is_cached`).
    with_content: Vec<SubtreeWithContent>,
}

struct AbandonedSubtree {
    root: FsPath,
    at: Instant,
}

struct SubtreeWithContent {
    root: FsPath,
    evictions_before: u64,
}

/// Marks a root as being read until dropped, also when the `opendir` is cancelled.
pub(crate) struct ReadingSubtree<'a> {
    prefetcher: &'a SubtreePrefetcher,
    root: FsPath,
}

impl Drop for ReadingSubtree<'_> {
    fn drop(&mut self) {
        self.prefetcher.lock().reading.remove(&self.root);
    }
}

impl SubtreePrefetcher {
    pub fn new(feed: Arc<Feed>, detector: RecursiveDetector) -> Self {
        Self {
            feed,
            state: Mutex::new(PrefetchState {
                detector,
                published: Vec::new(),
                abandoned: None,
                reading: HashSet::new(),
                with_content: Vec::new(),
            }),
            #[cfg(any(test, feature = "test-seams"))]
            pages_without_content: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PrefetchState> {
        self.state.lock().unwrap()
    }

    /// Records an `opendir` of `path`; returns the walk's root once it is a recursive walk.
    pub fn observe_opendir(&self, path: &FsPath) -> Option<FsPath> {
        self.lock().detector.observe(path, Instant::now())
    }

    /// The subtree read that covers the folder `path` and is valid for it, if any. Reads no
    /// longer valid for their root are dropped here.
    pub fn fresh_snapshot(&self, path: &FsPath) -> Option<Arc<SubtreeSnapshot>> {
        let mut state = self.lock();
        let now = Instant::now();
        state
            .published
            .retain(|snapshot| self.is_valid_for(snapshot, &snapshot.root, now));
        state
            .published
            .iter()
            .find(|snapshot| snapshot.covers(path) && self.is_valid_for(snapshot, path, now))
            .cloned()
    }

    /// Whether `snapshot` still answers for `folder`'s entries.
    fn is_valid_for(&self, snapshot: &SubtreeSnapshot, folder: &FsPath, now: Instant) -> bool {
        self.feed
            .validity(&snapshot.facts(), Some(folder), now)
            .is_valid()
    }

    /// A feed line arrived for `folder` (with `below`, about the folder as a whole): published
    /// reads stop answering for it.
    pub fn drop_folder(&self, folder: &FsPath, below: bool) {
        let state = self.lock();
        for snapshot in state
            .published
            .iter()
            .filter(|snapshot| snapshot.covers(folder))
        {
            snapshot.drop_folder(folder, below);
        }
    }

    pub fn recently_abandoned(&self, root: &FsPath) -> bool {
        self.lock().abandoned.as_ref().is_some_and(|abandoned| {
            root.is_same_or_descendant_of(&abandoned.root)
                && abandoned.at.elapsed() < SUBTREE_RETRY_BACKOFF
        })
    }

    /// Marks `root` as being read, unless it already is.
    pub fn start_reading(&self, root: &FsPath) -> Option<ReadingSubtree<'_>> {
        if !self.lock().reading.insert(root.clone()) {
            return None;
        }
        Some(ReadingSubtree {
            prefetcher: self,
            root: root.clone(),
        })
    }

    /// The subtree read of `root` failed or was too large.
    pub fn abandon(&self, root: &FsPath) {
        self.lock().abandoned = Some(AbandonedSubtree {
            root: root.clone(),
            at: Instant::now(),
        });
    }

    /// Whether a subtree read may leave content out. Rule: `root` lies inside a subtree read
    /// with inline content, and the content cache has evicted nothing since that read began
    /// (`evictions` is its count now), so every file it delivered is still cached. Files
    /// whose version changed since are fetched at open, as usual; unchanged ones open from
    /// the cache.
    pub fn content_is_cached(&self, root: &FsPath, evictions: u64) -> bool {
        let mut state = self.lock();
        state
            .with_content
            .retain(|subtree| subtree.evictions_before == evictions);
        state
            .with_content
            .iter()
            .any(|subtree| root.is_same_or_descendant_of(&subtree.root))
    }

    pub fn remember_content(&self, root: &FsPath, evictions_before: u64) {
        let mut state = self.lock();
        state
            .with_content
            .retain(|subtree| !subtree.root.is_same_or_descendant_of(root));
        state.with_content.push(SubtreeWithContent {
            root: root.clone(),
            evictions_before,
        });
    }

    #[cfg(any(test, feature = "test-seams"))]
    pub fn count_page_without_content(&self) {
        self.pages_without_content.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(any(test, feature = "test-seams"))]
    pub fn pages_without_content(&self) -> u64 {
        self.pages_without_content.load(Ordering::Relaxed)
    }

    /// Publishes a subtree read. Every change this mount made since the read was sent is
    /// applied to it first (per path, so the rest stays usable); one at or above its root
    /// makes it useless. Whether a feed line raced the read (`in_flight`) is read under the
    /// prefetch lock: a line marked later finds the read published (`drop_folder`).
    pub fn install(
        &self,
        mut snapshot: SubtreeSnapshot,
        meta: &Metadata,
        in_flight: Option<&InFlightGuard>,
    ) {
        let mut state = self.lock();
        snapshot.raced = in_flight.is_some_and(InFlightGuard::raced);
        // Read under the prefetch lock: a change logged after this invalidates the read
        // once it is published (`apply_own_change`).
        let changes_since: Vec<FsPath> = meta
            .lock()
            .own_changes()
            .changes_since(snapshot.taken())
            .cloned()
            .collect();
        if changes_since
            .iter()
            .any(|path| snapshot.root.is_same_or_descendant_of(path))
        {
            return;
        }
        for path in changes_since.iter().filter(|path| snapshot.covers(path)) {
            snapshot.invalidate(path);
        }
        let now = Instant::now();
        state.published.retain(|old| {
            self.is_valid_for(old, &old.root, now)
                && !old.root.is_same_or_descendant_of(&snapshot.root)
        });
        state.published.push(Arc::new(snapshot));
    }

    /// This mount changed `path`: a subtree read taken before the change would hide it.
    /// A snapshot rooted at or below `path` is dropped; one that covers `path` keeps
    /// answering for every folder the change did not touch.
    pub fn invalidate(&self, path: &FsPath) {
        let mut state = self.lock();
        state
            .published
            .retain(|snapshot| !snapshot.root.is_same_or_descendant_of(path));
        for snapshot in state
            .published
            .iter()
            .filter(|snapshot| snapshot.covers(path))
        {
            snapshot.invalidate(path);
        }
    }
}

/// How the `opendir` that `prefetch_for_walk` observes was answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalkStep {
    /// From a kept listing, with no request.
    KeptListing,
    /// By a request (or a subtree read).
    Listed,
}

impl MountCore {
    /// `opendir` of `path` just happened: when it completes a recursive walk, reads the
    /// walk's root in one go (unless that read is already fresh or recently failed). It reads
    /// nothing while this mount has a delete queued or in flight at or below the root: a delete
    /// walk (`rm -r`) never uses the content, and its folders are gone a moment later, so each
    /// opendir would start the whole read again and wait for it. A read already running goes on.
    ///
    /// An opendir a kept listing answered counts toward the walk too, but starts the read only
    /// when this mount added something under a listed folder at or below the root since that
    /// listing (`RecentListings::added_at_or_below`): those folders would each be listed again.
    /// A walk over an unchanged kept tree sends nothing.
    pub(crate) async fn prefetch_for_walk(&self, path: &FsPath, step: WalkStep) {
        let prefetcher = &self.inner.prefetcher;
        let Some(root) = prefetcher.observe_opendir(path) else {
            return;
        };
        if step == WalkStep::KeptListing && !self.inner.recent_listings.added_at_or_below(&root) {
            return;
        }
        if prefetcher.fresh_snapshot(path).is_some() || prefetcher.recently_abandoned(&root) {
            return;
        }
        if self.inner.group_commit.deletes_at_or_below(&root) {
            return;
        }
        let Some(_reading) = prefetcher.start_reading(&root) else {
            return;
        };
        self.read_subtree(&root).await;
    }

    /// Reads everything below `root` (spec "Recursive reads"). Failing is not an error: the
    /// walk goes on listing folder by folder. Each page's inline content goes straight to the
    /// content cache, so only metadata is held while the pages arrive. The snapshot is dated
    /// from before the first request, so its names are never younger than they claim.
    async fn read_subtree(&self, root: &FsPath) {
        let prefetcher = &self.inner.prefetcher;
        let feed = &self.inner.feed;
        // The read is one use of every folder it finds, begun now (spec "Subscribing").
        let held_cursor = feed.state().held_cursor();
        let in_flight = feed.track(Asks::Subtree(root.clone()));
        let taken = Instant::now();
        let evictions_before = self.inner.content.evictions();
        let with_content = !prefetcher.content_is_cached(root, self.inner.content.evictions());
        let inline_max_bytes = if with_content {
            PREFETCH_INLINE_MAX_BYTES
        } else {
            0
        };
        let root_can_write = self
            .inner
            .meta
            .lock()
            .latest(root)
            .is_none_or(|meta| meta.can_write);
        let mut items = Vec::new();
        let mut cursor = None;
        for _ in 0..self.inner.config.subtree_max_pages {
            #[cfg(any(test, feature = "test-seams"))]
            if !with_content {
                prefetcher.count_page_without_content();
            }
            let page = match self
                .inner
                .remote
                .read_batch_page(root, cursor.take(), inline_max_bytes)
                .await
            {
                Ok(page) => page,
                Err(_) => break,
            };
            let next_cursor = page.next_cursor.clone();
            for item in page.map(|page| page.items) {
                items.push(item.map(|mut item| {
                    self.cache_inline_content(&mut item);
                    item
                }));
            }
            let Some(next) = next_cursor else {
                if with_content {
                    prefetcher.remember_content(root, evictions_before);
                }
                let snapshot = SubtreeSnapshot::build(root.clone(), root_can_write, items, taken);
                {
                    let mut state = feed.state();
                    let now = Instant::now();
                    for folder in snapshot.folders() {
                        state.subscribe_since(folder, held_cursor.as_ref(), now);
                    }
                }
                prefetcher.install(snapshot, &self.inner.meta, Some(&in_flight));
                return;
            };
            cursor = Some(next);
        }
        prefetcher.abandon(root);
    }

    /// Moves a file's inline content into the version-keyed content cache (a failed insert
    /// only means the next open fetches the file).
    fn cache_inline_content(&self, item: &mut ReadBatchItem) {
        let Some(content) = item.content.take() else {
            return;
        };
        let Some(key) = item.meta.as_ref().and_then(ContentKey::whole_of) else {
            return;
        };
        if let Err(error) = self.inner.content.insert(key, content.as_bytes()) {
            tracing::debug!(%error, ?key, "caching inline content failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use mindmount_testkit::p;

    use super::*;
    use crate::core::OwnChange;
    use crate::test_support::{file_item, offline_core};

    /// A subtree read of `/tree` sent at `taken`, holding `/tree/a/x` and `/tree/b/y`.
    fn tree_read(taken: Instant) -> SubtreeSnapshot {
        let items = vec![file_item("/tree/a/x"), file_item("/tree/b/y")];
        SubtreeSnapshot::build(p("/tree"), true, items, taken)
    }

    fn install(core: &MountCore, snapshot: SubtreeSnapshot) {
        core.inner
            .prefetcher
            .install(snapshot, &core.inner.meta, None);
    }

    #[tokio::test]
    async fn a_change_logged_before_a_read_is_installed_is_applied_to_it() {
        let cache = tempfile::tempdir().unwrap();
        let core = offline_core(&cache);
        let taken = Instant::now();
        core.apply_own_change(&p("/tree/a/x"), OwnChange::Removed);
        install(&core, tree_read(taken));
        let tree = p("/tree");
        let snapshot = core
            .inner
            .prefetcher
            .fresh_snapshot(&tree)
            .expect("published");
        assert!(snapshot.children(&p("/tree/a")).is_none());
        assert!(snapshot.children(&p("/tree/b")).is_some());
    }

    #[tokio::test]
    async fn a_read_older_than_a_change_above_its_root_is_not_published() {
        let cache = tempfile::tempdir().unwrap();
        let core = offline_core(&cache);
        let taken = Instant::now();
        let to = p("/moved");
        core.apply_own_change(&p("/tree"), OwnChange::Moved { to });
        install(&core, tree_read(taken));
        let tree = p("/tree");
        assert!(core.inner.prefetcher.fresh_snapshot(&tree).is_none());
    }
}
