use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use agent_fs_proto::path::FsPath;

use crate::attr::{
    Attr, ERRORS_FILE_INO, Entry, Ino, Kind, Lookup, ROOT_INO, STATUS_DIR_INO, STATUS_FILE_INO,
    StatFs,
};
use crate::errno::Errno;
use crate::names::{MAX_NAME_BYTES, STATUS_DIR_NAME};

use super::MountCore;

pub(crate) const ERRORS_FILE_NAME: &str = "errors";
const STATFS_BLOCK_SIZE: u32 = 4096;
/// 1 TiB: reported as both the size and the free space of the mount.
const SYNTHETIC_CAPACITY_BYTES: u64 = 1 << 40;
const SYNTHETIC_FILE_COUNT: u64 = u32::MAX as u64;
/// While the last request failed this recently, the root answers from its last record.
const RECENT_FAILURE_WINDOW: Duration = Duration::from_secs(5);
pub(crate) const STATUS_FILE_NAME: &str = "status";

impl MountCore {
    pub async fn lookup(&self, parent: Ino, name: &str) -> Result<Lookup, Errno> {
        if parent == STATUS_DIR_INO {
            return Ok(match self.virtual_entry_by_name(name) {
                Some(entry) => Lookup::Found(entry),
                None => Lookup::NotFound {
                    cache_for: self.inner.config.negative_ttl,
                },
            });
        }
        if parent == ROOT_INO && name == STATUS_DIR_NAME {
            return Ok(Lookup::Found(self.virtual_entry(STATUS_DIR_INO)));
        }
        let path = self.child_path(parent, name)?;
        if let Some(entry) = self.local_entry(&path) {
            return Ok(Lookup::Found(entry));
        }
        match self.fetch_meta(&path).await? {
            Some(meta) => Ok(Lookup::Found(self.entry(self.attr_of(&path, &meta)))),
            None => Ok(Lookup::NotFound {
                cache_for: self.inner.config.negative_ttl,
            }),
        }
    }

    pub async fn getattr(&self, ino: Ino) -> Result<Entry, Errno> {
        if matches!(ino, STATUS_DIR_INO | ERRORS_FILE_INO | STATUS_FILE_INO) {
            return Ok(self.virtual_entry(ino));
        }
        // Spec "Buffers belong to the inode": an unlinked or replaced file still answers for
        // its open handles, never by its old path.
        if self.is_orphaned(ino) {
            return Ok(self.entry(self.orphan_attr(ino)?));
        }
        let path = self.path_of(ino)?;
        if ino == ROOT_INO && self.root_needs_asking_while_down(&path) {
            // Every path walk refreshes the root once its attributes expire: while the
            // server is known to be down, waiting for each refresh to time out would make
            // the status files slow to reach. One refresh runs in the background instead.
            self.refresh_root_in_background(&path);
            return Ok(self.entry(self.last_known_root_attr(&path)));
        }
        if let Some(entry) = self.local_entry(&path) {
            return Ok(self.entry(self.own_attr(ino, entry.attr)?));
        }
        match self.fetch_meta(&path).await {
            Ok(Some(meta)) => Ok(self.entry(self.own_attr(ino, self.attr_of(&path, &meta))?)),
            // The mount root may not exist yet: it appears once a file is written below it.
            Ok(None) if ino == ROOT_INO => Ok(self.entry(self.default_root_attr())),
            Ok(None) => Err(Errno::ENOENT),
            // The kernel refreshes the root's attributes on every path walk once they expire;
            // failing here would make the whole mount, the status folder included,
            // unreachable while the server is down. The root is always a folder.
            Err(Errno::EIO | Errno::ETIMEDOUT) if ino == ROOT_INO => {
                Ok(self.entry(self.last_known_root_attr(&path)))
            }
            Err(errno) => Err(errno),
        }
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

    /// The root's record is stale and the last request failed only moments ago.
    fn root_needs_asking_while_down(&self, root: &FsPath) -> bool {
        if self.inner.meta.lock().unwrap().fresh(root).is_some() {
            return false;
        }
        let health = self.inner.remote.health();
        !health.reachable
            && health
                .failed_at
                .is_some_and(|at| at.elapsed() < RECENT_FAILURE_WINDOW)
    }

    /// At most one in flight: the next walks answer from the last known record meanwhile.
    fn refresh_root_in_background(&self, root: &FsPath) {
        if self.inner.refreshing_root.swap(true, Ordering::SeqCst) {
            return;
        }
        let (core, root) = (self.clone(), root.clone());
        tokio::spawn(async move {
            let _ = core.fetch_meta(&root).await;
            core.inner.refreshing_root.store(false, Ordering::SeqCst);
        });
    }

    fn default_root_attr(&self) -> Attr {
        Attr::new(
            ROOT_INO,
            Kind::Dir,
            0,
            SystemTime::now(),
            true,
            self.owner(),
        )
    }

    /// The root's last record, however old, without storing anything.
    fn last_known_root_attr(&self, root: &FsPath) -> Attr {
        let latest = self.inner.meta.lock().unwrap().latest(root).cloned();
        match latest {
            Some(meta) if Kind::of(&meta) == Kind::Dir => self.attr_of(root, &meta),
            _ => self.default_root_attr(),
        }
    }

    pub async fn readlink(&self, ino: Ino) -> Result<String, Errno> {
        let path = self.path_of(ino)?;
        let latest = self.inner.meta.lock().unwrap().latest(&path).cloned();
        let meta = match latest {
            Some(meta) => meta,
            None => self.fetch_meta(&path).await?.ok_or(Errno::ENOENT)?,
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
        let blocks = SYNTHETIC_CAPACITY_BYTES / u64::from(STATFS_BLOCK_SIZE);
        StatFs {
            blocks,
            free_blocks: blocks,
            block_size: STATFS_BLOCK_SIZE,
            files: SYNTHETIC_FILE_COUNT,
            free_files: SYNTHETIC_FILE_COUNT,
            name_max: MAX_NAME_BYTES as u32,
        }
    }

    fn virtual_entry_by_name(&self, name: &str) -> Option<Entry> {
        match name {
            ERRORS_FILE_NAME => Some(self.virtual_entry(ERRORS_FILE_INO)),
            STATUS_FILE_NAME => Some(self.virtual_entry(STATUS_FILE_INO)),
            _ => None,
        }
    }

    /// Virtual entries are read-only; a file's size is its current rendering's length.
    pub(crate) fn virtual_entry(&self, ino: Ino) -> Entry {
        let (kind, size) = match ino {
            STATUS_DIR_INO => (Kind::Dir, 0),
            ERRORS_FILE_INO => (Kind::File, self.inner.errors.render().len() as u64),
            _ => (Kind::File, self.render_status().len() as u64),
        };
        self.entry(Attr::new(
            ino,
            kind,
            size,
            SystemTime::now(),
            false,
            self.owner(),
        ))
    }

    /// `/.agent-fs/status`: one `key: value` per line, for people and health checks.
    pub(crate) fn render_status(&self) -> String {
        let config = &self.inner.config;
        let health = self.inner.remote.health();
        let counts = self.inner.remote.counts();
        let timestamp = |time: Option<chrono::DateTime<chrono::Utc>>, missing: &str| {
            time.map_or_else(|| missing.to_owned(), |t| t.to_rfc3339())
        };
        let token_expires = config
            .token_file
            .as_deref()
            .and_then(crate::status::token_expiry);
        format!(
            "server: {}\nroot: {}\nread_only: {}\nreachable: {}\nlast_success: {}\nlast_error: {}\n\
             token_expires: {}\ndirty_buffers: {}\ncache_bytes: {}/{}\n\
             requests: stat={} list={} get={} range={} put={} append={} delete={} move={} read_batch={} total={}\n",
            config.server_label,
            config.root,
            config.read_only,
            reachability(&health),
            timestamp(health.last_success, "never"),
            health.last_error.as_deref().unwrap_or("none"),
            timestamp(token_expires, "unknown"),
            self.dirty_buffer_count(),
            self.inner.content.used_bytes(),
            self.inner.content.capacity(),
            counts.stat,
            counts.list,
            counts.get,
            counts.range,
            counts.put,
            counts.append,
            counts.delete,
            counts.moves,
            counts.read_batch,
            counts.total(),
        )
    }

    /// Buffers with changes not saved yet. A buffer whose lock is held is being uploaded or
    /// loaded, so it counts as unsaved. Lost buffers were discarded and are not counted.
    fn dirty_buffer_count(&self) -> usize {
        let writes: Vec<_> = self
            .inner
            .files
            .lock()
            .unwrap()
            .values()
            .filter_map(|file| file.write.clone())
            .filter(|write| !write.facts.is_lost())
            .collect();
        writes
            .iter()
            .filter(|write| write.state.try_lock().map_or(true, |state| state.dirty))
            .count()
    }
}

/// Before the first request nothing is known: `no` would make a freshly started mount look
/// broken to a health check, and `yes` would be a guess.
fn reachability(health: &crate::remote::Health) -> &'static str {
    if health.reachable {
        "yes"
    } else if health.last_error.is_some() {
        "no"
    } else {
        "unknown"
    }
}
