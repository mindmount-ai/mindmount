//! Whether a file is executable (`docs/specs/2026-12-27-executable-files.md`). The server stores
//! it; a file the server does not have yet keeps it on its inode, and its first save carries it.

use std::sync::atomic::Ordering;

use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;

use super::binding::Binding;
use super::own_changes::OwnChange;
use super::{MountCore, RecordOnFailure};
use crate::attr::{Ino, Kind, OpenMode};
use crate::errno::{Errno, Op};
use crate::feed::Asks;
use crate::inodes::Origin;

impl MountCore {
    /// An entry with the flag shows that the server stores it.
    pub(crate) fn note_server_knows_executable(&self, meta: &EntryMeta) {
        if meta.executable.is_some() {
            self.inner
                .server_knows_executable
                .store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn server_knows_executable(&self) -> bool {
        self.inner.server_knows_executable.load(Ordering::Relaxed)
    }

    /// A file just created in this mount takes the flag of the create's mode.
    pub(crate) fn set_new_file_executable(&self, ino: Ino, mode: OpenMode) {
        let executable = mode.executable && !self.inner.config.no_exec;
        self.inner.inodes.lock().set_executable(ino, executable);
    }

    /// The flag the first save of a new file carries, `false` too: the save may replace a file
    /// this mount deleted, whose flag would stay. `None` for a file the server has.
    pub(crate) fn new_file_executable(&self, ino: Ino) -> Option<bool> {
        let inodes = self.inner.inodes.lock();
        let inode = inodes.get(ino)?;
        (inode.origin == Origin::PendingCreate).then_some(inode.executable)
    }

    /// `chmod`'s executable bit. Only a change of a file's flag does anything, and on a
    /// `--no-exec` mount nothing does. A new file still to be saved keeps it for that save. A
    /// save on its way is waited for: a new file's may carry the old flag, and the answer of any
    /// save shows the flag from before this change.
    pub(crate) async fn set_executable(&self, ino: Ino, executable: bool) -> Result<(), Errno> {
        if self.inner.config.no_exec || !self.is_file(ino) {
            return Ok(());
        }
        loop {
            let pass = self.pass_for(ino).await?;
            let inode = self.lock_inode(ino).await;
            let (path, origin) = match self.binding(ino) {
                Binding::Live { path, origin } => (path, origin),
                Binding::Orphaned => {
                    self.set_executable_here(ino, executable);
                    return Ok(());
                }
                Binding::Virtual(_) | Binding::Unknown => return Ok(()),
            };
            match origin {
                Origin::LocalFolder => return Ok(()),
                Origin::LocalOnly => {
                    self.set_executable_here(ino, executable);
                    return Ok(());
                }
                Origin::Server | Origin::PendingCreate => {}
            }
            if self.new_file_executable(ino) == Some(executable) {
                return Ok(());
            }
            if !self.save_was_sent(ino, &path).await {
                if origin == Origin::Server {
                    return self.set_executable_on_server(&path, executable).await;
                }
                self.set_executable_here(ino, executable);
                return Ok(());
            }
            // A lost direct save is settled under the lock it needs; a batch is waited for
            // holding nothing (spec "Waiting").
            self.settle_pending_upload(&inode).await?;
            drop(inode);
            drop(pass);
            self.send_queue_and_wait().await?;
        }
    }

    fn is_file(&self, ino: Ino) -> bool {
        let inodes = self.inner.inodes.lock();
        inodes
            .get(ino)
            .is_some_and(|inode| inode.kind == Kind::File)
    }

    /// The server may already have a save of the file whose answer this mount has not applied.
    async fn save_was_sent(&self, ino: Ino, path: &FsPath) -> bool {
        if self.inner.group_commit.retrying_at_or_below(path) {
            return true;
        }
        match self.write_state(ino) {
            Some(state) => {
                let state = state.lock().await;
                // As `save_now`: a state marked as sent while the queue is idle has no batch to
                // wait for.
                let in_batch = state.is_sending() && !self.inner.group_commit.is_idle();
                in_batch || state.pending().is_some()
            }
            None => false,
        }
    }

    /// The flag of a file the server does not have (any more).
    fn set_executable_here(&self, ino: Ino, executable: bool) {
        let can_write = !self.inner.config.read_only;
        let mut inodes = self.inner.inodes.lock();
        inodes.set_executable(ino, executable);
        let last = inodes.get(ino).and_then(|inode| inode.last_attr);
        if let Some(mut attr) = last.filter(|attr| attr.kind == Kind::File) {
            attr.perm = crate::attr::mode_for(Kind::File, can_write, executable, self.owner());
            inodes.remember_attr(attr);
        }
    }

    async fn set_executable_on_server(&self, path: &FsPath, executable: bool) -> Result<(), Errno> {
        let meta = self.existing_meta(path).await?;
        // `None`: a server that does not store the flag.
        if meta.executable.is_none_or(|now| now == executable) {
            return Ok(());
        }
        if self.inner.config.read_only {
            return Err(Errno::EROFS);
        }
        if !meta.can_write {
            return Err(Errno::EACCES);
        }
        let in_flight = self.inner.feed.track(Asks::Path(path.clone()));
        let answer = self
            .inner
            .remote
            .set_executable(path, executable, meta.node_id)
            .await
            .map_err(|error| {
                self.remote_failure(
                    Op::SetExecutable,
                    path,
                    &error,
                    RecordOnFailure::DropIfNotFound,
                )
            })?;
        self.apply_own_change(path, OwnChange::Wrote { meta: answer });
        // The flag has no version: nothing tells whether a line that arrived meanwhile is newer
        // than this answer, so the next use asks the server.
        if in_flight.raced() {
            self.inner.meta.lock().invalidate(path);
        }
        tracing::debug!(%path, executable, "executable flag set");
        Ok(())
    }
}
