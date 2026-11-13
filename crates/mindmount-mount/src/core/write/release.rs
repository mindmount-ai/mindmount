use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use mindmount_proto::path::FsPath;
use tokio::sync::Mutex as AsyncMutex;

use uuid::Uuid;

use crate::attr::{Fh, Ino};
use crate::buffer::{BufferMode, SaveBase, WriteState};
use crate::core::group_commit::{Condition, Entry, EntryKind};
use crate::core::{Binding, Handle, MountCore, log_failure_records};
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
    /// Saved, queued, left to release, or nothing to save.
    Done,
    /// A save the queue does not take: uploaded directly, after the queue is sent when
    /// `wait_first` (an append, or a file whose queued save is not applied yet).
    Direct { wait_first: bool },
}

impl MountCore {
    /// Spec "When uploads happen": each `close` saves a written file. A file changed only by
    /// a truncate or a plain create (no `write` since its last upload) is saved at its last
    /// release instead: the shell's `>` opens the file, `dup2`s it and closes the original
    /// before the command writes, and saving at that close would put an empty version on
    /// the server before the real one. A small whole file goes into the group-commit queue
    /// (spec "What enters the queue"); anything else is uploaded now, so its errors reach the
    /// program. A flush of a read handle has nothing to save.
    pub async fn flush(&self, fh: Fh) -> Result<(), Errno> {
        let (ino, state) = match self.write_handle_state(fh) {
            Ok(found) => found,
            Err(_) if self.inner.handles.contains(fh) => return Ok(()),
            Err(errno) => return Err(errno),
        };
        match self.queue_or_defer(ino, &state, true).await? {
            AfterQueue::Done => Ok(()),
            AfterQueue::Direct { wait_first } => {
                if wait_first {
                    // Its errors belong to the queued saves, not to this one.
                    let _ = self.send_queue_and_wait().await;
                }
                self.save_now(ino, &state).await
            }
        }
    }

    /// Spec "Waiting": sends the queue and waits, from any handle (a read handle too, so
    /// `sync FILE` works), then uploads directly what the queue did not save: a program that
    /// asks for durability never has its save left to release.
    pub async fn fsync(&self, fh: Fh) -> Result<(), Errno> {
        match self.handle(fh)? {
            Handle::Write { ino, state, .. } => {
                self.queue_or_defer(ino, &state, false).await?;
                // A failed batch leaves this file dirty: the direct save reports its error.
                let _ = self.send_queue_and_wait().await;
                self.save_now(ino, &state).await
            }
            Handle::Read { .. } => self.send_queue_and_wait().await,
            Handle::Virtual(_) => Ok(()),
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
        if at_close && state.can_save_at_release() {
            state.defer_save_to_release();
            return Ok(AfterQueue::Done);
        }
        if !state.is_dirty() || !state.has_unqueued_changes() {
            return Ok(AfterQueue::Done);
        }
        if self.queue_save(&inode, &mut state) {
            return Ok(AfterQueue::Done);
        }
        let wait_first = state.is_appending() || state.in_group_commit();
        Ok(AfterQueue::Direct { wait_first })
    }

    /// A direct upload of whatever is still dirty.
    async fn save_now(&self, ino: Ino, state: &Arc<AsyncMutex<WriteState>>) -> Result<(), Errno> {
        let _pass = self.pass_for(ino).await?;
        let inode = self.lock_inode(ino).await;
        self.commit(&inode, &mut *state.lock().await).await
    }

    /// Spec "What enters the queue": a whole-file buffer within the known inline limit,
    /// with no upload of unknown outcome pending, of a file still at its path. Returns
    /// whether it was queued. A put while the file's previous save is in flight takes that
    /// save's version as its base once the answer is applied (`Queue::rebase_put`).
    pub(crate) fn queue_save(&self, inode: &InodeGuard, state: &mut WriteState) -> bool {
        debug_assert_eq!(inode.ino(), state.ino());
        let BufferMode::Whole { base } = state.mode() else {
            return false;
        };
        if state.pending().is_some() || state.size() > self.inner.group_commit.inline_limit() {
            return false;
        }
        let Binding::Live { path, .. } = self.binding(state.ino()) else {
            return false;
        };
        let condition = match base {
            SaveBase::NotOnServer => Condition::MustNotExist,
            SaveBase::OnServer { etag: Some(etag) } => Condition::IfMatch(etag.clone()),
            SaveBase::OnServer { etag: None } => Condition::None,
        };
        let entry = Entry {
            path,
            kind: EntryKind::Put { ino: state.ino() },
            condition,
            first_save: *base == SaveBase::NotOnServer,
            key: Uuid::new_v4(),
            body_len: state.size(),
        };
        state.mark_queued();
        self.inner.group_commit.push(entry, self);
        true
    }

    /// Under the InodeLock, so an open for write cannot pick up a state that is being dropped
    /// (Concurrency model rule 1). The last release saves only a save a flush left to it
    /// (a file changed only by a truncate or a plain create, see `flush`); any other dirty
    /// buffer not queued is discarded (spec "When uploads happen"). A queued file's state
    /// stays installed: the sender lets go of it (spec "Holding the file").
    pub(crate) async fn release_write(&self, ino: Ino, state: Arc<AsyncMutex<WriteState>>) {
        // The handle is gone either way: without a pass the release still drops its share.
        let _pass = self.pass_for(ino).await.ok().flatten();
        let inode = self.lock_inode(ino).await;
        let mut guard = state.lock().await;
        if !guard.leave_handle() {
            return;
        }
        if let Binding::Live { path, .. } = self.binding(ino)
            && guard.is_dirty()
            && guard.has_unqueued_changes()
        {
            if guard.saves_at_release() {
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
            return;
        }
        drop(guard);
        self.let_go_of_write(ino, &state);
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
        if let Err(errno) = self.commit(inode, state).await
            && !log_failure_records(errno)
        {
            self.inner
                .errors
                .record(LoggedOp::Release, path, errno, SAVE_AT_RELEASE_FAILED);
        }
    }
}
