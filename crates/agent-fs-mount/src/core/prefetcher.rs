//! Recursive-walk prefetch (spec "Recursive reads"): a walk spotted from its `opendir`s reads
//! its root's whole subtree in one go, and the published read answers the walk's listings.

use std::collections::HashSet;
#[cfg(any(test, feature = "test-seams"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent_fs_proto::api::ReadBatchItem;
use agent_fs_proto::path::FsPath;

use super::MountCore;
use crate::content::ContentKey;
use crate::meta::MetaCache;
use crate::prefetch::{RecursiveDetector, SUBTREE_RETRY_BACKOFF, SubtreeSnapshot};

/// The prefetch state, behind one lock. Lock order: this, then `meta` (`install`) or a
/// snapshot's `stale` lock; never the reverse, and nothing else while held.
pub(crate) struct SubtreePrefetcher {
    /// A subtree read older than this is expired.
    freshness: Duration,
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
    pub fn new(freshness: Duration, detector: RecursiveDetector) -> Self {
        Self {
            freshness,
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

    /// The fresh subtree read that covers `path`, if any. Expired reads are dropped here.
    pub fn fresh_snapshot(&self, path: &FsPath) -> Option<Arc<SubtreeSnapshot>> {
        let mut state = self.lock();
        state
            .published
            .retain(|snapshot| snapshot.is_fresh(self.freshness));
        state
            .published
            .iter()
            .find(|snapshot| snapshot.covers(path))
            .cloned()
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
    /// makes it useless.
    pub fn install(&self, snapshot: SubtreeSnapshot, meta: &Mutex<MetaCache>) {
        let mut state = self.lock();
        // Read under the prefetch lock: a change logged after this invalidates the read
        // once it is published (`apply_own_change`).
        let changes_since: Vec<FsPath> = meta
            .lock()
            .unwrap()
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
        state.published.retain(|old| {
            old.is_fresh(self.freshness) && !old.root.is_same_or_descendant_of(&snapshot.root)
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

impl MountCore {
    /// `opendir` of `path` just happened: when it completes a recursive walk, reads the
    /// walk's root in one go (unless that read is already fresh or recently failed).
    pub(crate) async fn prefetch_for_walk(&self, path: &FsPath) {
        let prefetcher = &self.inner.prefetcher;
        let Some(root) = prefetcher.observe_opendir(path) else {
            return;
        };
        if prefetcher.fresh_snapshot(path).is_some() || prefetcher.recently_abandoned(&root) {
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
        let taken = Instant::now();
        let evictions_before = self.inner.content.evictions();
        let with_content = !prefetcher.content_is_cached(root, self.inner.content.evictions());
        let inline_max_bytes = if with_content {
            self.inner.config.prefetch_inline_max_bytes
        } else {
            0
        };
        let root_can_write = self
            .inner
            .meta
            .lock()
            .unwrap()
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
                prefetcher.install(snapshot, &self.inner.meta);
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
        let Some((node, version)) = item
            .meta
            .as_ref()
            .and_then(|meta| meta.node_id.zip(meta.version))
        else {
            return;
        };
        let _ = self
            .inner
            .content
            .insert(ContentKey::whole(node, version), content.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use agent_fs_client::{Auth, Client};
    use agent_fs_proto::types::EntryMeta;

    use super::*;
    use crate::config::MountConfig;
    use crate::core::OwnChange;
    use crate::notify::RecordingNotifier;
    use crate::remote::Fresh;

    /// No request is sent: these tests only install and read subtree reads.
    const UNUSED_SERVER: &str = "http://127.0.0.1:9";

    fn core(cache: &tempfile::TempDir) -> MountCore {
        let config = MountConfig::new(FsPath::root(), cache.path().join("mount"), 1000, 1000);
        let client = Client::new(UNUSED_SERVER, Auth::Bearer("unused".to_owned()));
        MountCore::new(config, client, Arc::new(RecordingNotifier::default())).unwrap()
    }

    fn file_item(path: &str) -> Fresh<ReadBatchItem> {
        let path = FsPath::parse(path).unwrap();
        let mut meta = EntryMeta::implicit_dir(path.clone(), true);
        meta.kind = agent_fs_proto::types::NodeKind::File;
        meta.implicit = false;
        Fresh::assumed(ReadBatchItem {
            path,
            meta: Some(meta),
            content: None,
            error: None,
        })
    }

    /// A subtree read of `/tree` sent at `taken`, holding `/tree/a/x` and `/tree/b/y`.
    fn tree_read(taken: Instant) -> SubtreeSnapshot {
        let items = vec![file_item("/tree/a/x"), file_item("/tree/b/y")];
        SubtreeSnapshot::build(FsPath::parse("/tree").unwrap(), true, items, taken)
    }

    fn install(core: &MountCore, snapshot: SubtreeSnapshot) {
        core.inner.prefetcher.install(snapshot, &core.inner.meta);
    }

    #[tokio::test]
    async fn a_change_logged_before_a_read_is_installed_is_applied_to_it() {
        let cache = tempfile::tempdir().unwrap();
        let core = core(&cache);
        let taken = Instant::now();
        core.apply_own_change(&FsPath::parse("/tree/a/x").unwrap(), OwnChange::Removed);
        install(&core, tree_read(taken));
        let tree = FsPath::parse("/tree").unwrap();
        let snapshot = core
            .inner
            .prefetcher
            .fresh_snapshot(&tree)
            .expect("published");
        assert!(
            snapshot
                .children(&FsPath::parse("/tree/a").unwrap())
                .is_none()
        );
        assert!(
            snapshot
                .children(&FsPath::parse("/tree/b").unwrap())
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_read_older_than_a_change_above_its_root_is_not_published() {
        let cache = tempfile::tempdir().unwrap();
        let core = core(&cache);
        let taken = Instant::now();
        let to = FsPath::parse("/moved").unwrap();
        core.apply_own_change(&FsPath::parse("/tree").unwrap(), OwnChange::Moved { to });
        install(&core, tree_read(taken));
        let tree = FsPath::parse("/tree").unwrap();
        assert!(core.inner.prefetcher.fresh_snapshot(&tree).is_none());
    }
}
