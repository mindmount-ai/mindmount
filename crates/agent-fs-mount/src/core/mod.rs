mod lookup;

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use agent_fs_client::Client;
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;

use crate::attr::{Attr, Entry, Ino, Kind, Owner, link_text};
use crate::config::MountConfig;
use crate::errno::{Errno, Op, errno_for, is_not_found};
use crate::inodes::{InodeTable, Origin};
use crate::locks::{InodeGuard, InodeLocks};
use crate::meta::MetaCache;
use crate::names::join_errno;
use crate::notify::KernelNotifier;
use crate::remote::{Remote, RequestCounts};
use crate::status::ErrorLog;
use crate::workdir::MountDir;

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
    #[expect(dead_code, reason = "first used by open (Task 5)")]
    pub notifier: Arc<dyn KernelNotifier>,
    pub inodes: Mutex<InodeTable>,
    pub meta: Mutex<MetaCache>,
    pub errors: ErrorLog,
    #[expect(dead_code, reason = "first used by opendir (Task 4)")]
    pub next_fh: AtomicU64,
    #[expect(dead_code, reason = "first used by open (Task 5)")]
    pub handles: Mutex<HashMap<u64, Handle>>,
    /// Concurrency model rule 1.
    pub locks: InodeLocks,
}

/// An open file handle. Later tasks add `Read` (Task 5) and `Write` (Task 7).
pub(crate) enum Handle {
    /// `/.agent-fs/errors` or `/.agent-fs/status`: a snapshot rendered at open.
    #[expect(dead_code, reason = "first used by opening a status file (Task 5)")]
    Virtual(bytes::Bytes),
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
        let inner = Inner {
            work_dir,
            remote: Remote::new(client, config.max_in_flight),
            notifier,
            inodes: Mutex::new(InodeTable::new(config.root.clone())),
            meta: Mutex::new(MetaCache::new(config.metadata_freshness)),
            errors: ErrorLog::new(config.error_log_capacity),
            next_fh: AtomicU64::new(1),
            handles: Mutex::new(HashMap::new()),
            locks: InodeLocks::default(),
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

    // The first callers delete these `expect` attributes: Task 7 the first, Task 9 the second.
    #[expect(dead_code, reason = "first used by the write path (Task 7)")]
    pub(crate) async fn lock_inode(&self, ino: Ino) -> InodeGuard {
        self.inner.locks.lock(ino).await
    }

    #[expect(dead_code, reason = "first used by rename (Task 9)")]
    pub(crate) async fn lock_inodes(&self, inos: &[Ino]) -> Vec<InodeGuard> {
        self.inner.locks.lock_all(inos).await
    }

    pub fn request_counts(&self) -> RequestCounts {
        self.inner.remote.counts()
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

    pub(crate) fn entry(&self, attr: Attr) -> Entry {
        Entry {
            attr,
            ttl: self.inner.config.attr_ttl,
        }
    }

    #[expect(dead_code, reason = "first used by opendir (Task 4)")]
    pub(crate) fn new_fh(&self) -> u64 {
        self.inner.next_fh.fetch_add(1, Ordering::Relaxed)
    }

    /// Stores a record just received from the server and returns its attributes (assigning
    /// the inode). Never pass a record read from the cache: storing restarts its freshness.
    #[expect(dead_code, reason = "first used by readdir (Task 4)")]
    pub(crate) fn record_meta(&self, path: &FsPath, meta: EntryMeta) -> Attr {
        let attr = self.attr_of(path, &meta);
        self.inner.meta.lock().unwrap().put(path.clone(), meta);
        attr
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
        attr
    }

    /// A fresh record, or `stat` (whose answer is stored). `Ok(None)` only for a real `404`.
    pub(crate) async fn fetch_meta(&self, path: &FsPath) -> Result<Option<EntryMeta>, Errno> {
        if let Some(meta) = self.inner.meta.lock().unwrap().fresh(path).cloned() {
            return Ok(Some(meta));
        }
        match self.inner.remote.stat(path).await {
            Ok(meta) => {
                self.inner
                    .meta
                    .lock()
                    .unwrap()
                    .put(path.clone(), meta.clone());
                Ok(Some(meta))
            }
            Err(error) if is_not_found(&error) => {
                self.inner.meta.lock().unwrap().invalidate(path);
                Ok(None)
            }
            Err(error) => Err(self.log_failure(
                "stat",
                path,
                errno_for(&error, Op::Lookup),
                &error.to_string(),
            )),
        }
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
        Some(self.entry(Attr::new(
            ino,
            kind,
            size,
            SystemTime::now(),
            true,
            self.owner(),
        )))
    }

    /// The size of a file this mount is writing. Task 7 replaces this body.
    pub(crate) fn size_override(&self, _ino: Ino) -> Option<u64> {
        None
    }

    /// Records failures worth reading later (spec: errors file and log); returns the errno.
    pub(crate) fn log_failure(&self, op: &str, path: &FsPath, errno: Errno, detail: &str) -> Errno {
        if matches!(
            errno,
            Errno::EIO | Errno::ETIMEDOUT | Errno::ESTALE | Errno::EACCES
        ) {
            self.inner.errors.record(op, path, errno, detail);
        }
        errno
    }
}
