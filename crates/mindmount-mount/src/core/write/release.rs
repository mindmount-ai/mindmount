use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use mindmount_proto::path::FsPath;
use tokio::sync::Mutex as AsyncMutex;

use uuid::Uuid;

use crate::attr::{Fh, Ino};
use crate::buffer::{SaveBase, WriteState};
use crate::core::group_commit::{Condition, Entry, EntryKind};
use crate::core::{Binding, Handle, HandleEpoch, MountCore, log_failure_records};
use crate::errno::{Errno, LoggedOp};
use crate::inodes::Origin;
use crate::locks::InodeGuard;

const DISCARDED_AT_RELEASE: &str = "unsaved changes discarded at the last close: no flush or fsync saved them (a failed upload, or writes through a memory mapping after close)";
const SAVE_AT_RELEASE_FAILED: &str = "the save left to the last close (a truncate or an empty create, no write) failed; the change is discarded";

/// Released write handles remembered by `ReleasedWrites`.
const RECENTLY_RELEASED_WRITES: usize = 64;

/// Write handles released lately, oldest first. A write through one can still arrive (a
/// memory mapping's pages written back after the last close): it is discarded, and logged
/// once.
#[derive(Default)]
pub(crate) struct ReleasedWrites {
    released: Mutex<VecDeque<ReleasedWrite>>,
}

struct ReleasedWrite {
    fh: Fh,
    ino: Ino,
}

impl ReleasedWrites {
    /// Remembers the handle, forgetting the oldest beyond `RECENTLY_RELEASED_WRITES`.
    pub fn remember(&self, fh: Fh, ino: Ino) {
        let mut released = self.released.lock().unwrap();
        if released.len() >= RECENTLY_RELEASED_WRITES {
            released.pop_front();
        }
        released.push_back(ReleasedWrite { fh, ino });
    }

    /// The file of a recently released write handle, forgotten once asked for.
    pub fn take(&self, fh: Fh) -> Option<Ino> {
        let mut released = self.released.lock().unwrap();
        let position = released.iter().position(|released| released.fh == fh)?;
        released.remove(position).map(|released| released.ino)
    }
}

/// What a flush leaves to do once its locks are gone.
enum AfterQueue {
    /// Nothing to save, left to release, or refused and unchanged since.
    Done,
    /// This flush queued the save, or found its content already queued or in flight.
    /// `must_match`: that entry saves on top of a server version (`If-Match`), read under the
    /// InodeLock.
    Queued { must_match: bool },
    /// A save the queue does not take: uploaded directly (`save_now`), after the queue is
    /// sent when `wait_first` (a file over a name a queued delete hides).
    Direct { wait_first: bool },
    /// The queue is full: wait for room for a body this large at this path, holding
    /// nothing, and start again (spec "Back-pressure").
    WaitForRoom(FsPath, u64),
}

impl MountCore {
    /// Spec "When uploads happen": each `close` saves a written file. A file changed only by
    /// a truncate or a plain create (no `write` since its last upload) is saved at its last
    /// release instead: the shell's `>` opens the file, `dup2`s it and closes the original
    /// before the command writes, and saving at that close would put an empty version on
    /// the server before the real one. A small whole file goes into the group-commit queue
    /// (spec "What enters the queue"); anything else is uploaded now, so its errors reach the
    /// program. A queued save on top of a server version (`If-Match`) is sent and waited for
    /// before the close returns, so a save another mount made first fails this close with
    /// `ESTALE`; any other queued save returns first. Any handle's close also returns its
    /// file's kept error (spec "Failures of one item"): a queued save that failed after an
    /// earlier close.
    pub async fn flush(&self, fh: Fh) -> Result<(), Errno> {
        match self.handle(fh)? {
            Handle::Write {
                ino,
                state,
                opened_at,
                ..
            } => {
                let saved = self.flush_write(ino, &state).await;
                self.with_kept_error(ino, opened_at, saved)
            }
            Handle::Read { ino, opened_at, .. } => self.with_kept_error(ino, opened_at, Ok(())),
            // Nothing to save: the content stays in this mount's work folder.
            Handle::Virtual(_) | Handle::LocalOnly { .. } => Ok(()),
        }
    }

    async fn flush_write(
        &self,
        ino: Ino,
        state: &Arc<AsyncMutex<WriteState>>,
    ) -> Result<(), Errno> {
        loop {
            match self.queue_or_defer(ino, state, true).await? {
                AfterQueue::Done | AfterQueue::Queued { must_match: false } => return Ok(()),
                AfterQueue::Queued { must_match: true } => {
                    // Spec "When uploads happen": an edit of a server version can be refused
                    // when another mount saved first; its `close` waits so the program sees
                    // `ESTALE`. A failed wait (a lost answer, retried in the background) is
                    // not this file's failure: only its kept error is.
                    let _ = self.send_queue_and_wait().await;
                    // A save of this file the sender handed to its own task (too large for a
                    // batch) keeps its error before it lets go of the file's lock.
                    drop(self.lock_inode(ino).await);
                    // The kept error is one per file, and another handle may have taken it
                    // during the wait: a lost buffer still answers this close.
                    return state.lock().await.ensure_live();
                }
                AfterQueue::WaitForRoom(path, body_len) => {
                    self.inner.group_commit.wait_for_room(&path, body_len).await;
                }
                AfterQueue::Direct { wait_first } => {
                    if wait_first {
                        // Its errors belong to the queued saves, not to this one.
                        let _ = self.send_queue_and_wait().await;
                    }
                    return self.save_now(ino, state, None).await;
                }
            }
        }
    }

    /// Spec "Waiting": sends the queue and waits, from any handle (a read handle too, so
    /// `sync FILE` works), then uploads directly what the queue does not take: a program that
    /// asks for durability never has its save left to release. It returns the file's kept
    /// error, if any.
    pub async fn fsync(&self, fh: Fh) -> Result<(), Errno> {
        match self.handle(fh)? {
            Handle::Write {
                ino,
                state,
                opened_at,
                ..
            } => self.fsync_write(ino, &state, opened_at).await,
            Handle::Read { ino, opened_at, .. } => {
                let sent = self.send_queue_and_wait().await;
                self.with_kept_error(ino, opened_at, sent)
            }
            Handle::Virtual(_) | Handle::LocalOnly { .. } => Ok(()),
        }
    }

    async fn fsync_write(
        &self,
        ino: Ino,
        state: &Arc<AsyncMutex<WriteState>>,
        opened_at: HandleEpoch,
    ) -> Result<(), Errno> {
        let queued = loop {
            match self.queue_or_defer(ino, state, false).await {
                Ok(AfterQueue::WaitForRoom(path, body_len)) => {
                    self.inner.group_commit.wait_for_room(&path, body_len).await;
                }
                queued => break queued,
            }
        };
        if let Err(errno) = queued {
            return self.with_kept_error(ino, opened_at, Err(errno));
        }
        let waited = self.send_queue_and_wait().await.err();
        // A save of this file the sender handed to its own task (too large for a batch)
        // keeps its error before it lets go of the file's lock: wait for that lock first.
        drop(self.lock_inode(ino).await);
        // A queued save of this file that failed is the answer: the file is never saved some
        // other way behind it (spec "A whole batch refused": no second path).
        if let Some(errno) = self.inner.files.take_error(ino, opened_at) {
            return Err(errno);
        }
        let saved = self.save_now(ino, state, waited).await;
        self.with_kept_error(ino, opened_at, saved)
    }

    /// `result`, unless the file has a kept error for a handle opened at `opened_at`: that
    /// error is returned instead, once.
    fn with_kept_error(
        &self,
        ino: Ino,
        opened_at: HandleEpoch,
        result: Result<(), Errno>,
    ) -> Result<(), Errno> {
        match self.inner.files.take_error(ino, opened_at) {
            Some(errno) => Err(errno),
            None => result,
        }
    }

    /// Under a path pass and the InodeLock: leaves the save to release (`at_close`), queues
    /// it, or says it must be uploaded directly.
    async fn queue_or_defer(
        &self,
        ino: Ino,
        state: &Arc<AsyncMutex<WriteState>>,
        at_close: bool,
    ) -> Result<AfterQueue, Errno> {
        let _pass = self.pass_for(ino).await?;
        let inode = self.lock_inode(ino).await;
        let mut state = state.lock().await;
        state.ensure_live()?;
        // Its batch was refused and nothing changed since: never sent again on the mount's
        // own initiative (spec "A whole batch refused").
        if state.is_refused() {
            return Ok(AfterQueue::Done);
        }
        if at_close && state.can_save_at_release() {
            state.defer_save_to_release();
            return Ok(AfterQueue::Done);
        }
        if !state.is_dirty() {
            return Ok(AfterQueue::Done);
        }
        // Already queued or in flight: done only while the queue may still take the file
        // (it may have grown past the inline limit since it was queued), and counts all of
        // it (else it is queued again below, so the byte cap counts what it grew by).
        if !state.has_unqueued_changes() && self.may_queue(&state) && !self.grew_in_queue(&state) {
            return Ok(self.queued(&state));
        }
        if self.may_queue(&state)
            && let Some(path) = self.room_needed(&state)
        {
            return Ok(AfterQueue::WaitForRoom(path, state.size()));
        }
        if self.may_queue(&state) {
            // A batch item is the whole file: its holes are fetched here, by this close (which
            // gets any error), not one file at a time by the sender before a batch goes.
            let len = state.size();
            self.fill_holes(Some(&inode), &mut state, 0..len).await?;
        }
        if self.queue_save(&inode, &mut state) {
            return Ok(self.queued(&state));
        }
        // A file over a name this mount's queued delete hides goes after that delete, or its
        // save meets the old file.
        let hidden = matches!(
            self.binding(ino),
            Binding::Live { path, .. } if self.inner.group_commit.hides(&path)
        );
        Ok(AfterQueue::Direct { wait_first: hidden })
    }

    /// `AfterQueue::Queued` for a file whose save is queued. Under the file's InodeLock, so the
    /// entry read is the one this flush queued or found.
    fn queued(&self, state: &WriteState) -> AfterQueue {
        let must_match = matches!(
            self.binding(state.ino()),
            Binding::Live { path, .. } if self.inner.group_commit.carries_if_match(&path)
        );
        AfterQueue::Queued { must_match }
    }

    /// A direct upload of whatever is still dirty. A file whose save is queued or in a batch
    /// in flight is never uploaded beside it (two saves on one base, one a false conflict):
    /// the locks are let go, the queue is sent and waited for, and the file checked again.
    /// `failed`: the error of a wait the caller just did. A file still queued after a failed
    /// wait (a lost answer: the sender tries again in the background) returns that error.
    pub(crate) async fn save_now(
        &self,
        ino: Ino,
        state: &Arc<AsyncMutex<WriteState>>,
        mut failed: Option<Errno>,
    ) -> Result<(), Errno> {
        loop {
            let _pass = self.pass_for(ino).await?;
            let inode = self.lock_inode(ino).await;
            let mut guard = state.lock().await;
            guard.ensure_live()?;
            // A state marked as in group commit while the queue is idle has no batch to race:
            // waiting again would return at once and spin.
            if !guard.in_group_commit() || self.inner.group_commit.is_idle() {
                return self.commit(&inode, &mut guard).await;
            }
            if let Some(errno) = failed {
                return Err(errno);
            }
            drop((guard, inode, _pass));
            failed = self.send_queue_and_wait().await.err();
        }
    }

    /// The file's path when a save of it would add an entry to a full queue (spec
    /// "Back-pressure").
    fn room_needed(&self, state: &WriteState) -> Option<FsPath> {
        let Binding::Live { path, .. } = self.binding(state.ino()) else {
            return None;
        };
        let body_len = state.size();
        self.inner
            .group_commit
            .is_full_for(&path, body_len)
            .then_some(path)
    }

    /// The queue may take this buffer: within the known inline limit, with no upload of
    /// unknown outcome pending (that one is replayed directly, rule 4).
    pub(crate) fn may_queue(&self, state: &WriteState) -> bool {
        !self.inner.group_commit.is_closed()
            && state.pending().is_none()
            && state.size() <= self.inner.group_commit.inline_limit()
    }

    /// Spec "What enters the queue": a buffer within the known inline limit,
    /// with no upload of unknown outcome pending, of a file still at its path. Returns
    /// whether it was queued. A put while the file's previous save is in flight takes that
    /// save's version as its base once the answer is applied (`Queue::rebase_put`).
    pub(crate) fn queue_save(&self, inode: &InodeGuard, state: &mut WriteState) -> bool {
        debug_assert_eq!(inode.ino(), state.ino());
        if !self.may_queue(state) {
            return false;
        }
        self.hand_to_sender(inode, state)
    }

    /// Queues the file whatever its size or mode: the sender saves directly what the queue
    /// may not take (`copy_put`). For a save that must not run beside the batch in flight
    /// carrying its file, from a caller holding locks it cannot let go of. Returns false for
    /// a file no longer at its path.
    pub(crate) fn hand_to_sender(&self, inode: &InodeGuard, state: &mut WriteState) -> bool {
        debug_assert_eq!(inode.ino(), state.ino());
        if self.inner.group_commit.is_closed() {
            return false;
        }
        let Some(entry) = self.save_entry(state) else {
            return false;
        };
        state.mark_queued();
        self.inner.group_commit.push(entry, self);
        true
    }

    /// The queue entry saving `state` on its base, with a new key; none for a file no longer
    /// at its path. Under the file's InodeLock.
    pub(crate) fn save_entry(&self, state: &WriteState) -> Option<Entry> {
        let Binding::Live { path, .. } = self.binding(state.ino()) else {
            return None;
        };
        let condition = base_condition(state.base());
        let first_save = matches!(state.base(), SaveBase::NotOnServer);
        Some(Entry {
            path,
            kind: EntryKind::Put { ino: state.ino() },
            condition,
            first_save,
            key: Uuid::new_v4(),
            body_len: state.size(),
            sent: false,
        })
    }

    /// Under the InodeLock, so an open for write cannot pick up a state that is being dropped
    /// (Concurrency model rule 1). The last release saves only a save a flush left to it
    /// (a file changed only by a truncate or a plain create, see `flush`); any other dirty
    /// buffer not queued is discarded (spec "When uploads happen"). A queued file's state
    /// stays installed: the sender lets go of it (spec "Holding the file").
    pub(crate) async fn release_write(&self, ino: Ino, state: Arc<AsyncMutex<WriteState>>) {
        let mut left = false;
        loop {
            // The handle is gone either way: without a pass the release still drops its share.
            let _pass = self.pass_for(ino).await.ok().flatten();
            let inode = self.lock_inode(ino).await;
            let mut guard = state.lock().await;
            if !left {
                left = true;
                if !guard.leave_handle() {
                    return;
                }
            } else if guard.has_handles() {
                // Opened again while this release waited for room: the new handle saves it.
                return;
            }
            // A refused buffer already has its line: let go of it quietly.
            if let Binding::Live { path, .. } = self.binding(ino)
                && guard.is_dirty()
                && guard.has_unqueued_changes()
                && !guard.is_refused()
            {
                if guard.saves_at_release() {
                    let queues = self.may_queue(&guard) || guard.in_group_commit();
                    let body_len = guard.size();
                    if queues && self.inner.group_commit.is_full_for(&path, body_len) {
                        drop((guard, inode, _pass));
                        self.inner.group_commit.wait_for_room(&path, body_len).await;
                        continue;
                    }
                    self.save_at_release(&inode, &mut guard, &path).await;
                } else {
                    // Its errors could not reach the program any more: always worth a line.
                    self.inner.errors.record(
                        LoggedOp::Release,
                        &path,
                        Errno::EIO,
                        DISCARDED_AT_RELEASE,
                    );
                }
            }
            if guard.in_group_commit() {
                self.hold_queued_in_memory(&mut guard);
                return;
            }
            drop(guard);
            self.let_go_of_write(ino, &state);
            return;
        }
    }

    /// Spec "Holding the file": a queued file with no handle left keeps its content in
    /// memory, not an open temp file, so the files the queue holds cost no open files. Only a
    /// file the batch may carry, of no more bytes than the queue counts for it: the byte cap
    /// bounds that memory. Its holes are held as zeros until the sender fills them.
    fn hold_queued_in_memory(&self, state: &mut WriteState) {
        if state.size() > self.inner.group_commit.inline_limit() || self.grew_in_queue(state) {
            return;
        }
        if let Err(error) = state.hold_in_memory() {
            tracing::debug!(%error, ino = ?state.ino(), "a queued file keeps its temp file open");
        }
    }

    /// The file is larger than its queued entry counts: written after it was queued.
    fn grew_in_queue(&self, state: &WriteState) -> bool {
        let Binding::Live { path, .. } = self.binding(state.ino()) else {
            return false;
        };
        self.inner
            .group_commit
            .queued_smaller_than(&path, state.size())
    }

    /// Drops a write state no handle and no queued save needs any more.
    pub(crate) fn let_go_of_write(&self, ino: Ino, state: &Arc<AsyncMutex<WriteState>>) {
        // After the save: a saved pending create is a server file now, not detached below.
        let binding = self.binding(ino);
        // Only the state this handle shared: a newer one (after a rejected save, or a create
        // over a name whose file was deleted elsewhere) belongs to other handles.
        let installed = self.inner.files.uninstall_write(ino, state);
        // An orphan's path may name a newer file by now: only a still-attached pending
        // create is detached.
        if installed
            && let Binding::Live {
                path,
                origin: Origin::PendingCreate,
            } = &binding
        {
            self.inner.inodes.lock().detach(path);
        }
        self.forget_orphaned_file(ino);
    }

    /// No program is left to see this save's error, so every failure gets at least one line
    /// in the error log: the commit's own line when it wrote one, else a `release` line (a
    /// buffer failure on the local disk logs two). A save the queue takes is queued.
    async fn save_at_release(&self, inode: &InodeGuard, state: &mut WriteState, path: &FsPath) {
        if self.queue_save(inode, state) {
            return;
        }
        // In a batch in flight: an upload now would race it, so the sender saves it after.
        if state.in_group_commit() && self.hand_to_sender(inode, state) {
            return;
        }
        if let Err(errno) = self.commit(inode, state).await
            && !log_failure_records(errno)
        {
            self.inner
                .errors
                .record(LoggedOp::Release, path, errno, SAVE_AT_RELEASE_FAILED);
        }
    }
}

/// The condition of a whole-file save on `base`.
fn base_condition(base: &SaveBase) -> Condition {
    match base {
        SaveBase::NotOnServer => Condition::MustNotExist,
        SaveBase::OnServer { etag: Some(etag) } => Condition::IfMatch(etag.clone()),
        SaveBase::OnServer { etag: None } => Condition::None,
    }
}
