mod dir;
mod lookup;
mod namespace;
mod own_changes;
mod read;
mod shutdown;
mod write;

pub(crate) use own_changes::{OwnChange, OwnChangeLog};
pub use shutdown::ShutdownReport;

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

use agent_fs_client::{Client, ClientError};
use agent_fs_proto::api::ReadBatchItem;
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;

use crate::attr::{Attr, DirItem, Entry, Ino, Kind, Owner, link_text};
use crate::buffer::{WriteFacts, WriteState};
use crate::config::MountConfig;
use crate::content::{ContentCache, ContentKey};
use crate::errno::{Errno, Op, errno_for, is_not_found};
use crate::inodes::{InodeTable, Origin};
use crate::locks::{InodeGuard, InodeLocks};
use crate::meta::MetaCache;
use crate::names::join_errno;
use crate::notify::KernelNotifier;
use crate::prefetch::{RecursiveDetector, SUBTREE_RETRY_BACKOFF, SubtreeSnapshot};
use crate::remote::{Fresh, Hold, Remote, RequestCounts, RequestKind};
use crate::status::ErrorLog;
use crate::workdir::MountDir;

/// The content cache's folder inside this mount's own work folder.
const CONTENT_DIR_NAME: &str = "content";
/// Write buffers' folder inside this mount's own work folder (Concurrency model rule 5).
const BUFFERS_DIR_NAME: &str = "buffers";
/// Released write handles remembered for `remember_released_write`.
const RECENTLY_RELEASED_WRITES: usize = 64;
/// A `stat` whose answer was outdated by this mount's own change while in flight is sent
/// once more.
const STAT_ATTEMPTS: usize = 2;

/// All behaviour of the mount, without FUSE types. Cheap to clone.
#[derive(Clone)]
pub struct MountCore {
    pub(crate) inner: Arc<Inner>,
}

pub(crate) struct Inner {
    pub config: MountConfig,
    /// This mount's own, locked folder under `config.cache_dir` (Concurrency model rule 5).
    pub work_dir: MountDir,
    pub remote: Remote,
    pub notifier: Arc<dyn KernelNotifier>,
    pub inodes: Mutex<InodeTable>,
    /// Taken while `snapshots` is held (`install_snapshot`); `snapshots` is never taken while
    /// this is held.
    pub meta: Mutex<MetaCache>,
    pub errors: ErrorLog,
    pub next_fh: AtomicU64,
    pub handles: Mutex<HashMap<u64, Handle>>,
    /// Whole versions and range chunks, inside `work_dir` (Concurrency model rule 5).
    pub content: ContentCache,
    pub files: Mutex<HashMap<Ino, FileState>>,
    /// Open directories: the listing taken at `opendir`, paged by `readdir`.
    pub dirs: Mutex<HashMap<u64, Vec<DirItem>>>,
    /// Concurrency model rule 1.
    pub locks: InodeLocks,
    pub detector: Mutex<RecursiveDetector>,
    /// Subtree reads still fresh enough to answer `opendir` (spec "Recursive reads"). Lock
    /// order: this before `meta`, never the reverse.
    pub snapshots: Mutex<Snapshots>,
    /// The last subtree read that failed or was too large.
    pub abandoned_subtree: Mutex<Option<AbandonedSubtree>>,
    /// Roots being read right now: a second walk does not start a duplicate read.
    pub reading_subtrees: Mutex<HashSet<FsPath>>,
    /// Range chunks being fetched right now, joined by every read of the same chunk.
    pub chunk_fetches: Mutex<HashMap<ContentKey, Arc<ChunkFetch>>>,
    /// Roots whose subtree was read with inline content, with the content cache's eviction
    /// count before that read (see `subtree_content_is_cached`).
    pub subtrees_with_content: Mutex<Vec<SubtreeWithContent>>,
    /// Subtree pages requested without content (a test seam for repeat walks).
    pub pages_without_content: AtomicU64,
    /// A background refresh of the root's record is in flight (see `getattr_root`).
    pub refreshing_root: AtomicBool,
    /// Write handles released lately, oldest first (see `remember_released_write`).
    pub released_writes: Mutex<VecDeque<ReleasedWrite>>,
}

pub(crate) struct AbandonedSubtree {
    pub root: FsPath,
    pub at: Instant,
}

pub(crate) struct SubtreeWithContent {
    pub root: FsPath,
    pub evictions_before: u64,
}

pub(crate) struct ReleasedWrite {
    pub fh: u64,
    pub ino: Ino,
}

/// Published subtree reads (spec "Recursive reads").
#[derive(Default)]
pub(crate) struct Snapshots {
    pub published: Vec<Arc<SubtreeSnapshot>>,
}

/// One chunk's fetch, shared by the reads that wait for it.
pub(crate) type ChunkFetch = tokio::sync::OnceCell<Result<bytes::Bytes, ChunkFailure>>;

/// A chunk fetch that failed, with the detail a foreground read logs (a read-ahead nobody
/// reads is not an error worth a line).
#[derive(Debug, Clone)]
pub(crate) struct ChunkFailure {
    pub errno: Errno,
    pub detail: String,
}

/// What a failed request says about the path's metadata record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordOnFailure {
    /// The failure says nothing about the record.
    Keep,
    /// An `ESTALE`: the record named a version that is gone, so the kernel's retry re-stats.
    DropIfStale,
    /// A real `404`: the path is gone.
    DropIfNotFound,
}

/// Per-file facts the mount remembers between opens.
#[derive(Default)]
pub(crate) struct FileState {
    /// ETag of the content this mount last served for the file: the base of a later save.
    pub served_etag: Option<String>,
    /// The whole version whose pages and size the kernel may hold for this inode.
    pub kernel_version: Option<ContentKey>,
    /// The whole version cached on disk for this inode.
    pub cached: Option<CachedWhole>,
    /// This mount's pending changes to the file, shared by every write handle on it
    /// (Concurrency model rules 1 and 3).
    pub write: Option<InstalledWrite>,
}

/// A whole version in the content cache, with its ETag (for If-None-Match).
#[derive(Clone)]
pub(crate) struct CachedWhole {
    pub key: ContentKey,
    pub etag: String,
}

/// A file's write state, with the facts that are read without its lock.
#[derive(Clone)]
pub(crate) struct InstalledWrite {
    pub state: Arc<tokio::sync::Mutex<WriteState>>,
    pub facts: Arc<WriteFacts>,
}

/// Marks a root as being read until dropped, also when the `opendir` is cancelled.
struct ReadingSubtree<'a> {
    core: &'a MountCore,
    root: &'a FsPath,
}

impl Drop for ReadingSubtree<'_> {
    fn drop(&mut self) {
        self.core
            .inner
            .reading_subtrees
            .lock()
            .unwrap()
            .remove(self.root);
    }
}

/// An open file handle.
pub(crate) enum Handle {
    /// `/.agent-fs/errors` or `/.agent-fs/status`: a snapshot rendered at open.
    Virtual(bytes::Bytes),
    Read {
        ino: Ino,
        source: read::ReadSource,
    },
    Write {
        ino: Ino,
        state: Arc<tokio::sync::Mutex<WriteState>>,
        /// Opened with read access too (`O_RDWR`).
        readable: bool,
    },
}

impl MountCore {
    /// Content and write buffers live in this mount's own folder under `config.cache_dir`
    /// (created and locked here, removed when the core is dropped). Nothing else under
    /// `cache_dir` is touched: other mounts may share it (Concurrency model rule 5).
    pub fn new(
        config: MountConfig,
        client: Client,
        notifier: Arc<dyn KernelNotifier>,
    ) -> io::Result<Self> {
        let work_dir = MountDir::create(&config.cache_dir)?;
        let content = ContentCache::new(
            work_dir.path().join(CONTENT_DIR_NAME),
            config.cache_capacity_bytes,
        )?;
        let inner = Inner {
            work_dir,
            remote: Remote::new(client, config.max_in_flight),
            notifier,
            inodes: Mutex::new(InodeTable::new(config.root.clone())),
            meta: Mutex::new(MetaCache::new(config.metadata_freshness)),
            errors: ErrorLog::new(config.error_log_capacity),
            next_fh: AtomicU64::new(1),
            handles: Mutex::new(HashMap::new()),
            content,
            files: Mutex::new(HashMap::new()),
            dirs: Mutex::new(HashMap::new()),
            locks: InodeLocks::default(),
            detector: Mutex::new(RecursiveDetector::new(
                config.recursive_window,
                config.recursive_min_opendirs,
            )),
            snapshots: Mutex::new(Snapshots::default()),
            abandoned_subtree: Mutex::new(None),
            reading_subtrees: Mutex::new(HashSet::new()),
            chunk_fetches: Mutex::new(HashMap::new()),
            subtrees_with_content: Mutex::new(Vec::new()),
            pages_without_content: AtomicU64::new(0),
            refreshing_root: AtomicBool::new(false),
            released_writes: Mutex::new(VecDeque::new()),
            config,
        };
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// This mount's own folder (tests check it is the only thing the mount writes to).
    pub fn work_dir(&self) -> &std::path::Path {
        self.inner.work_dir.path()
    }

    pub(crate) async fn lock_inode(&self, ino: Ino) -> InodeGuard {
        self.inner.locks.lock(ino).await
    }

    pub(crate) async fn lock_inodes(&self, inos: &[Ino]) -> Vec<InodeGuard> {
        self.inner.locks.lock_all(inos).await
    }

    /// Test seam (see `remote::Hold`): requests of `kind` wait until the hold is released.
    pub fn hold_requests(&self, kind: RequestKind) -> Arc<Hold> {
        self.inner.remote.hold(kind)
    }

    /// Test seam (see `remote::Hold`): answers to requests of `kind` wait until the hold is
    /// released.
    pub fn hold_answers(&self, kind: RequestKind) -> Arc<Hold> {
        self.inner.remote.hold_answers(kind)
    }

    pub fn request_counts(&self) -> RequestCounts {
        self.inner.remote.counts()
    }

    /// Test seam: range chunks whose fetch is still tracked.
    pub fn chunk_fetches_in_flight(&self) -> usize {
        self.inner.chunk_fetches.lock().unwrap().len()
    }

    /// Test seam: subtree pages read without inline content (repeat walks).
    pub fn subtree_pages_without_content(&self) -> u64 {
        self.inner.pages_without_content.load(Ordering::Relaxed)
    }

    pub fn error_log_text(&self) -> String {
        self.inner.errors.render()
    }

    pub(crate) fn owner(&self) -> Owner {
        let c = &self.inner.config;
        Owner {
            uid: c.uid,
            gid: c.gid,
            read_only: c.read_only,
        }
    }

    pub(crate) fn path_of(&self, ino: Ino) -> Result<FsPath, Errno> {
        self.inner
            .inodes
            .lock()
            .unwrap()
            .get(ino)
            .map(|i| i.path.clone())
            .ok_or(Errno::ENOENT)
    }

    pub(crate) fn child_path(&self, parent: Ino, name: &str) -> Result<FsPath, Errno> {
        self.path_of(parent)?.join(name).map_err(join_errno)
    }

    /// How long the kernel may keep the attributes this mount reports.
    pub fn attr_ttl(&self) -> std::time::Duration {
        self.inner.config.attr_ttl
    }

    pub(crate) fn entry(&self, attr: Attr) -> Entry {
        Entry {
            attr,
            ttl: self.inner.config.attr_ttl,
        }
    }

    pub(crate) fn new_fh(&self) -> u64 {
        self.inner.next_fh.fetch_add(1, Ordering::Relaxed)
    }

    /// Stores the server's answer to a request sent at `sent_at` (spec "Metadata": newest
    /// answer wins) and returns the attributes of the record that wins, assigning the inode.
    /// An answer older than this mount's own change, with no newer record, is shown but not
    /// stored.
    pub(crate) fn record_meta(
        &self,
        path: &FsPath,
        meta: Fresh<EntryMeta>,
        sent_at: Instant,
    ) -> Attr {
        let winner = self
            .inner
            .meta
            .lock()
            .unwrap()
            .put_at(path.clone(), meta.clone(), sent_at);
        self.attr_of(path, winner.as_ref().unwrap_or(&meta))
    }

    /// The attributes of an entry this mount answers for without a server record: writable,
    /// changed now.
    pub(crate) fn local_attr(&self, ino: Ino, kind: Kind, size: u64) -> Attr {
        Attr::new(ino, kind, size, SystemTime::now(), true, self.owner())
    }

    /// The attributes of a record (assigning the inode), without storing it.
    pub(crate) fn attr_of(&self, path: &FsPath, meta: &EntryMeta) -> Attr {
        let ino = self
            .inner
            .inodes
            .lock()
            .unwrap()
            .ino_for(path, Kind::of(meta));
        let text = meta
            .link_target
            .as_ref()
            .map(|target| link_text(path, target, &self.inner.config.root));
        let mut attr = Attr::from_meta(ino, meta, text.as_deref(), self.owner());
        if let Some(size) = self.size_override(ino) {
            attr.size = size;
        }
        self.inner.inodes.lock().unwrap().remember_attr(attr);
        attr
    }

    /// An unlinked or replaced inode's attributes, from the inode itself (its path names
    /// another file or nothing): the last ones reported, with the size of its buffer.
    pub(crate) fn orphan_attr(&self, ino: Ino) -> Result<Attr, Errno> {
        let (kind, last) = {
            let inodes = self.inner.inodes.lock().unwrap();
            let inode = inodes.get(ino).ok_or(Errno::ENOENT)?;
            (inode.kind, inode.last_attr)
        };
        let mut attr = last.unwrap_or_else(|| self.local_attr(ino, kind, 0));
        attr.ino = ino;
        if let Some(size) = self.size_override(ino) {
            attr.size = size;
        }
        Ok(attr)
    }

    /// Whether `ino` was unlinked or replaced (its handles keep working).
    pub(crate) fn is_orphaned(&self, ino: Ino) -> bool {
        self.inner
            .inodes
            .lock()
            .unwrap()
            .get(ino)
            .is_some_and(|inode| inode.orphaned)
    }

    /// A fresh record, or `stat` (whose answer is stored). `Ok(None)` only for a real `404`.
    /// An answer older than this mount's own change of the path is asked for again once.
    pub(crate) async fn fetch_meta(&self, path: &FsPath) -> Result<Option<EntryMeta>, Errno> {
        if let Some(meta) = self.inner.meta.lock().unwrap().fresh(path).cloned() {
            return Ok(Some(meta));
        }
        for attempt in 1..=STAT_ATTEMPTS {
            let sent_at = Instant::now();
            let answer = match self.inner.remote.stat(path).await {
                Ok(meta) => Some(meta),
                Err(error) if is_not_found(&error) => None,
                Err(error) => {
                    return Err(self.remote_failure(
                        Op::Lookup,
                        path,
                        &error,
                        RecordOnFailure::Keep,
                    ));
                }
            };
            let settled = {
                let mut cache = self.inner.meta.lock().unwrap();
                match answer.clone() {
                    Some(meta) => cache.put_at(path.clone(), meta, sent_at).map(Some),
                    None if cache.absent_at(path, sent_at) => Some(None),
                    None => cache.latest(path).cloned().map(Some),
                }
            };
            match settled {
                Some(result) => return Ok(result),
                None if attempt == STAT_ATTEMPTS => return Ok(answer.map(Fresh::into_inner)),
                None => {}
            }
        }
        unreachable!("the last attempt returns")
    }

    /// Entries that exist only in this mount (local folders, pending creates).
    pub(crate) fn local_entry(&self, path: &FsPath) -> Option<Entry> {
        let (ino, kind) = {
            let inodes = self.inner.inodes.lock().unwrap();
            let ino = inodes.find(path)?;
            let inode = inodes.get(ino)?;
            if inode.origin == Origin::Server {
                return None;
            }
            (ino, inode.kind)
        };
        let size = self.size_override(ino).unwrap_or(0);
        Some(self.entry(self.local_attr(ino, kind, size)))
    }

    /// The size of a file this mount is writing, read without waiting for an upload or load
    /// that holds the state's lock.
    pub(crate) fn size_override(&self, ino: Ino) -> Option<u64> {
        self.live_write(ino).map(|write| write.facts.size())
    }

    /// The file's write state, unless its last save was rejected: a lost state is kept only
    /// by the handles that hold it, and everything else treats the file as not being
    /// written (spec "Lost saves": the buffer is discarded).
    pub(crate) fn write_state(&self, ino: Ino) -> Option<Arc<tokio::sync::Mutex<WriteState>>> {
        self.live_write(ino).map(|write| write.state)
    }

    fn live_write(&self, ino: Ino) -> Option<InstalledWrite> {
        let files = self.inner.files.lock().unwrap();
        let write = files.get(&ino)?.write.as_ref()?;
        (!write.facts.is_lost()).then(|| write.clone())
    }

    /// Makes `state` the file's write state (replacing a lost one) and returns it shared.
    pub(crate) fn install_write(&self, state: WriteState) -> Arc<tokio::sync::Mutex<WriteState>> {
        let ino = state.ino;
        let facts = state.facts();
        let state = Arc::new(tokio::sync::Mutex::new(state));
        self.inner
            .files
            .lock()
            .unwrap()
            .entry(ino)
            .or_default()
            .write = Some(InstalledWrite {
            state: state.clone(),
            facts,
        });
        state
    }

    /// Forgets what this mount remembered about a file that was unlinked or replaced, once
    /// no write state needs it. Its inode number is never handed out again, so nothing else
    /// will ask. Callers hold the file's InodeLock, so no open for write races the check.
    pub(crate) fn forget_orphaned_file(&self, ino: Ino) {
        let orphaned = self
            .inner
            .inodes
            .lock()
            .unwrap()
            .get(ino)
            .is_none_or(|inode| inode.orphaned);
        if !orphaned {
            return;
        }
        let mut files = self.inner.files.lock().unwrap();
        if files.get(&ino).is_some_and(|file| file.write.is_none()) {
            files.remove(&ino);
        }
    }

    /// A write handle was released. A write through it can still arrive (a memory mapping's
    /// pages written back after the last close): it is discarded, and logged once.
    pub(crate) fn remember_released_write(&self, fh: u64, ino: Ino) {
        let mut released = self.inner.released_writes.lock().unwrap();
        if released.len() >= RECENTLY_RELEASED_WRITES {
            released.pop_front();
        }
        released.push_back(ReleasedWrite { fh, ino });
    }

    /// The file of a recently released write handle, forgotten once asked for.
    pub(crate) fn take_released_write(&self, fh: u64) -> Option<Ino> {
        let mut released = self.inner.released_writes.lock().unwrap();
        let position = released.iter().position(|released| released.fh == fh)?;
        released.remove(position).map(|released| released.ino)
    }

    /// Test seam: whether this mount still keeps per-file facts for `ino`.
    pub fn tracks_file_state(&self, ino: Ino) -> bool {
        self.inner.files.lock().unwrap().contains_key(&ino)
    }

    /// The fresh subtree read that covers `path`, if any. Expired reads are dropped here.
    pub(crate) fn fresh_snapshot(&self, path: &FsPath) -> Option<Arc<SubtreeSnapshot>> {
        let freshness = self.inner.config.metadata_freshness;
        let mut snapshots = self.inner.snapshots.lock().unwrap();
        snapshots
            .published
            .retain(|snapshot| snapshot.is_fresh(freshness));
        snapshots
            .published
            .iter()
            .find(|snapshot| snapshot.covers(path))
            .cloned()
    }

    /// `opendir` of `path` just happened: when it completes a recursive walk, reads the
    /// walk's root in one go (unless that read is already fresh or recently failed).
    pub(crate) async fn prefetch_for_walk(&self, path: &FsPath) {
        let walk_root = self
            .inner
            .detector
            .lock()
            .unwrap()
            .observe(path, Instant::now());
        let Some(root) = walk_root else { return };
        if self.fresh_snapshot(path).is_some() || self.subtree_recently_abandoned(&root) {
            return;
        }
        if !self
            .inner
            .reading_subtrees
            .lock()
            .unwrap()
            .insert(root.clone())
        {
            return;
        }
        let _reading = ReadingSubtree {
            core: self,
            root: &root,
        };
        self.read_subtree(&root).await;
    }

    fn subtree_recently_abandoned(&self, root: &FsPath) -> bool {
        self.inner
            .abandoned_subtree
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|abandoned| {
                root.is_same_or_descendant_of(&abandoned.root)
                    && abandoned.at.elapsed() < SUBTREE_RETRY_BACKOFF
            })
    }

    /// Reads everything below `root` (spec "Recursive reads"). Failing is not an error: the
    /// walk goes on listing folder by folder. Each page's inline content goes straight to the
    /// content cache, so only metadata is held while the pages arrive. The snapshot is dated
    /// from before the first request, so its names are never younger than they claim.
    pub(crate) async fn read_subtree(&self, root: &FsPath) {
        let taken = Instant::now();
        let evictions_before = self.inner.content.evictions();
        let with_content = !self.subtree_content_is_cached(root);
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
            if !with_content {
                self.inner
                    .pages_without_content
                    .fetch_add(1, Ordering::Relaxed);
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
                    self.remember_subtree_content(root, evictions_before);
                }
                self.install_snapshot(SubtreeSnapshot::build(
                    root.clone(),
                    root_can_write,
                    items,
                    taken,
                ));
                return;
            };
            cursor = Some(next);
        }
        *self.inner.abandoned_subtree.lock().unwrap() = Some(AbandonedSubtree {
            root: root.clone(),
            at: Instant::now(),
        });
    }

    /// Whether a subtree read may leave content out. Rule: `root` lies inside a subtree read
    /// with inline content, and the content cache has evicted nothing since that read began,
    /// so every file it delivered is still cached. Files whose version changed since are
    /// fetched at open, as usual; unchanged ones open from the cache.
    fn subtree_content_is_cached(&self, root: &FsPath) -> bool {
        let evictions = self.inner.content.evictions();
        let mut read = self.inner.subtrees_with_content.lock().unwrap();
        read.retain(|subtree| subtree.evictions_before == evictions);
        read.iter()
            .any(|subtree| root.is_same_or_descendant_of(&subtree.root))
    }

    fn remember_subtree_content(&self, root: &FsPath, evictions_before: u64) {
        let mut read = self.inner.subtrees_with_content.lock().unwrap();
        read.retain(|subtree| !subtree.root.is_same_or_descendant_of(root));
        read.push(SubtreeWithContent {
            root: root.clone(),
            evictions_before,
        });
    }

    /// Publishes a subtree read. Every change this mount made since the read was sent is
    /// applied to it first (per path, so the rest stays usable); one at or above its root
    /// makes it useless.
    fn install_snapshot(&self, snapshot: SubtreeSnapshot) {
        let freshness = self.inner.config.metadata_freshness;
        let mut snapshots = self.inner.snapshots.lock().unwrap();
        // Read under the snapshots lock: a change logged after this invalidates the read
        // once it is published (`apply_own_change`).
        let changes_since: Vec<FsPath> = self
            .inner
            .meta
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
        snapshots.published.retain(|old| {
            old.is_fresh(freshness) && !old.root.is_same_or_descendant_of(&snapshot.root)
        });
        snapshots.published.push(Arc::new(snapshot));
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

    fn buffers_dir(&self) -> std::path::PathBuf {
        self.inner.work_dir.path().join(BUFFERS_DIR_NAME)
    }

    /// A request about `path` failed: maps the error, drops the path's record when
    /// `record` says the failure proved it wrong, and logs the failure.
    pub(crate) fn remote_failure(
        &self,
        op: Op,
        path: &FsPath,
        error: &ClientError,
        record: RecordOnFailure,
    ) -> Errno {
        let errno = errno_for(error, op);
        let proved_wrong = match record {
            RecordOnFailure::Keep => false,
            RecordOnFailure::DropIfStale => errno == Errno::ESTALE,
            RecordOnFailure::DropIfNotFound => is_not_found(error),
        };
        if proved_wrong {
            self.inner.meta.lock().unwrap().invalidate(path);
        }
        self.log_failure(op, path, errno, &error.to_string())
    }

    /// Records failures worth reading later (spec: errors file and log); returns the errno.
    pub(crate) fn log_failure(&self, op: Op, path: &FsPath, errno: Errno, detail: &str) -> Errno {
        if matches!(
            errno,
            Errno::EIO | Errno::ETIMEDOUT | Errno::ESTALE | Errno::EACCES
        ) {
            self.inner.errors.record(op.label(), path, errno, detail);
        }
        errno
    }
}

#[cfg(test)]
mod tests {
    use agent_fs_client::Auth;

    use crate::notify::RecordingNotifier;

    use super::*;

    /// No request is sent: `remote_failure` only maps, invalidates and logs.
    const UNUSED_SERVER: &str = "http://127.0.0.1:9";

    fn core(cache: &tempfile::TempDir) -> MountCore {
        let config = MountConfig::new(FsPath::root(), cache.path().join("mount"), 1000, 1000);
        let client = Client::new(UNUSED_SERVER, Auth::Bearer("unused".to_owned()));
        MountCore::new(config, client, Arc::new(RecordingNotifier::default())).unwrap()
    }

    fn stale() -> ClientError {
        ClientError::Api {
            status: 412,
            error: None,
        }
    }

    fn not_found() -> ClientError {
        ClientError::Api {
            status: 404,
            error: None,
        }
    }

    /// Whether the path's record survives a failed `Load` under `record`.
    fn record_survives(error: ClientError, record: RecordOnFailure) -> bool {
        let cache = tempfile::tempdir().unwrap();
        let core = core(&cache);
        let path = FsPath::parse("/f").unwrap();
        let meta = Fresh::assumed(EntryMeta::implicit_dir(path.clone(), true));
        core.inner
            .meta
            .lock()
            .unwrap()
            .put_own(path.clone(), meta, Instant::now());
        core.remote_failure(Op::Load, &path, &error, record);
        core.inner.meta.lock().unwrap().latest(&path).is_some()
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

    #[tokio::test]
    async fn a_change_logged_before_a_read_is_installed_is_applied_to_it() {
        let cache = tempfile::tempdir().unwrap();
        let core = core(&cache);
        let taken = Instant::now();
        core.apply_own_change(&FsPath::parse("/tree/a/x").unwrap(), OwnChange::Removed);
        core.install_snapshot(tree_read(taken));
        let tree = FsPath::parse("/tree").unwrap();
        let snapshot = core.fresh_snapshot(&tree).expect("published");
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
        core.install_snapshot(tree_read(taken));
        assert!(
            core.fresh_snapshot(&FsPath::parse("/tree").unwrap())
                .is_none()
        );
    }

    #[tokio::test]
    async fn keep_never_drops_the_record() {
        assert!(record_survives(stale(), RecordOnFailure::Keep));
        assert!(record_survives(not_found(), RecordOnFailure::Keep));
    }

    #[tokio::test]
    async fn drop_if_stale_drops_only_on_a_conflict() {
        assert!(!record_survives(stale(), RecordOnFailure::DropIfStale));
        assert!(record_survives(not_found(), RecordOnFailure::DropIfStale));
    }

    #[tokio::test]
    async fn drop_if_not_found_drops_only_on_a_404() {
        assert!(!record_survives(
            not_found(),
            RecordOnFailure::DropIfNotFound
        ));
        assert!(record_survives(stale(), RecordOnFailure::DropIfNotFound));
    }
}
