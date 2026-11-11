use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use mindmount_proto::path::FsPath;
use tokio::sync::Mutex as AsyncMutex;

use crate::attr::{Fh, Ino};
use crate::buffer::WriteState;
use crate::core::{Binding, MountCore, log_failure_records};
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

impl MountCore {
    /// Spec "When uploads happen": each `close` uploads a written file, so its errors reach
    /// the program. A file changed only by a truncate or a plain create (no `write` since
    /// its last upload) is saved at its last release instead: the shell's `>` opens the
    /// file, `dup2`s it and closes the original before the command writes, and saving at
    /// that close would put an empty version on the server before the real one. A flush of
    /// a read handle has nothing to save.
    pub async fn flush(&self, fh: Fh) -> Result<(), Errno> {
        self.save_handle(fh, true).await
    }

    /// Always uploads a dirty file now: a program that asks for durability never has its
    /// save left to release.
    pub async fn fsync(&self, fh: Fh) -> Result<(), Errno> {
        self.save_handle(fh, false).await
    }

    async fn save_handle(&self, fh: Fh, may_wait_for_release: bool) -> Result<(), Errno> {
        match self.write_handle_state(fh) {
            Ok((ino, state)) => {
                let _pass = self.pass_for(ino).await?;
                let inode = self.lock_inode(ino).await;
                let mut state = state.lock().await;
                if may_wait_for_release && state.can_save_at_release() {
                    state.defer_save_to_release();
                    return Ok(());
                }
                self.commit(&inode, &mut state).await
            }
            Err(_) if self.inner.handles.contains(fh) => Ok(()),
            Err(errno) => Err(errno),
        }
    }

    /// Under the InodeLock, so an open for write cannot pick up a state that is being dropped
    /// (Concurrency model rule 1). The last release uploads only a save a flush left to it
    /// (a file changed only by a truncate or a plain create, see `flush`); any other dirty
    /// buffer is discarded (spec "When uploads happen").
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
        drop(guard);
        // After the save: a saved pending create is a server file now, not detached below.
        let binding = self.binding(ino);
        // Only the state this handle shared: a newer one (after a rejected save, or a create
        // over a name whose file was deleted elsewhere) belongs to other handles.
        let installed = self.inner.files.uninstall_write(ino, &state);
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
    /// buffer failure on the local disk logs two).
    async fn save_at_release(&self, inode: &InodeGuard, state: &mut WriteState, path: &FsPath) {
        if let Err(errno) = self.commit(inode, state).await
            && !log_failure_records(errno)
        {
            self.inner
                .errors
                .record(LoggedOp::Release, path, errno, SAVE_AT_RELEASE_FAILED);
        }
    }
}
