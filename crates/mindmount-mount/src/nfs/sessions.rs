//! Spec "Read sessions" and "Write sessions": NFSv3 has no open or close. A core read handle
//! holds more than a file id (the version a large file is pinned to, the sequential and
//! read-ahead state), so a `READ` uses a handle kept per file rather than one open per
//! `READ`; a core write handle is kept per file the same way, and its close is the save.

use std::collections::HashMap;
#[cfg(any(test, feature = "test-seams"))]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use mindmount_proto::ids::ETag;
use mindmount_proto::path::FsPath;
use tokio::sync::{Mutex as AsyncMutex, OwnedRwLockReadGuard, RwLock};

use crate::attr::{Attr, Fh, Ino, OpenMode};
use crate::core::{MountCore, log_failure_records};
use crate::errno::{Errno, LoggedOp};

/// A file's read session slot. Its lock is held while a `READ` checks or opens the session,
/// so concurrent `READ`s of one file open one handle.
type Slot = Arc<AsyncMutex<Option<ReadSession>>>;

/// A file's write session slot. `WRITE`s and `SETATTR(size)`s share its lock, so they run
/// concurrently; opening, closing and releasing the session take it alone. A session is
/// open while it is in the slot, and closing while a close holds the lock alone: a `WRITE`
/// that arrives then waits for the close, then opens a new session.
type WriteSlot = Arc<RwLock<Option<WriteSession>>>;

/// The read and write sessions of this mount's files, at most one of each per file.
#[derive(Clone)]
pub struct Sessions {
    inner: Arc<Inner>,
}

struct Inner {
    core: MountCore,
    /// A session with no request for this long is closed.
    idle: Duration,
    slots: Mutex<HashMap<Ino, Slot>>,
    writes: Mutex<HashMap<Ino, WriteSlot>>,
    /// Files deleted while open (spec "Deleting an open file"), by inode.
    held: Mutex<HashMap<Ino, Held>>,
    /// Set at shutdown: the core saves what is left, so no session closes on its own.
    stopped: AtomicBool,
    /// Read handles opened, for tests.
    #[cfg(any(test, feature = "test-seams"))]
    opened: AtomicU64,
    #[cfg(any(test, feature = "test-seams"))]
    change_hold: ChangeHold,
}

/// Test seam: holds the answers of `WRITE`s and `SETATTR(size)`s, after the core's change
/// and before the idle time restarts, so a test can keep a change in flight.
#[cfg(any(test, feature = "test-seams"))]
#[derive(Default)]
struct ChangeHold {
    held: AtomicBool,
    open: tokio::sync::Notify,
    entered: tokio::sync::Notify,
}

#[cfg(any(test, feature = "test-seams"))]
impl ChangeHold {
    async fn pass(&self) {
        if !self.held.load(Ordering::SeqCst) {
            return;
        }
        let opened = self.open.notified();
        self.entered.notify_one();
        if self.held.load(Ordering::SeqCst) {
            opened.await;
        }
    }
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

/// An open core write handle on a file.
struct WriteSession {
    fh: Fh,
    /// When the last `WRITE` or `SETATTR(size)` of the file finished: the idle time counts
    /// from there, since requests run concurrently.
    finished_at: Mutex<Instant>,
}

impl WriteSession {
    fn new(fh: Fh) -> Self {
        Self {
            fh,
            finished_at: Mutex::new(Instant::now()),
        }
    }

    fn quiet_for(&self) -> Duration {
        self.finished_at.lock().unwrap().elapsed()
    }

    fn finished_now(&self) {
        *self.finished_at.lock().unwrap() = Instant::now();
    }
}

/// A file the client deleted while open: renamed to its silly-rename name, then unlinked
/// in the core. Its sessions get no idle close and its id keeps answering until the client
/// removes `name` from `folder`.
struct Held {
    folder: Ino,
    name: String,
    /// A `WRITE` or `SETATTR(size)` reached it since the delete: from then on `READ`s read
    /// its buffer, not the read session it had.
    written: bool,
}

impl Sessions {
    pub(crate) fn new(core: MountCore, idle: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                core,
                idle,
                slots: Mutex::default(),
                writes: Mutex::default(),
                held: Mutex::default(),
                stopped: AtomicBool::new(false),
                #[cfg(any(test, feature = "test-seams"))]
                opened: AtomicU64::new(0),
                #[cfg(any(test, feature = "test-seams"))]
                change_hold: ChangeHold::default(),
            }),
        }
    }

    /// How many read handles the sessions opened so far.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn read_count(&self) -> u64 {
        self.inner.opened.load(Ordering::Relaxed)
    }

    /// Holds the answers of changes from now on, until `release_changes`.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn hold_changes(&self) {
        self.inner.change_hold.held.store(true, Ordering::SeqCst);
    }

    /// Returns once a change waits at the hold.
    #[cfg(any(test, feature = "test-seams"))]
    pub async fn change_entered(&self) {
        self.inner.change_hold.entered.notified().await;
    }

    /// Lets every held change (and every later one) through.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn release_changes(&self) {
        self.inner.change_hold.held.store(false, Ordering::SeqCst);
        self.inner.change_hold.open.notify_waiters();
    }

    /// Whether `ino` has a write session, for tests.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn has_write_session(&self, ino: Ino) -> bool {
        let slot = self.writes().get(&ino).cloned();
        slot.is_some_and(|slot| slot.try_read().map_or(true, |session| session.is_some()))
    }

    /// One `READ` of `ino` through its session. A failed read closes the session, so the
    /// next `READ` opens the file again rather than repeat the failure. A deleted-but-open
    /// local-only file is read through its write session: its content is gone from disk, so
    /// no new handle can open it.
    pub(crate) async fn read(&self, ino: Ino, offset: u64, count: u32) -> Result<Bytes, Errno> {
        if self.is_held(ino) && self.inner.core.is_local_only(ino) {
            let session = self
                .existing_write_session(ino)
                .await
                .ok_or(Errno::ESTALE)?;
            return self.inner.core.read(fh_of(&session)?, offset, count).await;
        }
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
    /// no request while it is fresh. A session that reads a write buffer is not checked, nor
    /// is one of a deleted-but-open file: its record is gone, and the session keeps serving
    /// the version it opened, as a FUSE read handle does after `rm`.
    async fn serves_current_version(&self, ino: Ino, open: &ReadSession) -> Result<bool, Errno> {
        let Some(served) = &open.etag else {
            return Ok(true);
        };
        if self.is_held(ino) {
            return Ok(true);
        }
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
                // Spec "Deleting an open file": a held file's sessions get no idle close; a
                // file without a write session could not open a new read handle.
                if sessions_now.is_held(ino) {
                    wait = idle;
                    continue;
                }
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

    /// Closes `ino`'s read session, whichever it is: the next `READ` opens the file anew.
    async fn close_read(&self, ino: Ino) {
        let Some(slot) = self.slots().get(&ino).cloned() else {
            return;
        };
        *slot.lock().await = None;
        drop(slot);
        self.forget_empty_slot(ino);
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

    /// One `WRITE` through the file's write session, opened if it has none. Answers the
    /// file's attributes after it with no request: once the bytes are in the buffer, a slow
    /// server or a delete elsewhere must not fail the `WRITE`.
    pub(crate) async fn write(&self, ino: Ino, offset: u64, data: Bytes) -> Result<Attr, Errno> {
        let core = &self.inner.core;
        self.change(ino, async move |fh| {
            core.write(fh, offset, data).await?;
            core.written_attr(ino).await
        })
        .await
    }

    /// `SETATTR(size)` through the file's write session, opened if it has none; answered
    /// as a `WRITE` is.
    pub(crate) async fn set_size(&self, ino: Ino, size: u64) -> Result<Attr, Errno> {
        let core = &self.inner.core;
        self.change(ino, async move |fh| {
            core.set_size(ino, Some(fh), size).await?;
            core.written_attr(ino).await
        })
        .await
    }

    /// Opens `ino`'s write session if it has none (`CREATE` `UNCHECKED` of an existing file).
    pub(crate) async fn open_write(&self, ino: Ino) -> Result<(), Errno> {
        self.write_session(ino).await.map(drop)
    }

    /// Makes `fh`, a write handle `CREATE` opened, the file's write session. A session
    /// already there (another `CREATE` of the name at once) stays, and `fh` is released.
    pub(crate) async fn adopt(&self, ino: Ino, fh: Fh) {
        let slot = self.write_slot(ino);
        let mut alone = slot.write_owned().await;
        if alone.is_some() {
            drop(alone);
            self.inner.core.release(fh).await;
            return;
        }
        *alone = Some(WriteSession::new(fh));
        drop(alone);
        self.close_write_when_idle(ino, fh);
    }

    /// Runs `change` with the file's write handle, sharing the session with other changes of
    /// the file, and restarts its idle time when `change` finishes. A deleted-but-open file
    /// reads its buffer from its first change on.
    async fn change<T>(
        &self,
        ino: Ino,
        change: impl AsyncFnOnce(Fh) -> Result<T, Errno>,
    ) -> Result<T, Errno> {
        let session = self.write_session(ino).await?;
        let result = change(fh_of(&session)?).await;
        #[cfg(any(test, feature = "test-seams"))]
        self.inner.change_hold.pass().await;
        if let Some(open) = session.as_ref() {
            open.finished_now();
        }
        drop(session);
        if result.is_ok() && self.note_held_written(ino) {
            self.close_read(ino).await;
        }
        result
    }

    /// The file's write session, opened write-only if it has none: the core then keeps the
    /// version this mount served as the base of the save (`core/write/open.rs`), so a save
    /// over another mount's newer one is refused, never overwrites it. Opening one closes the
    /// file's read session: the next `READ` reads the buffer. A deleted-but-open file that
    /// has no write session (a server entry with a local-only name, never written) gets none
    /// (`EPERM`).
    async fn write_session(
        &self,
        ino: Ino,
    ) -> Result<OwnedRwLockReadGuard<Option<WriteSession>>, Errno> {
        let slot = self.write_slot(ino);
        let shared = Arc::clone(&slot).read_owned().await;
        if shared.is_some() {
            return Ok(shared);
        }
        drop(shared);
        let mut alone = Arc::clone(&slot).write_owned().await;
        if alone.is_none() {
            if self.is_held(ino) {
                return Err(Errno::EPERM);
            }
            let opened = self.open_write_handle(ino).await;
            let fh = match opened {
                Ok(fh) => fh,
                Err(errno) => {
                    drop((alone, slot));
                    self.forget_empty_write_slot(ino);
                    return Err(errno);
                }
            };
            *alone = Some(WriteSession::new(fh));
            self.close_write_when_idle(ino, fh);
            self.close_read(ino).await;
        }
        Ok(alone.downgrade())
    }

    async fn open_write_handle(&self, ino: Ino) -> Result<Fh, Errno> {
        let write_only = OpenMode {
            write: true,
            ..OpenMode::default()
        };
        Ok(self.inner.core.open(ino, write_only).await?.fh)
    }

    /// The file's write session if it has one, shared.
    async fn existing_write_session(
        &self,
        ino: Ino,
    ) -> Option<OwnedRwLockReadGuard<Option<WriteSession>>> {
        let slot = self.writes().get(&ino).cloned()?;
        let shared = slot.read_owned().await;
        shared.is_some().then_some(shared)
    }

    /// Closes the file's write session once no `WRITE` or `SETATTR(size)` reached it for
    /// the idle time. A held file is not closed: the client's `REMOVE` of its name is.
    fn close_write_when_idle(&self, ino: Ino, fh: Fh) {
        let sessions = Arc::downgrade(&self.inner);
        let idle = self.inner.idle;
        tokio::spawn(async move {
            let mut wait = idle;
            loop {
                tokio::time::sleep(wait).await;
                let Some(inner) = sessions.upgrade() else {
                    return;
                };
                match (Sessions { inner }).close_write_if_idle(ino, fh).await {
                    Some(left) => wait = left,
                    None => return,
                }
            }
        });
    }

    /// One check of the idle close: `Some(wait)` to check again after `wait`, `None` once the
    /// session is closed or gone.
    async fn close_write_if_idle(&self, ino: Ino, fh: Fh) -> Option<Duration> {
        let slot = self.writes().get(&ino).cloned()?;
        // A change in flight restarts the idle time when it finishes; a close in progress
        // ends this session.
        let Ok(mut alone) = slot.try_write_owned() else {
            return Some(self.inner.idle);
        };
        // Checked under the lock: `stop` takes every slot once after setting it.
        if self.inner.stopped.load(Ordering::SeqCst) {
            return None;
        }
        let quiet_for = match alone.as_ref() {
            Some(open) if open.fh == fh => open.quiet_for(),
            _ => return None,
        };
        if self.is_held(ino) {
            return Some(self.inner.idle);
        }
        if let Some(left) = self
            .inner
            .idle
            .checked_sub(quiet_for)
            .filter(|left| !left.is_zero())
        {
            return Some(left);
        }
        self.save_and_close(ino, &mut alone).await;
        drop(alone);
        self.forget_empty_write_slot(ino);
        None
    }

    /// Spec "Write sessions": a file is saved when its write session closes, which happens
    /// when no `WRITE` or `SETATTR(size)` reached it for the idle time, or before a `RENAME`
    /// of it or of a folder above it (save, then rename). The close is the core's `flush`
    /// then `release`, exactly a `close` on Linux: one save, through group commit. A refused
    /// save has no program to tell; the core logs it in `/.mindmount/errors`. This is the
    /// only place a session saves, so a size limit (save when the bytes written since the
    /// last save reach a cap) would be one check after each change that calls it.
    /// Shutdown saves through the core's own pass (`MountCore::shutdown`), which leaves the
    /// sessions nothing to save.
    async fn save_and_close(&self, ino: Ino, session: &mut Option<WriteSession>) {
        let Some(open) = session.take() else {
            return;
        };
        let core = &self.inner.core;
        if let Err(errno) = core.flush(open.fh).await
            && !log_failure_records(errno)
        {
            // An answer a program would act on (`EFBIG`, `ENOENT`, ...) is not logged by
            // the core; here no program gets it, so it goes in the errors file.
            let path = core.path_for_log(ino);
            core.inner
                .errors
                .record(LoggedOp::Release, &path, errno, SAVE_REFUSED_AT_CLOSE);
        }
        core.release(open.fh).await;
        // It read the buffer: the next `READ` reads the saved file.
        self.close_read(ino).await;
    }

    /// Saves and closes `ino`'s write session, if it has one (`RENAME` of the file).
    pub(crate) async fn save(&self, ino: Ino) {
        let Some(slot) = self.writes().get(&ino).cloned() else {
            return;
        };
        let mut alone = slot.write_owned().await;
        self.save_and_close(ino, &mut alone).await;
        drop(alone);
        self.forget_empty_write_slot(ino);
    }

    /// Saves and closes the write sessions of the files at or below `folder` (`RENAME` of a
    /// folder).
    pub(crate) async fn save_below(&self, folder: &FsPath) {
        let written: Vec<Ino> = self.writes().keys().copied().collect();
        for ino in written {
            let below = self
                .inner
                .core
                .path_of(ino)
                .is_ok_and(|path| path.is_same_or_descendant_of(folder));
            if below {
                self.save(ino).await;
            }
        }
    }

    /// Releases `ino`'s read and write sessions without a save (`REMOVE`, a replaced
    /// `RENAME` target, the `REMOVE` of a held file's name). The file is unlinked or
    /// replaced first, so the core discards its buffer, as for `rm` of an open file.
    pub(crate) async fn release(&self, ino: Ino) {
        self.held().remove(&ino);
        let slot = self.writes().get(&ino).cloned();
        if let Some(slot) = slot {
            let mut alone = slot.write_owned().await;
            if let Some(open) = alone.take() {
                self.inner.core.release(open.fh).await;
            }
        }
        self.forget_empty_write_slot(ino);
        self.close_read(ino).await;
    }

    /// Spec "Deleting an open file": marks `ino` held under `name` in `folder` and makes
    /// sure it has a write session (opened write-only, saving nothing), keeping any read
    /// session it has. A file that cannot be opened for writing (a server entry with a
    /// local-only name) is held with its read session only.
    pub(crate) async fn hold(&self, ino: Ino, folder: Ino, name: &str) {
        // The slot first: a `WRITE` arriving meanwhile finds the file not held yet and
        // opens its session, which the hold then keeps.
        let slot = self.write_slot(ino);
        let mut alone = Arc::clone(&slot).write_owned().await;
        self.held().insert(
            ino,
            Held {
                folder,
                name: name.to_owned(),
                written: false,
            },
        );
        if alone.is_some() {
            return;
        }
        match self.open_write_handle(ino).await {
            Ok(fh) => {
                *alone = Some(WriteSession::new(fh));
                self.close_write_when_idle(ino, fh);
            }
            Err(errno) => {
                tracing::debug!(
                    ?ino,
                    errno = errno.name(),
                    "a deleted open file has no write session"
                );
                drop((alone, slot));
                self.forget_empty_write_slot(ino);
            }
        }
    }

    /// Lets go of a hold whose delete failed: the file is live again, and its write session
    /// closes when idle as any other.
    pub(crate) fn unhold(&self, ino: Ino) {
        self.held().remove(&ino);
    }

    pub(crate) fn is_held(&self, ino: Ino) -> bool {
        self.held().contains_key(&ino)
    }

    /// The held file whose silly-rename name is `name` in `folder`.
    pub(crate) fn held_at(&self, folder: Ino, name: &str) -> Option<Ino> {
        self.held()
            .iter()
            .find(|(_, held)| held.folder == folder && held.name == name)
            .map(|(ino, _)| *ino)
    }

    /// Marks a held file written; true the first time.
    fn note_held_written(&self, ino: Ino) -> bool {
        self.held()
            .get_mut(&ino)
            .is_some_and(|held| !std::mem::replace(&mut held.written, true))
    }

    /// At shutdown: no session closes on its own from now on. An idle close or a change
    /// already under way finishes first (each slot is taken once), so the core's shutdown
    /// then finds its save queued or its buffer to save, never one half done. The caller
    /// bounds this wait by its deadline.
    pub(crate) async fn stop(&self) {
        self.inner.stopped.store(true, Ordering::SeqCst);
        let slots: Vec<WriteSlot> = self.writes().values().cloned().collect();
        for slot in slots {
            drop(slot.write().await);
        }
    }

    /// Releases every session without a save (after the core's shutdown saved them). A
    /// write session whose idle close still runs past the shutdown deadline is left to that
    /// close, which releases it: waiting for it would hold the shutdown up.
    pub(crate) async fn release_all(&self) {
        let written: Vec<(Ino, WriteSlot)> = self
            .writes()
            .iter()
            .map(|(ino, slot)| (*ino, Arc::clone(slot)))
            .collect();
        for (ino, slot) in written {
            // The guard owns the slot, so no other handle of it is left to count.
            let Ok(mut alone) = slot.try_write_owned() else {
                continue;
            };
            if let Some(open) = alone.take() {
                self.inner.core.release(open.fh).await;
            }
            drop(alone);
            self.forget_empty_write_slot(ino);
        }
        self.held().clear();
        let read: Vec<Ino> = self.slots().keys().copied().collect();
        for ino in read {
            self.close_read(ino).await;
        }
    }

    fn write_slot(&self, ino: Ino) -> WriteSlot {
        Arc::clone(self.writes().entry(ino).or_default())
    }

    /// Drops `ino`'s write slot when no session is in it and nobody holds it.
    fn forget_empty_write_slot(&self, ino: Ino) {
        let mut writes = self.writes();
        let unused = writes.get(&ino).is_some_and(|slot| {
            Arc::strong_count(slot) == 1 && slot.try_read().is_ok_and(|session| session.is_none())
        });
        if unused {
            writes.remove(&ino);
        }
    }

    fn writes(&self) -> MutexGuard<'_, HashMap<Ino, WriteSlot>> {
        self.inner.writes.lock().unwrap()
    }

    fn held(&self) -> MutexGuard<'_, HashMap<Ino, Held>> {
        self.inner.held.lock().unwrap()
    }
}

/// The errors-file line of a save refused at a session's close.
const SAVE_REFUSED_AT_CLOSE: &str = "the save at the session's close was refused";

/// The write handle of a shared session guard, which always holds one.
fn fh_of(session: &OwnedRwLockReadGuard<Option<WriteSession>>) -> Result<Fh, Errno> {
    session.as_ref().map(|open| open.fh).ok_or(Errno::EBADF)
}
