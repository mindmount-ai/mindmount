//! Spec "Read sessions": NFSv3 has no open or close, and a core read handle holds more than
//! a file id (the version a large file is pinned to, the sequential and read-ahead state),
//! so a `READ` uses a handle kept per file rather than one open per `READ`.

use std::collections::HashMap;
#[cfg(any(test, feature = "test-seams"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use mindmount_proto::ids::ETag;
use tokio::sync::Mutex as AsyncMutex;

use crate::attr::{Fh, Ino, OpenMode};
use crate::core::MountCore;
use crate::errno::Errno;

/// A file's session slot. Its lock is held while a `READ` checks or opens the session, so
/// concurrent `READ`s of one file open one handle.
type Slot = Arc<AsyncMutex<Option<ReadSession>>>;

/// The read sessions of this mount's files, at most one per file.
#[derive(Clone)]
pub struct Sessions {
    inner: Arc<Inner>,
}

struct Inner {
    core: MountCore,
    /// A session with no `READ` for this long is closed.
    idle: Duration,
    slots: Mutex<HashMap<Ino, Slot>>,
    /// Read handles opened, for tests.
    #[cfg(any(test, feature = "test-seams"))]
    opened: AtomicU64,
}

struct ReadSession {
    handle: Arc<ReadHandle>,
    /// The version the handle serves; `None` for a handle that reads a write buffer or a
    /// local-only file, which has no server version to compare.
    etag: Option<ETag>,
    used_at: Instant,
}

/// A core read handle, released when its last user lets it go: the session, or a `READ`
/// still in flight after the session closed.
struct ReadHandle {
    core: MountCore,
    fh: Fh,
}

impl Drop for ReadHandle {
    fn drop(&mut self) {
        let (core, fh) = (self.core.clone(), self.fh);
        // Without a runtime the server has stopped, and the core goes with it.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { core.release(fh).await });
        }
    }
}

impl Sessions {
    pub(crate) fn new(core: MountCore, idle: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                core,
                idle,
                slots: Mutex::default(),
                #[cfg(any(test, feature = "test-seams"))]
                opened: AtomicU64::new(0),
            }),
        }
    }

    /// How many read handles the sessions opened so far.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn read_count(&self) -> u64 {
        self.inner.opened.load(Ordering::Relaxed)
    }

    /// One `READ` of `ino` through its session. A failed read closes the session, so the
    /// next `READ` opens the file again rather than repeat the failure.
    pub(crate) async fn read(&self, ino: Ino, offset: u64, count: u32) -> Result<Bytes, Errno> {
        let handle = self.handle_for(ino).await?;
        let result = self.inner.core.read(handle.fh, offset, count).await;
        if result.is_err() {
            self.close_if(ino, &Arc::downgrade(&handle), |_| true).await;
        }
        result
    }

    /// The file's session handle: kept while it serves the file's current version, opened
    /// again on a change, so the client never gets old bytes under new attributes.
    async fn handle_for(&self, ino: Ino) -> Result<Arc<ReadHandle>, Errno> {
        let slot = self.slot(ino);
        let result = self.session_handle(ino, &slot).await;
        if result.is_err() {
            drop(slot);
            self.forget_empty_slot(ino);
        }
        result
    }

    /// `handle_for` in `ino`'s slot. A failure leaves no session in it.
    async fn session_handle(&self, ino: Ino, slot: &Slot) -> Result<Arc<ReadHandle>, Errno> {
        let mut session = slot.lock().await;
        if let Some(open) = session.as_mut() {
            match self.serves_current_version(ino, open).await {
                Ok(true) => {
                    open.used_at = Instant::now();
                    return Ok(Arc::clone(&open.handle));
                }
                Ok(false) => *session = None,
                Err(errno) => {
                    *session = None;
                    return Err(errno);
                }
            }
        }
        let core = &self.inner.core;
        let opened = core.open(ino, OpenMode::read_only()).await?;
        let handle = Arc::new(ReadHandle {
            core: core.clone(),
            fh: opened.fh,
        });
        let etag = core.served_etag(opened.fh)?;
        #[cfg(any(test, feature = "test-seams"))]
        self.inner.opened.fetch_add(1, Ordering::Relaxed);
        *session = Some(ReadSession {
            handle: Arc::clone(&handle),
            etag,
            used_at: Instant::now(),
        });
        self.close_when_idle(ino, Arc::downgrade(&handle));
        Ok(handle)
    }

    /// Compares the session's version with the file's record: the core's cached record, so
    /// no request while it is fresh. A session that reads a write buffer is not checked.
    async fn serves_current_version(&self, ino: Ino, open: &ReadSession) -> Result<bool, Errno> {
        let Some(served) = &open.etag else {
            return Ok(true);
        };
        Ok(self.inner.core.current_etag(ino).await?.as_ref() == Some(served))
    }

    /// Closes the session of `handle` once it had no `READ` for the idle time.
    fn close_when_idle(&self, ino: Ino, handle: Weak<ReadHandle>) {
        let sessions = Arc::downgrade(&self.inner);
        let idle = self.inner.idle;
        tokio::spawn(async move {
            let mut wait = idle;
            loop {
                tokio::time::sleep(wait).await;
                let Some(inner) = sessions.upgrade() else {
                    return;
                };
                let sessions_now = Sessions { inner };
                let mut left = None;
                let closed = sessions_now
                    .close_if(ino, &handle, |open| {
                        let unused = open.used_at.elapsed();
                        left = idle.checked_sub(unused).filter(|left| !left.is_zero());
                        left.is_none()
                    })
                    .await;
                if closed {
                    return;
                }
                wait = left.unwrap_or(idle);
            }
        });
    }

    /// Closes `ino`'s session if it is still the one of `handle` and `close` agrees. Returns
    /// whether the session is gone (closed now, or replaced earlier).
    async fn close_if(
        &self,
        ino: Ino,
        handle: &Weak<ReadHandle>,
        close: impl FnOnce(&ReadSession) -> bool,
    ) -> bool {
        let Some(slot) = self.slots().get(&ino).cloned() else {
            return true;
        };
        let mut session = slot.lock().await;
        let same = session
            .as_ref()
            .is_some_and(|open| Arc::as_ptr(&open.handle) == handle.as_ptr());
        if !same {
            return true;
        }
        if !session.as_ref().is_some_and(close) {
            return false;
        }
        *session = None;
        drop(session);
        drop(slot);
        self.forget_empty_slot(ino);
        true
    }

    /// Whether `ino` has a slot, for tests: a file whose session failed keeps none.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn has_slot(&self, ino: Ino) -> bool {
        self.slots().contains_key(&ino)
    }

    fn slot(&self, ino: Ino) -> Slot {
        Arc::clone(self.slots().entry(ino).or_default())
    }

    /// Drops `ino`'s slot when no session is in it and no `READ` holds it, so a file read
    /// once costs nothing after its session closed. Slots are only handed out under the
    /// same lock, so none can be taken meanwhile.
    fn forget_empty_slot(&self, ino: Ino) {
        let mut slots = self.slots();
        let unused = slots.get(&ino).is_some_and(|slot| {
            Arc::strong_count(slot) == 1 && slot.try_lock().is_ok_and(|session| session.is_none())
        });
        if unused {
            slots.remove(&ino);
        }
    }

    fn slots(&self) -> MutexGuard<'_, HashMap<Ino, Slot>> {
        self.inner.slots.lock().unwrap()
    }
}
