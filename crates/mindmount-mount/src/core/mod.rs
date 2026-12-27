mod binding;
mod copy;
mod dir;
mod executable;
mod feed_lines;
mod file_table;
mod group_commit;
mod listings;
mod local_only;
mod lookup;
mod manifests;
mod namespace;
mod own_changes;
mod prefetcher;
mod range_fetches;
mod read;
mod recent_listings;
mod rename_gate;
mod rename_plan;
mod shutdown;
mod tables;
mod virtual_node;
mod write;

pub(crate) use binding::Binding;
pub(crate) use feed_lines::KernelCall;
pub(crate) use file_table::{CachedWhole, FileTable, HandleEpoch, InstalledWrite, KernelCopy};
use group_commit::GroupCommit;
use listings::LastListings;
pub(crate) use local_only::Placement;
pub(crate) use manifests::{Layout, Manifests, Piece};
pub(crate) use own_changes::OwnChange;
pub(crate) use prefetcher::SubtreePrefetcher;
pub(crate) use range_fetches::{FetchFailure, RangeFetch, RangeFetches};
pub(crate) use read::slice_at;
use recent_listings::RecentListings;
use rename_gate::{PathPass, RenameGate};
pub use shutdown::ShutdownReport;
use tables::{HandleTable, Inodes, Metadata};
pub(crate) use virtual_node::VirtualNode;

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Instant, SystemTime};

use mindmount_client::{Client, ClientError};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;

use crate::attr::{Attr, DirItem, Entry, Fh, Ino, Kind, Owner, link_text};
use crate::buffer::WriteState;
use crate::config::{ERROR_LOG_CAPACITY, MountConfig, RECURSIVE_MIN_OPENDIRS, RECURSIVE_WINDOW};
use crate::content::ContentCache;
use crate::errno::{Errno, Op, errno_for, is_not_found};
use crate::feed::{Asks, Feed};
use crate::inodes::{InodeTable, Origin};
use crate::locks::{InodeGuard, InodeLocks};
use crate::meta::{Cached, MetaCache};
use crate::notify::KernelNotifier;
use crate::prefetch::RecursiveDetector;
use crate::remote::{Fresh, Remote, RequestCounts};
#[cfg(any(test, feature = "test-seams"))]
use crate::remote::{Hold, RequestKind};
use crate::status::ErrorLog;
use crate::workdir::MountDir;

/// The content cache's folder inside this mount's own work folder.
const CONTENT_DIR_NAME: &str = "content";
/// Write buffers' folder inside this mount's own work folder (Concurrency model rule 5).
const BUFFERS_DIR_NAME: &str = "buffers";
/// A `stat` whose answer was outdated by this mount's own change while in flight is sent
/// once more.
const STAT_ATTEMPTS: usize = 2;
/// Saves whose ranges are copied into the content cache at the same time; more wait.
const SAVE_WARMS_IN_FLIGHT: usize = 2;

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
    /// The server sent a file's executable flag, so it takes the field in a batch and a move.
    pub server_knows_executable: AtomicBool,
    pub notifier: Arc<dyn KernelNotifier>,
    pub inodes: Inodes,
    pub meta: Metadata,
    pub errors: ErrorLog,
    pub next_fh: AtomicU64,
    pub handles: HandleTable<Handle>,
    /// Whole versions and ranges of chunks, inside `work_dir` (Concurrency model rule 5).
    pub content: ContentCache,
    pub files: FileTable,
    /// Open directories: the listing taken at `opendir`, paged by `readdir`.
    pub dirs: HandleTable<Vec<DirItem>>,
    /// Concurrency model rule 1.
    pub locks: InodeLocks,
    pub range_fetches: RangeFetches,
    /// Manifests of large files' versions (chunked-storage spec, "6. The mount").
    pub manifests: Manifests,
    /// Bounds the saves whose ranges are being copied into the content cache at once.
    pub save_warms: tokio::sync::Semaphore,
    pub prefetcher: SubtreePrefetcher,
    /// A background refresh of the root's record is in flight (see `getattr_root`).
    pub refreshing_root: AtomicBool,
    /// Spec "Lock order": saves and creates below a path being renamed wait for the rename.
    pub renames: RenameGate,
    /// Spec "Mount: group commit": saves after `close` wait here and go in batches.
    pub group_commit: GroupCommit,
    /// Test seam: where the next signature task pauses (`write::SignatureHold`).
    #[cfg(any(test, feature = "test-seams"))]
    pub signature_hold: std::sync::Mutex<Option<Arc<write::SignatureHold>>>,
    /// Spec "The queue in the mount's view": what `rmdir` answers locally from.
    pub listings: LastListings,
    /// Spec "Folder prefetch": recent folder listings and lookup-miss counts.
    pub recent_listings: RecentListings,
    /// Spec "5. The mount": the change feed's state, which every cache's trust check reads.
    pub feed: Arc<Feed>,
}

/// What a failed request says about the path's metadata record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordOnFailure {
    /// The failure says nothing about the record.
    Keep,
    /// A real `404`: the path is gone.
    DropIfNotFound,
}

/// An open file handle. Every payload is shared (`Bytes`, `Arc`), so a clone is cheap: a
/// handle is cloned out of the table and used once the table's lock is gone.
#[derive(Clone)]
pub(crate) enum Handle {
    /// `/.mindmount/errors` or `/.mindmount/status`: a snapshot rendered at open.
    Virtual(bytes::Bytes),
    Read {
        ino: Ino,
        source: read::ReadSource,
        /// When it was opened: a kept error goes only to an older handle.
        opened_at: HandleEpoch,
    },
    Write {
        ino: Ino,
        state: Arc<tokio::sync::Mutex<WriteState>>,
        /// Opened with read access too (`O_RDWR`).
        readable: bool,
        opened_at: HandleEpoch,
    },
    /// A local-only file (spec "Local-only names"): its content in this mount's work folder,
    /// read and written in place, never saved.
    LocalOnly { ino: Ino, file: Arc<std::fs::File> },
}

impl Handle {
    /// The file it is open on; none for a virtual file.
    fn ino(&self) -> Option<Ino> {
        match self {
            Handle::Virtual(_) => None,
            Handle::Read { ino, .. }
            | Handle::Write { ino, .. }
            | Handle::LocalOnly { ino, .. } => Some(*ino),
        }
    }
}

impl MountCore {
    /// Content, write buffers and local-only files live in this mount's own folder under
    /// `config.cache_dir` (created and locked here, removed when the core is dropped).
    /// Nothing else under `cache_dir` is touched: other mounts may share it (Concurrency
    /// model rule 5).
    pub fn new(
        config: MountConfig,
        client: Client,
        notifier: Arc<dyn KernelNotifier>,
    ) -> io::Result<Self> {
        let work_dir = MountDir::create(&config.cache_dir)?;
        std::fs::create_dir(work_dir.path().join(local_only::LOCAL_DIR_NAME))?;
        let content = ContentCache::new(
            work_dir.path().join(CONTENT_DIR_NAME),
            config.cache_capacity_bytes,
        )?;
        let feed = Arc::new(Feed::new(config.metadata_freshness));
        let inner = Inner {
            work_dir,
            remote: Remote::new(client, config.max_in_flight),
            server_knows_executable: AtomicBool::new(false),
            notifier,
            inodes: Inodes::new(InodeTable::new(config.root.clone())),
            meta: Metadata::new(MetaCache::with_feed(
                config.root.clone(),
                Arc::clone(&feed),
                config.note_folder_changes,
            )),
            errors: ErrorLog::new(ERROR_LOG_CAPACITY),
            next_fh: AtomicU64::new(1),
            handles: HandleTable::default(),
            content,
            files: FileTable::default(),
            dirs: HandleTable::default(),
            locks: InodeLocks::default(),
            range_fetches: RangeFetches::default(),
            manifests: Manifests::default(),
            save_warms: tokio::sync::Semaphore::new(SAVE_WARMS_IN_FLIGHT),
            prefetcher: SubtreePrefetcher::new(
                Arc::clone(&feed),
                RecursiveDetector::new(RECURSIVE_WINDOW, RECURSIVE_MIN_OPENDIRS),
            ),
            refreshing_root: AtomicBool::new(false),
            renames: RenameGate::default(),
            group_commit: GroupCommit::default(),
            #[cfg(any(test, feature = "test-seams"))]
            signature_hold: std::sync::Mutex::default(),
            listings: LastListings::default(),
            recent_listings: RecentListings::with_feed(Arc::clone(&feed)),
            feed,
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

    /// A pass for a save or create at `ino`'s path, taken before its InodeLock (spec "Lock
    /// order"): it waits while a rename at or above that path is in flight. A rename may move
    /// the inode during the wait, so the pass is taken again until it names the inode's
    /// current path. An orphan or a virtual node is never uploaded and needs none.
    pub(crate) async fn pass_for(&self, ino: Ino) -> Result<Option<PathPass>, Errno> {
        loop {
            let path = match self.binding(ino) {
                Binding::Live { path, .. } => path,
                Binding::Orphaned | Binding::Virtual(_) => return Ok(None),
                Binding::Unknown => return Err(Errno::ENOENT),
            };
            let pass = self.inner.renames.pass(&path).await;
            if self.path_of(ino).is_ok_and(|now| now == path) {
                return Ok(Some(pass));
            }
        }
    }

    /// A pass for a change of `parent`'s child `name` (an `unlink`), taken before its mount
    /// file lock (spec "Lock order"): no entry at or below a rename root joins the queue
    /// while the rename runs. Taken again until it names the child's current path.
    pub(crate) async fn pass_for_child(
        &self,
        parent: Ino,
        name: &str,
    ) -> Result<(PathPass, FsPath), Errno> {
        loop {
            let path = self.child_path(parent, name)?;
            let pass = self.inner.renames.pass(&path).await;
            if self.child_path(parent, name).is_ok_and(|now| now == path) {
                return Ok((pass, path));
            }
        }
    }

    /// Test seam: waits for the direct saves of files the batch could not carry (they run in
    /// their own tasks, so `send_queue_and_wait` does not wait for them).
    #[cfg(any(test, feature = "test-seams"))]
    pub async fn wait_for_direct_saves(&self) {
        self.inner.group_commit.wait_for_direct_saves().await;
    }

    /// Test seam (see `remote::Hold`): requests of `kind` wait until the hold is released.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn hold_requests(&self, kind: RequestKind) -> Arc<Hold> {
        self.inner.remote.hold(kind)
    }

    /// Test seam (see `remote::Hold`): answers to requests of `kind` wait until the hold is
    /// released.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn hold_answers(&self, kind: RequestKind) -> Arc<Hold> {
        self.inner.remote.hold_answers(kind)
    }

    /// Test seam (see `remote::Hold`): requests of `kind` are applied and their answers lost
    /// until the hold is released.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn lose_answers(&self, kind: RequestKind) -> Arc<Hold> {
        self.inner.remote.lose_answers(kind)
    }

    /// Test seam (see `remote::Hold`): requests of `kind` are applied and answered with the
    /// HTTP error `status` until the hold is released.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn answer_status(&self, kind: RequestKind, status: u16) -> Arc<Hold> {
        self.inner.remote.answer_status(kind, status)
    }

    /// Test seam: the next rewrite's signature task pauses before it opens piece `range` of
    /// its base (numbered from the start of the file), until the hold is released.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn hold_signature_at(&self, range: u64) -> Arc<write::SignatureHold> {
        let hold = write::SignatureHold::new(range);
        *self.inner.signature_hold.lock().unwrap() = Some(hold.clone());
        hold
    }

    /// Test seam: evicts range `index` of chunk `chunk` from the content cache; whether it
    /// was cached.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn remove_cached_range(&self, chunk: uuid::Uuid, index: u8) -> bool {
        let key = crate::content::ContentKey::range(chunk, index);
        self.inner.content.remove(&key)
    }

    /// Test seam: whether range `index` of chunk `chunk` is in the content cache.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn range_is_cached(&self, chunk: uuid::Uuid, index: u8) -> bool {
        let key = crate::content::ContentKey::range(chunk, index);
        self.inner.content.contains(&key)
    }

    /// Test seam (see `Remote::replace_next_manifest`): the next manifest request is
    /// answered with `manifest`.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn replace_next_manifest(&self, manifest: mindmount_proto::types::Manifest) {
        self.inner.remote.replace_next_manifest(manifest);
    }

    /// Test seam (see `Remote::refuse_next`): the next request of `kind` is answered with
    /// `status` and `error` without being sent.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn refuse_next(
        &self,
        kind: RequestKind,
        status: u16,
        error: mindmount_proto::error::ApiError,
    ) {
        self.inner.remote.refuse_next(kind, status, error);
    }

    /// Spec "Waiting": waits for the batch in flight, sends what is queued at once, and waits
    /// for its answer. The error is that of a batch that failed as a whole meanwhile. Callers
    /// hold no mount file lock and no path pass: the sender needs the locks.
    pub async fn send_queue_and_wait(&self) -> Result<(), Errno> {
        self.inner.group_commit.send_and_wait().await
    }

    pub fn request_counts(&self) -> RequestCounts {
        self.inner.remote.counts()
    }

    /// Test seam: ranges whose fetch is still tracked.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn range_fetches_in_flight(&self) -> usize {
        self.inner.range_fetches.in_flight()
    }

    /// Test seam: subtree pages read without inline content (repeat walks).
    #[cfg(any(test, feature = "test-seams"))]
    pub fn subtree_pages_without_content(&self) -> u64 {
        self.inner.prefetcher.pages_without_content()
    }

    pub fn error_log_text(&self) -> String {
        self.inner.errors.render()
    }

    pub(crate) fn owner(&self) -> Owner {
        let c = &self.inner.config;
        Owner {
            uid: c.owner.uid,
            gid: c.owner.gid,
            read_only: c.read_only,
            no_exec: c.no_exec,
        }
    }

    pub(crate) fn path_of(&self, ino: Ino) -> Result<FsPath, Errno> {
        self.inner
            .inodes
            .lock()
            .get(ino)
            .map(|i| i.path.clone())
            .ok_or(Errno::ENOENT)
    }

    /// The path to name in an error line about `ino`. An inode that left the table meanwhile
    /// (rare: a live write's file forgotten) is named by the mount root.
    pub(crate) fn path_for_log(&self, ino: Ino) -> FsPath {
        self.path_of(ino)
            .unwrap_or_else(|_| self.inner.config.root.clone())
    }

    pub(crate) fn child_path(&self, parent: Ino, name: &str) -> Result<FsPath, Errno> {
        Ok(self.path_of(parent)?.join(name)?)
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

    pub(crate) fn new_fh(&self) -> Fh {
        Fh(self.inner.next_fh.fetch_add(1, Ordering::Relaxed))
    }

    /// Stores an open file handle under a new number.
    pub(crate) fn insert_handle(&self, handle: Handle) -> Fh {
        let fh = self.new_fh();
        self.inner.handles.insert(fh, handle);
        fh
    }

    /// Some handle is open on `ino`.
    pub(crate) fn has_open_handle(&self, ino: Ino) -> bool {
        self.inner.handles.any(|handle| handle.ino() == Some(ino))
    }

    /// The open handle `fh`, cloned out of the table: no std mutex is held across an await.
    pub(crate) fn handle(&self, fh: Fh) -> Result<Handle, Errno> {
        self.inner.handles.get_cloned(fh).ok_or(Errno::EBADF)
    }

    /// Stores the server's answer to a request sent at `sent_at` (spec "Metadata": newest
    /// answer wins) and returns the attributes of the record that wins, assigning the inode.
    /// An answer older than this mount's own change, with no newer record, is shown but not
    /// stored. `raced` says, under the record lock, whether a feed line raced the request: the
    /// feed task marks a request before it changes any record.
    pub(crate) fn record_meta(
        &self,
        path: &FsPath,
        meta: Fresh<EntryMeta>,
        sent_at: Instant,
        raced: &dyn Fn() -> bool,
    ) -> Attr {
        let winner = {
            let mut cache = self.inner.meta.lock();
            cache.put_answer(path.clone(), meta.clone(), sent_at, raced())
        };
        self.attr_of(path, winner.as_ref().unwrap_or(&meta))
    }

    /// The mount used `ino`'s entry (an open, a read, a write): the folder that holds it is
    /// used (spec "Subscribing").
    pub(crate) fn use_folder_of(&self, ino: Ino) {
        if let Ok(path) = self.path_of(ino) {
            self.inner.feed.use_parent(&path);
        }
    }

    /// The attributes of an entry this mount answers for without a server record: writable,
    /// changed now, or, for a folder, when this mount last changed what it holds.
    pub(crate) fn local_attr(&self, ino: Ino, kind: Kind, size: u64) -> Attr {
        let changed = self.folder_changed_here(ino, kind);
        let mtime = changed.unwrap_or_else(SystemTime::now);
        let executable = kind == Kind::File && self.inner.inodes.lock().is_executable(ino);
        Attr::new(ino, kind, size, mtime, true, executable, self.owner())
    }

    /// When this mount last changed what folder `ino` holds; `None` for a file.
    fn folder_changed_here(&self, ino: Ino, kind: Kind) -> Option<SystemTime> {
        if kind != Kind::Dir {
            return None;
        }
        self.inner.inodes.lock().get(ino)?.changed_here
    }

    /// Spec "Times of a pending change": a create, unlink, rename or `mkdir` changes the
    /// folder that holds `path`, now.
    pub(crate) fn note_change_above(&self, path: &FsPath) {
        if let Some(folder) = path.parent() {
            self.inner
                .inodes
                .lock()
                .note_change_in(&folder, SystemTime::now());
        }
    }

    /// The attributes of a record (assigning the inode), without storing it. A local entry
    /// of another kind at `path` wins (`InodeTable::ino_for`): its own attributes are returned,
    /// so the kernel never sees its number with another type. A local-only entry at `path`
    /// is the exception: the server's entry wins and it is dropped (spec "Local-only names").
    pub(crate) fn attr_of(&self, path: &FsPath, meta: &EntryMeta) -> Attr {
        self.note_server_knows_executable(meta);
        self.server_entry_wins(path);
        let ino = self.inner.inodes.lock().ino_for(path, Kind::of(meta));
        if let Some(local) = self.local_entry(path)
            && local.attr.kind != Kind::of(meta)
        {
            return local.attr;
        }
        let text = meta
            .link_target
            .as_ref()
            .map(|target| link_text(path, target, &self.inner.config.root));
        let mut attr = Attr::from_meta(ino, meta, text.as_deref(), self.owner());
        // This mount's own save is not a change: the version it produced keeps the time
        // the change was made here, not the server's time of the upload.
        if let Some(changed_at) = self.inner.files.saved_change_at(ino, meta.etag.as_ref()) {
            attr.mtime = changed_at;
        }
        if let Some(changed_here) = self.folder_changed_here(ino, attr.kind) {
            attr.mtime = attr.mtime.max(changed_here);
        }
        self.show_unsaved_write(&mut attr);
        self.inner.inodes.lock().remember_attr(attr);
        attr
    }

    /// Spec "Write sessions": the attributes a change through a write handle answers with,
    /// with no request, so an NFS `WRITE` never waits on (or fails from) the server once its
    /// bytes are in the buffer: the last ones reported, with the buffer's size and change
    /// time. A local-only file answers from its own content, which is no request either.
    pub(crate) async fn written_attr(&self, ino: Ino) -> Result<Attr, Errno> {
        if self.is_local_only(ino) {
            return Ok(self.getattr(ino).await?.attr);
        }
        self.orphan_attr(ino)
    }

    /// An inode's attributes from the inode itself, with no request: the last ones reported,
    /// with the size of its buffer. For an unlinked or replaced inode (its path names another
    /// file or nothing), and for a live file being written (`written_attr`).
    pub(crate) fn orphan_attr(&self, ino: Ino) -> Result<Attr, Errno> {
        let (kind, last) = {
            let inodes = self.inner.inodes.lock();
            let inode = inodes.get(ino).ok_or(Errno::ENOENT)?;
            (inode.kind, inode.last_attr)
        };
        let mut attr = last.unwrap_or_else(|| self.local_attr(ino, kind, 0));
        attr.ino = ino;
        self.show_unsaved_write(&mut attr);
        Ok(attr)
    }

    /// What `ino` stands for now.
    pub(crate) fn binding(&self, ino: Ino) -> Binding {
        Binding::of(&self.inner.inodes.lock(), ino)
    }

    /// Whether `ino` is `Binding::Orphaned`, without cloning its path.
    pub(crate) fn is_orphaned(&self, ino: Ino) -> bool {
        Binding::is_orphaned_in(&self.inner.inodes.lock(), ino)
    }

    /// A fresh record or absence, or `stat` (whose answer is stored). `Ok(None)` for a real
    /// `404` (kept for the freshness window, spec "A not found answer is kept for 1 s"), and
    /// at once for a path the queue hides (spec "The queue in the mount's view": a queued
    /// delete, or a folder a local `rmdir` removed). An answer older than this mount's own
    /// change of the path is asked for again once. A path the server has needs no keeping
    /// (`keep_emptied_folder`), nor do the folders above it: server truth wins. Those folders
    /// are on the server too, so a local one among them is listed from it and refuses `rmdir`
    /// from now on.
    pub(crate) async fn fetch_meta(&self, path: &FsPath) -> Result<Option<EntryMeta>, Errno> {
        if self.inner.group_commit.hides(path) {
            return Ok(None);
        }
        let meta = self.fetch_record(path).await?;
        if meta.is_some() {
            self.note_on_server(path);
        }
        Ok(meta)
    }

    /// `fetch_meta` for `unlink`: a file or link record with an ETag is used whatever its age,
    /// with no stat, because the queued delete carries `IfMatch` on that ETag and the server
    /// refuses it if the file changed since (spec "`unlink` uses an older record"). A folder
    /// record, or one without an ETag, is asked for again, so `EISDIR` never comes from an old
    /// record and no delete goes without a condition.
    pub(crate) async fn meta_for_unlink(&self, path: &FsPath) -> Result<Option<EntryMeta>, Errno> {
        if self.inner.group_commit.hides(path) {
            return Ok(None);
        }
        let held = self.inner.meta.lock().latest(path).cloned();
        match held {
            Some(meta) if Kind::of(&meta) != Kind::Dir && meta.etag.is_some() => {
                self.note_on_server(path);
                Ok(Some(meta))
            }
            _ => self.fetch_meta(path).await,
        }
    }

    /// The server has `path`: what `fetch_meta` notes for a path it found (see there).
    fn note_on_server(&self, path: &FsPath) {
        self.forget_emptied_unless_deleting(path);
        let mut inodes = self.inner.inodes.lock();
        for folder in path.ancestors() {
            inodes.mark_folder_on_server(&folder);
        }
    }

    /// The server has `path`, so the folders up to it are not emptied, unless a delete below
    /// `path` is still queued or in flight: the server lists what this mount removed until
    /// that delete is applied, and the folder this mount emptied must stay once it is.
    pub(crate) fn forget_emptied_unless_deleting(&self, path: &FsPath) {
        let noted = self.inner.inodes.lock().has_emptied_up_to(path);
        if noted && !self.inner.group_commit.deletes_at_or_below(path) {
            self.inner.inodes.lock().forget_emptied_up_to(path);
        }
    }

    /// `fetch_meta` for a path that must exist: a real `404` is `ENOENT`.
    pub(crate) async fn existing_meta(&self, path: &FsPath) -> Result<EntryMeta, Errno> {
        self.fetch_meta(path).await?.ok_or(Errno::ENOENT)
    }

    /// A `stat` uses the folder that holds the path (spec "Subscribing"). A request for a
    /// path whose answer this mount held, in a confirmed folder, counts as a repeat; one a feed
    /// line raced while in flight is stored on the freshness window only.
    async fn fetch_record(&self, path: &FsPath) -> Result<Option<EntryMeta>, Errno> {
        let feed = &self.inner.feed;
        feed.use_parent(path);
        let held = {
            let meta = self.inner.meta.lock();
            if let Some((cached, validity)) = meta.cached(path) {
                feed.count_trusted(validity);
                return Ok(match cached {
                    Cached::Found(found) => Some(found.clone()),
                    Cached::Absent => None,
                });
            }
            meta.has_answer(path)
        };
        if held
            && path
                .parent()
                .is_some_and(|folder| feed.is_confirmed(&folder))
        {
            feed.count_repeat();
        }
        let mut attempt = 1;
        loop {
            let in_flight = feed.track(Asks::Path(path.clone()));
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
                let mut cache = self.inner.meta.lock();
                let raced = in_flight.raced();
                match answer.clone() {
                    Some(meta) => cache
                        .put_answer(path.clone(), meta, sent_at, raced)
                        .map(Some),
                    None if cache.absent_answer(path, sent_at, raced) => Some(None),
                    None => cache.latest(path).cloned().map(Some),
                }
            };
            match settled {
                Some(result) => return Ok(result),
                None if attempt == STAT_ATTEMPTS => return Ok(answer.map(Fresh::into_inner)),
                None => attempt += 1,
            }
        }
    }

    /// A create, mkdir or unlink in a folder whose fresh record says `can_write: false` is
    /// `EACCES` at once, for root too: the server would refuse it, and the save or delete sent
    /// later must not be the first to tell. A local folder or one without a fresh record is not refused here.
    pub(crate) fn check_parent_writable(&self, parent: &FsPath) -> Result<(), Errno> {
        if self.local_entry(parent).is_some() {
            return Ok(());
        }
        let read_only = self
            .inner
            .meta
            .lock()
            .fresh(parent)
            .is_some_and(|meta| !meta.can_write);
        if read_only {
            return Err(Errno::EACCES);
        }
        Ok(())
    }

    /// Entries that exist only in this mount (local folders, pending creates, local-only
    /// entries).
    pub(crate) fn local_entry(&self, path: &FsPath) -> Option<Entry> {
        let (ino, kind, origin) = {
            let inodes = self.inner.inodes.lock();
            let ino = inodes.find(path)?;
            let inode = inodes.get(ino)?;
            if inode.origin == Origin::Server {
                return None;
            }
            (ino, inode.kind, inode.origin)
        };
        if origin == Origin::LocalOnly {
            return Some(self.entry(self.local_only_attr(ino, kind)));
        }
        let mut attr = self.local_attr(ino, kind, 0);
        self.show_unsaved_write(&mut attr);
        Some(self.entry(attr))
    }

    /// Spec "Folders": a folder the server no longer has, emptied by this mount's own unlink
    /// or rename, is kept as a local folder (as `mkdir` makes one) instead of vanishing.
    /// `None` for any other path.
    pub(crate) fn keep_emptied_folder(&self, path: &FsPath) -> Option<Entry> {
        let ino = {
            let mut inodes = self.inner.inodes.lock();
            if !inodes.take_emptied(path) {
                return None;
            }
            inodes.add_local(path, Kind::Dir, Origin::LocalFolder)
        };
        Some(self.entry(self.local_attr(ino, Kind::Dir, 0)))
    }

    /// A file this mount is writing shows its buffer: its size, and while a change waits
    /// for its save, that change's time as mtime (the server's describes the version being
    /// replaced). Read without waiting for an upload or load that holds the state's lock.
    pub(crate) fn show_unsaved_write(&self, attr: &mut Attr) {
        let Some(write) = self.inner.files.live_write(attr.ino) else {
            return;
        };
        attr.size = write.facts.size();
        if let Some(changed_at) = write.facts.unsaved_change_at() {
            attr.mtime = changed_at;
        }
    }

    /// The file's write state, unless its last save was rejected: a lost state is kept only
    /// by the handles that hold it, and everything else treats the file as not being
    /// written (spec "Lost saves": the buffer is discarded).
    pub(crate) fn write_state(&self, ino: Ino) -> Option<Arc<tokio::sync::Mutex<WriteState>>> {
        self.inner.files.live_write(ino).map(|write| write.state)
    }

    /// Makes `state` the file's write state (replacing a lost one) and returns it shared.
    pub(crate) fn install_write(
        &self,
        inode: &InodeGuard,
        state: WriteState,
    ) -> Arc<tokio::sync::Mutex<WriteState>> {
        debug_assert_eq!(inode.ino(), state.ino());
        let ino = state.ino();
        let facts = state.facts();
        let state = Arc::new(tokio::sync::Mutex::new(state));
        let write = InstalledWrite {
            state: state.clone(),
            facts,
        };
        self.inner.files.install_write(ino, write);
        state
    }

    /// Forgets what this mount remembered about a file that was unlinked or replaced, once
    /// no write state needs it. Its inode number is never handed out again, so nothing else
    /// will ask. `forget_unless_written` checks and removes under the file-table lock, so an
    /// installed write state is never dropped. A caller without the file's InodeLock may drop
    /// facts a concurrent open had not installed yet, which is harmless for an orphan.
    pub(crate) fn forget_orphaned_file(&self, ino: Ino) {
        if matches!(self.binding(ino), Binding::Live { .. }) {
            return;
        }
        self.inner.files.forget_unless_written(ino);
    }

    /// Test seam: whether this mount still keeps per-file facts for `ino`.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn tracks_file_state(&self, ino: Ino) -> bool {
        self.inner.files.tracks(ino)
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
            RecordOnFailure::DropIfNotFound => is_not_found(error),
        };
        if proved_wrong {
            self.inner.meta.lock().invalidate(path);
        }
        self.log_failure(op, path, errno, &error.to_string())
    }

    /// The server answered without what the protocol promises (a record with its version and
    /// ETag): nothing can be pinned or replaced, so it is `EIO`, logged.
    pub(crate) fn server_breach(&self, op: Op, path: &FsPath) -> Errno {
        self.log_failure(op, path, Errno::EIO, SERVER_BREACH_DETAIL)
    }

    /// Records failures worth reading later (spec: errors file and log); returns the errno.
    pub(crate) fn log_failure(&self, op: Op, path: &FsPath, errno: Errno, detail: &str) -> Errno {
        if log_failure_records(errno) {
            self.inner.errors.record(op.into(), path, errno, detail);
        }
        errno
    }
}

const SERVER_BREACH_DETAIL: &str = "the server answered without a record naming its version";

/// The failures `log_failure` records. The others (`ENOENT`, `EFBIG`, ...) are answers the
/// program gets and acts on.
pub(crate) fn log_failure_records(errno: Errno) -> bool {
    matches!(
        errno,
        Errno::EIO | Errno::ETIMEDOUT | Errno::ESTALE | Errno::EACCES
    )
}

#[cfg(test)]
mod tests {
    use mindmount_testkit::p;

    use crate::test_support::offline_core;

    use super::*;

    fn stale() -> ClientError {
        ClientError::Api {
            status: 412,
            error: None,
            unrecognized: None,
        }
    }

    fn not_found() -> ClientError {
        ClientError::Api {
            status: 404,
            error: None,
            unrecognized: None,
        }
    }

    /// Whether the path's record survives a failed `Load` under `record`.
    fn record_survives(error: ClientError, record: RecordOnFailure) -> bool {
        let cache = tempfile::tempdir().unwrap();
        let core = offline_core(&cache);
        let path = p("/f");
        let meta = Fresh::assumed(EntryMeta::implicit_dir(path.clone(), true));
        core.inner
            .meta
            .lock()
            .put_own(path.clone(), meta, Instant::now());
        core.remote_failure(Op::Load, &path, &error, record);
        core.inner.meta.lock().latest(&path).is_some()
    }

    #[tokio::test]
    async fn keep_never_drops_the_record() {
        assert!(record_survives(stale(), RecordOnFailure::Keep));
        assert!(record_survives(not_found(), RecordOnFailure::Keep));
    }

    #[tokio::test]
    async fn drop_if_not_found_drops_only_on_a_404() {
        assert!(!record_survives(
            not_found(),
            RecordOnFailure::DropIfNotFound
        ));
        assert!(record_survives(stale(), RecordOnFailure::DropIfNotFound));
    }

    /// Review M6: only the three virtual inode numbers answer as virtual entries; any other
    /// number this mount never handed out is `ENOENT`, sent to no server.
    #[tokio::test]
    async fn an_unknown_inode_is_enoent_not_the_status_file() {
        const NEVER_HANDED_OUT: Ino = Ino(9_999);
        let cache = tempfile::tempdir().unwrap();
        let core = offline_core(&cache);
        assert_eq!(core.getattr(NEVER_HANDED_OUT).await, Err(Errno::ENOENT));
        assert_eq!(
            core.open(NEVER_HANDED_OUT, crate::attr::OpenMode::read_only())
                .await
                .err(),
            Some(Errno::ENOENT)
        );
        assert_eq!(core.request_counts().total(), 0);
    }
}
