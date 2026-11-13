//! The tables every part of `MountCore` locks. Each owns its mutex, so the poison policy
//! lives in one place per table: a panic while one was held left it half-changed, which is
//! a bug, so the next `lock` panics too. Every critical section is synchronous: no std
//! mutex is held across an await (Concurrency model).

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use crate::attr::Fh;
use crate::inodes::InodeTable;
use crate::meta::MetaCache;

/// The inode table. Reads under one `lock` see one consistent table, so a caller that needs
/// several facts at once takes them under one guard.
pub(crate) struct Inodes(Mutex<InodeTable>);

impl Inodes {
    pub fn new(table: InodeTable) -> Self {
        Self(Mutex::new(table))
    }

    pub fn lock(&self) -> MutexGuard<'_, InodeTable> {
        self.0.lock().unwrap()
    }
}

/// Metadata records and this mount's own-change log. Taken after the prefetcher's lock
/// (`SubtreePrefetcher::install`), never before it.
pub(crate) struct Metadata(Mutex<MetaCache>);

impl Metadata {
    pub fn new(cache: MetaCache) -> Self {
        Self(Mutex::new(cache))
    }

    pub fn lock(&self) -> MutexGuard<'_, MetaCache> {
        self.0.lock().unwrap()
    }
}

/// Open handles by number: file handles or directory listings. A value is cloned or visited
/// under the lock and used once the lock is gone.
pub(crate) struct HandleTable<T> {
    entries: Mutex<HashMap<Fh, T>>,
}

impl<T> Default for HandleTable<T> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl<T> HandleTable<T> {
    fn lock(&self) -> MutexGuard<'_, HashMap<Fh, T>> {
        self.entries.lock().unwrap()
    }

    pub fn insert(&self, fh: Fh, value: T) {
        self.lock().insert(fh, value);
    }

    pub fn remove(&self, fh: Fh) -> Option<T> {
        self.lock().remove(&fh)
    }

    /// Whether any handle's value satisfies `matches`, checked under the lock.
    pub fn any(&self, matches: impl Fn(&T) -> bool) -> bool {
        self.lock().values().any(matches)
    }

    /// Runs `visit` on the handle's value under the lock: it must not block or lock anything.
    pub fn visit<R>(&self, fh: Fh, visit: impl FnOnce(&T) -> R) -> Option<R> {
        self.lock().get(&fh).map(visit)
    }
}

impl<T: Clone> HandleTable<T> {
    pub fn get_cloned(&self, fh: Fh) -> Option<T> {
        self.lock().get(&fh).cloned()
    }
}
