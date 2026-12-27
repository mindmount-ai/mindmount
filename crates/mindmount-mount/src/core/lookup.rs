use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;

use crate::attr::{Attr, BLOCK_SIZE, Entry, Ino, Kind, Lookup, ROOT_INO, StatFs};
use crate::errno::Errno;
use crate::inodes::Origin;
use crate::names::MAX_NAME_BYTES_U32;

use super::recent_listings::{Answer, Miss};
use super::{Binding, MountCore, VirtualNode};

/// 1 TiB: reported as both the size and the free space of the mount.
const SYNTHETIC_CAPACITY_BYTES: u64 = 1 << 40;
const SYNTHETIC_FILE_COUNT: u64 = u32::MAX as u64;

/// What the server side of a lookup found.
#[allow(
    clippy::large_enum_variant,
    reason = "a return value moved once, like the `Option<EntryMeta>` of `fetch_meta`"
)]
enum LookupMeta {
    Found(EntryMeta),
    /// Not there; the kernel may remember that for `cache_for`.
    Absent {
        cache_for: Duration,
    },
}

impl MountCore {
    /// The status folder's names first, then this mount's local entries, then the server; in
    /// a local-only folder a name without a local entry is absent with no request. A
    /// name nobody has is a negative entry the kernel caches for `negative_ttl` (or, when a
    /// recent listing answered, for the time that listing has left); a folder this mount
    /// emptied answers as a local folder.
    pub async fn lookup(&self, parent: Ino, name: &str) -> Result<Lookup, Errno> {
        if let Some(node) = VirtualNode::named(parent, name) {
            return Ok(Lookup::Found(self.virtual_entry(node)));
        }
        if VirtualNode::from_ino(parent) == Some(VirtualNode::StatusDir) {
            return Ok(Lookup::NotFound {
                cache_for: self.inner.config.negative_ttl,
            });
        }
        let path = self.child_path(parent, name)?;
        let answer = self.lookup_path(&path).await?;
        let found = matches!(answer, Lookup::Found(_));
        self.inner.inodes.lock().note_answer(&path, found);
        Ok(answer)
    }

    async fn lookup_path(&self, path: &FsPath) -> Result<Lookup, Errno> {
        // A lookup uses the folder it looks in (spec "Subscribing").
        self.inner.feed.use_parent(path);
        if let Some(entry) = self.local_entry(path) {
            return Ok(Lookup::Found(entry));
        }
        if let Some(absent) = self.lookup_in_local_only_folder(path) {
            return Ok(absent);
        }
        if let Some(left) = self.absent_in_new_folder(path) {
            return Ok(Lookup::NotFound { cache_for: left });
        }
        let cache_for = match self.server_meta_for_lookup(path).await? {
            LookupMeta::Found(meta) => {
                return Ok(Lookup::Found(self.entry(self.attr_of(path, &meta))));
            }
            LookupMeta::Absent { cache_for } => cache_for,
        };
        match self.keep_emptied_folder(path) {
            Some(entry) => Ok(Lookup::Found(entry)),
            None => Ok(Lookup::NotFound { cache_for }),
        }
    }

    /// Spec "Folder prefetch": what the server has at `path`, from a fresh record, the queue,
    /// or a recent listing of its folder when they answer. Otherwise it is a miss: the first in
    /// the folder stats, the second within a window lists the folder (or waits for the listing
    /// in flight) and asks the answers again. In a folder this mount made the first miss lists
    /// (spec "A missing folder answers not found"). A listing answered `404` answers every
    /// name not found. Whatever the answers still leave unknown, a listing failed by another
    /// HTTP error included, is stat'ed. A listing that got no answer fails the lookup, and
    /// every lookup that waited on it, with its error. Nothing is held while the listing is
    /// awaited.
    async fn server_meta_for_lookup(&self, path: &FsPath) -> Result<LookupMeta, Errno> {
        if let Some(known) = self.known_without_asking(path).await? {
            return Ok(known);
        }
        if let Some(folder) = path.parent() {
            // Bound alone, so the inodes lock is released before the listings lock.
            let made_here = self.is_local_folder(&folder);
            let recent = &self.inner.recent_listings;
            let now = Instant::now();
            // After `Stat` nothing was awaited, so the answers are the ones just found missing.
            let awaited = match recent.note_miss(&folder, now, made_here) {
                Miss::Stat => false,
                Miss::List(ticket) => {
                    self.prefetch_folder(&folder, ticket).await?;
                    true
                }
                Miss::Wait(wait) => {
                    if let Some(errno) = wait.done().await {
                        return Err(errno);
                    }
                    true
                }
            };
            if awaited && let Some(known) = self.known_without_asking(path).await? {
                return Ok(known);
            }
        }
        Ok(match self.fetch_meta(path).await? {
            Some(meta) => LookupMeta::Found(meta),
            None => LookupMeta::Absent {
                cache_for: self.inner.config.negative_ttl,
            },
        })
    }

    /// A path the queue hides or one with a fresh record or absence answers through
    /// `fetch_meta` without a request; a name a recent listing lacks is absent. `None`: it
    /// takes a request. A kept absence is cached by the kernel only for the time it has left,
    /// at most `negative_ttl`, as a recent listing's is: a name created elsewhere shows within
    /// the freshness window.
    async fn known_without_asking(&self, path: &FsPath) -> Result<Option<LookupMeta>, Errno> {
        let negative_ttl = self.inner.config.negative_ttl;
        let (found, absence_left) = {
            let meta = self.inner.meta.lock();
            (meta.fresh(path).is_some(), meta.fresh_absent(path))
        };
        if found || absence_left.is_some() || self.inner.group_commit.hides(path) {
            return Ok(Some(match self.fetch_meta(path).await? {
                Some(meta) => LookupMeta::Found(meta),
                None => LookupMeta::Absent {
                    cache_for: absence_left.map_or(negative_ttl, |left| left.min(negative_ttl)),
                },
            }));
        }
        Ok(self
            .not_listed_here(path)
            .map(|cache_for| LookupMeta::Absent { cache_for }))
    }

    /// The folder's inode is one this mount made: the server did not have it at its `mkdir`.
    fn is_local_folder(&self, folder: &FsPath) -> bool {
        let inodes = self.inner.inodes.lock();
        inodes
            .get_at(folder)
            .is_some_and(|inode| inode.origin == Origin::LocalFolder)
    }

    /// Spec "This mount's own changes win": a recent listing lacks `path` and this mount has
    /// done nothing there that the listing could have missed: no inode at the path, no queue
    /// entry at or below it, no change of it since the listing's request was sent. The time
    /// left is how long the kernel may remember the answer, at most `negative_ttl`.
    pub(crate) fn not_listed_here(&self, path: &FsPath) -> Option<Duration> {
        let Answer::NotListed { left, sent_at } =
            self.inner.recent_listings.answer(path, Instant::now())
        else {
            return None;
        };
        // Bound alone, so the inodes lock is released before the queue and record locks.
        let has_inode = self.inner.inodes.lock().find(path).is_some();
        if has_inode
            || self.inner.group_commit.holds_at_or_below(path)
            || self
                .inner
                .meta
                .lock()
                .own_changes()
                .path_changed_since(path, sent_at)
        {
            return None;
        }
        Some(left.min(self.inner.config.negative_ttl))
    }

    /// Spec "New folders answer not found locally": in a folder this mount created, and within
    /// `negative_ttl` of that, a name without an inode or a queue entry is absent. The time
    /// left is how long the kernel may remember it.
    pub(crate) fn absent_in_new_folder(&self, path: &FsPath) -> Option<Duration> {
        let folder = path.parent()?;
        let left = self
            .inner
            .inodes
            .lock()
            .absent_for(&folder, path, Instant::now())?;
        (!self.inner.group_commit.holds_at_or_below(path)).then_some(left)
    }

    /// Virtual nodes answer from memory and the root keeps answering while the server is down
    /// (`getattr_root`). An unlinked or replaced inode answers from itself, and the answer
    /// always carries `ino`, whatever its path names now.
    pub async fn getattr(&self, ino: Ino) -> Result<Entry, Errno> {
        if let Some(node) = VirtualNode::from_ino(ino) {
            return Ok(self.virtual_entry(node));
        }
        if ino == ROOT_INO {
            return self.getattr_root().await;
        }
        // Spec "Buffers belong to the inode": an unlinked or replaced file still answers for
        // its open handles, never by its old path.
        let path = match self.binding(ino) {
            Binding::Live { path, .. } => path,
            Binding::Orphaned => return Ok(self.entry(self.orphan_attr(ino)?)),
            Binding::Virtual(_) | Binding::Unknown => return Err(Errno::ENOENT),
        };
        if let Some(entry) = self.local_entry(&path) {
            return Ok(self.entry(self.own_attr(ino, entry.attr)?));
        }
        if let Some(attr) = self.kept_folder_attr(&path) {
            return Ok(self.entry(self.own_attr(ino, attr)?));
        }
        let attr = match self.fetch_meta(&path).await? {
            Some(meta) => self.attr_of(&path, &meta),
            None => self.keep_emptied_folder(&path).ok_or(Errno::ENOENT)?.attr,
        };
        Ok(self.entry(self.own_attr(ino, attr)?))
    }

    /// Spec "A folder's attributes survive this mount's changes below it": a folder's record
    /// kept for attributes only answers, with no request, while it is fresh and no fresher
    /// record exists. A folder the queue hides is not answered from it.
    fn kept_folder_attr(&self, path: &FsPath) -> Option<Attr> {
        if self.inner.group_commit.hides(path) {
            return None;
        }
        let meta = self.inner.meta.lock().fresh_folder_attrs(path).cloned()?;
        Some(self.attr_of(path, &meta))
    }

    /// The root is always a folder, and the kernel refreshes its attributes on every path
    /// walk once they expire: an unreachable server must not make the whole mount, the
    /// status folder included, unreachable. The root is never local or orphaned, and keeps
    /// its inode.
    async fn getattr_root(&self) -> Result<Entry, Errno> {
        let root = &self.inner.config.root;
        if self.root_needs_asking_while_down(root) {
            // Waiting for each refresh to time out would make the status files slow to
            // reach. One refresh runs in the background instead.
            self.refresh_root_in_background(root);
            return Ok(self.entry(self.last_known_root_attr(root)));
        }
        let attr = match self.fetch_meta(root).await {
            Ok(Some(meta)) => self.attr_of(root, &meta),
            // The mount root may not exist yet: it appears once a file is written below it.
            Ok(None) => self.default_root_attr(),
            Err(Errno::EIO | Errno::ETIMEDOUT) => self.last_known_root_attr(root),
            Err(errno) => return Err(errno),
        };
        Ok(self.entry(attr))
    }

    /// `attr` describes whatever the path names now: if `ino` lost that path meanwhile (an
    /// unlink or rename raced this `getattr`), it answers as the orphan it became. The
    /// kernel copies the answer's inode number, so it must always be `ino`.
    fn own_attr(&self, ino: Ino, attr: Attr) -> Result<Attr, Errno> {
        if attr.ino == ino {
            Ok(attr)
        } else {
            self.orphan_attr(ino)
        }
    }

    /// The root's record is stale and the server is known to be unreachable: the background
    /// refresh, or any request that succeeds, ends that.
    fn root_needs_asking_while_down(&self, root: &FsPath) -> bool {
        if self.inner.meta.lock().fresh(root).is_some() {
            return false;
        }
        self.inner.remote.health().is_known_down()
    }

    /// At most one in flight: the next walks answer from the last known record meanwhile.
    fn refresh_root_in_background(&self, root: &FsPath) {
        let Some(refreshing) = RefreshingRoot::claim(self) else {
            return;
        };
        let root = root.clone();
        tokio::spawn(async move {
            // A failure is logged by `fetch_meta`; the next walk asks again.
            let _ = refreshing.0.fetch_meta(&root).await;
        });
    }

    fn default_root_attr(&self) -> Attr {
        self.local_attr(ROOT_INO, Kind::Dir, 0)
    }

    /// The root's last record, however old, without storing anything.
    fn last_known_root_attr(&self, root: &FsPath) -> Attr {
        let latest = self.inner.meta.lock().latest(root).cloned();
        match latest {
            Some(meta) if Kind::of(&meta) == Kind::Dir => self.attr_of(root, &meta),
            _ => self.default_root_attr(),
        }
    }

    pub async fn readlink(&self, ino: Ino) -> Result<String, Errno> {
        let path = self.path_of(ino)?;
        let latest = self.inner.meta.lock().latest(&path).cloned();
        let meta = match latest {
            Some(meta) => meta,
            None => self.existing_meta(&path).await?,
        };
        let target = meta.link_target.ok_or(Errno::EINVAL)?;
        Ok(crate::attr::link_text(
            &path,
            &target,
            &self.inner.config.root,
        ))
    }

    /// Synthetic capacity, answered without a request.
    pub fn statfs(&self) -> StatFs {
        let blocks = SYNTHETIC_CAPACITY_BYTES / u64::from(BLOCK_SIZE);
        StatFs {
            blocks,
            free_blocks: blocks,
            block_size: BLOCK_SIZE,
            files: SYNTHETIC_FILE_COUNT,
            free_files: SYNTHETIC_FILE_COUNT,
            name_max: MAX_NAME_BYTES_U32,
        }
    }

    /// Virtual entries are read-only; a file's size is its current rendering's length.
    pub(crate) fn virtual_entry(&self, node: VirtualNode) -> Entry {
        let size = match node {
            VirtualNode::StatusDir => 0,
            VirtualNode::ErrorsFile | VirtualNode::StatusFile => {
                self.render_virtual_file(node).len() as u64
            }
        };
        self.entry(Attr::new(
            node.ino(),
            node.kind(),
            size,
            SystemTime::now(),
            false,
            false,
            self.owner(),
        ))
    }

    /// A virtual file's current content; the status folder renders as nothing.
    pub(crate) fn render_virtual_file(&self, node: VirtualNode) -> String {
        match node {
            VirtualNode::StatusDir => String::new(),
            VirtualNode::ErrorsFile => self.inner.errors.render(),
            VirtualNode::StatusFile => self.render_status(),
        }
    }

    /// `/.mindmount/status`: one `key: value` per line, for people and health checks.
    fn render_status(&self) -> String {
        let config = &self.inner.config;
        let health = self.inner.remote.health();
        let timestamp = |time: Option<chrono::DateTime<chrono::Utc>>, missing: &str| {
            time.map_or_else(|| missing.to_owned(), |t| t.to_rfc3339())
        };
        let last_error = health.last_failure.as_ref().map_or_else(
            || "none".to_owned(),
            |failure| format!("{} {}", failure.when.wall.to_rfc3339(), failure.error),
        );
        let (queued, in_flight) = self.inner.group_commit.status();
        let token_expires = config
            .token_file
            .as_deref()
            .and_then(crate::status::token_expiry);
        let feed = crate::status::feed_lines(&self.inner.feed.report(Instant::now()));
        format!(
            "server: {}\nroot: {}\nread_only: {}\nreachable: {}\nlast_success: {}\nlast_error: {}\n\
             token_expires: {}\ndirty_buffers: {}\nqueued: {}\nbatch in flight: {}\n\
             cache_bytes: {}/{}\nrequests: {}\n{feed}",
            config.server_label,
            config.root,
            config.read_only,
            reachability(&health),
            timestamp(health.last_success.map(|success| success.wall), "never"),
            last_error,
            timestamp(token_expires, "unknown"),
            self.dirty_buffer_count(),
            queued,
            in_flight,
            self.inner.content.used_bytes(),
            self.inner.content.capacity(),
            self.inner.remote.counts(),
        )
    }

    /// Buffers with changes not saved yet. A buffer whose lock is held is being uploaded or
    /// loaded, so it counts as unsaved. Lost buffers were discarded and are not counted.
    pub(crate) fn dirty_buffer_count(&self) -> usize {
        self.inner
            .files
            .live_writes()
            .iter()
            .filter(|(_, write)| {
                write
                    .state
                    .try_lock()
                    .map_or(true, |state| state.is_dirty())
            })
            .count()
    }
}

/// The one background refresh of the root's record. Dropping it frees the claim, so a task
/// that panics or is dropped never stops later refreshes.
struct RefreshingRoot(MountCore);

impl RefreshingRoot {
    /// The claim, unless a refresh is already in flight.
    fn claim(core: &MountCore) -> Option<Self> {
        if core.inner.refreshing_root.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(Self(core.clone()))
    }
}

impl Drop for RefreshingRoot {
    fn drop(&mut self) {
        self.0.inner.refreshing_root.store(false, Ordering::Release);
    }
}

/// Before the first request nothing is known: `no` would make a freshly started mount look
/// broken to a health check, and `yes` would be a guess.
fn reachability(health: &crate::remote::Health) -> &'static str {
    if health.is_reachable() {
        "yes"
    } else if health.last_failure.is_some() {
        "no"
    } else {
        "unknown"
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::offline_core;

    use super::*;

    /// A refresh that never ran (its task dropped or panicked) still frees the claim.
    #[tokio::test]
    async fn a_dropped_root_refresh_frees_its_claim() {
        let cache = tempfile::tempdir().unwrap();
        let core = offline_core(&cache);
        let claim = RefreshingRoot::claim(&core).expect("no refresh in flight");
        assert!(RefreshingRoot::claim(&core).is_none());
        drop(claim);
        assert!(RefreshingRoot::claim(&core).is_some());
    }
}
