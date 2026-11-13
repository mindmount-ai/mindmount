use std::io;
use std::sync::Arc;

use bytes::Bytes;
use mindmount_proto::ids::ETag;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard};

use crate::attr::{Entry, Fh, Ino, Kind, SetAttr, file_size};
use crate::buffer::{BufferMode, WriteBuffer, WriteState};
use crate::config::MAX_FILE_BYTES;
use crate::errno::{Errno, LoggedOp, Op};
use crate::locks::InodeGuard;
use crate::names::{NameCheck, check_new_name};

use super::{Handle, MountCore, VirtualNode};

mod open;
mod release;
mod upload;

pub(super) use release::ReleasedWrites;
pub(super) use upload::{Attempt, UploadOutcome, outcome_unknown};

const WRITE_AFTER_RELEASE: &str = "a write to a closed handle was discarded (writes through a memory mapping after the last close are not saved)";
const APPEND_OUTCOME_UNKNOWN: &str = "an earlier append's outcome is unknown; fsync first";
const RECORD_WITHOUT_ETAG: &str = "record has no ETag";

/// The state's lock, once the state is known not to be lost: a rejected save's handles fail
/// with `ESTALE` (spec "Lost saves").
async fn lock_live(state: &AsyncMutex<WriteState>) -> Result<MutexGuard<'_, WriteState>, Errno> {
    let state = state.lock().await;
    state.ensure_live()?;
    Ok(state)
}

fn check_file_size(size: u64) -> Result<(), Errno> {
    if size > MAX_FILE_BYTES {
        Err(Errno::EFBIG)
    } else {
        Ok(())
    }
}

impl MountCore {
    pub(crate) fn check_writable_mount(&self) -> Result<(), Errno> {
        if self.inner.config.read_only {
            Err(Errno::EROFS)
        } else {
            Ok(())
        }
    }

    pub(crate) fn check_create_name(&self, parent: &FsPath, name: &str) -> Result<(), Errno> {
        let config = &self.inner.config;
        match check_new_name(&config.rejected_names, &config.root, parent, name) {
            NameCheck::Allowed => Ok(()),
            NameCheck::Rejected | NameCheck::Reserved => Err(Errno::EPERM),
            NameCheck::TooLong => Err(Errno::ENAMETOOLONG),
        }
    }

    /// Spec "The base ETag": the content this mount last served, else the current ETag.
    pub(crate) fn base_etag_for(&self, ino: Ino, current: Option<&ETag>) -> Option<ETag> {
        let served = self.inner.files.base_etag(ino);
        served.or_else(|| current.cloned())
    }

    /// The version a file's record names. A file record without one breaks the protocol: no
    /// version can be loaded or replaced, so it is `EIO`, logged.
    pub(super) fn etag_of(&self, path: &FsPath, meta: &EntryMeta) -> Result<ETag, Errno> {
        meta.etag
            .clone()
            .ok_or_else(|| self.log_failure(Op::Load, path, Errno::EIO, RECORD_WITHOUT_ETAG))
    }

    /// A failure of this mount's own disk (a write buffer), such as `ENOSPC`: always worth a
    /// line, and reported with the system's own error number.
    pub(in crate::core) fn buffer_failure(&self, path: &FsPath, error: &io::Error) -> Errno {
        let errno = Errno::from(error);
        self.inner
            .errors
            .record(LoggedOp::Buffer, path, errno, &error.to_string());
        errno
    }

    fn buffer_failure_of(&self, ino: Ino, error: &io::Error) -> Errno {
        self.buffer_failure(&self.path_for_log(ino), error)
    }

    fn new_buffer(&self, path: &FsPath) -> Result<WriteBuffer, Errno> {
        WriteBuffer::new(&self.buffers_dir()).map_err(|error| self.buffer_failure(path, &error))
    }

    /// Writes into the file's shared buffer. Past `MAX_FILE_BYTES` it is `EFBIG` before
    /// anything else; a write that does not continue an append-only buffer switches it to a
    /// whole-file buffer first. A single write longer than `u32::MAX` bytes is `EINVAL` before
    /// anything is written, because the reply cannot count it (the kernel's `max_write` keeps real
    /// writes far below that). A handle released lately (a memory mapping's write-back) is
    /// `EBADF`, logged once.
    pub async fn write(&self, fh: Fh, offset: u64, data: Bytes) -> Result<u32, Errno> {
        check_file_size(offset.saturating_add(data.len() as u64))?;
        // The kernel never sends more than its `max_write`, far below `u32::MAX`.
        let written = u32::try_from(data.len()).map_err(|_| Errno::EINVAL)?;
        let (ino, shared) = self.write_handle_state(fh).inspect_err(|_| {
            if let Some(ino) = self.inner.released_writes.take(fh) {
                let path = self.path_for_log(ino);
                self.inner
                    .errors
                    .record(LoggedOp::Write, &path, Errno::EBADF, WRITE_AFTER_RELEASE);
            }
        })?;
        let mut state = lock_live(&shared).await?;
        let appending = offset == state.size();
        if state.is_appending() && !appending {
            self.switch_to_whole(&mut state).await?;
        }
        state
            .write_at(offset, &data)
            .map_err(|error| self.buffer_failure_of(ino, &error))?;
        Ok(written)
    }

    /// Only a size change is acted on; mode, owner and times are accepted and not stored. It
    /// cuts the open buffer, or loads, cuts and saves a file nobody here has open. Virtual
    /// files are read-only (`EROFS`).
    pub async fn setattr(
        &self,
        ino: Ino,
        _fh: Option<Fh>,
        change: SetAttr,
    ) -> Result<Entry, Errno> {
        if let Some(size) = change.size {
            if VirtualNode::from_ino(ino).is_some() {
                return Err(Errno::EROFS);
            }
            self.check_writable_mount()?;
            check_file_size(size)?;
            // Spec "Waiting": a truncate of a closed file sends the queue first, holding no
            // lock, so a save of this file still queued lands before the cut.
            if !self.has_open_write(ino).await {
                let _ = self.send_queue_and_wait().await;
            }
            let _pass = self.pass_for(ino).await?;
            let inode = self.lock_inode(ino).await;
            match self.write_state(ino) {
                Some(state) => {
                    let mut state = state.lock().await;
                    self.truncate_buffer(&inode, &mut state, size).await?;
                    // Queued again since the wait: no handle is left to flush the cut, and an
                    // upload now would race the batch carrying it.
                    let leftover = !state.has_handles()
                        && !self.queue_save(&inode, &mut state)
                        && !(state.in_group_commit() && self.hand_to_sender(&inode, &mut state));
                    if leftover {
                        self.commit(&inode, &mut state).await?;
                    }
                }
                // An orphan's path names another file or nothing; only a handle whose save
                // was rejected (its buffer discarded) gets here.
                None if self.is_orphaned(ino) => return Err(Errno::ESTALE),
                None => self.truncate_closed_file(&inode, size).await?,
            }
        }
        self.getattr(ino).await
    }

    /// A write handle has the file open here. A state held only for its queued save
    /// (spec "Holding the file") does not count.
    async fn has_open_write(&self, ino: Ino) -> bool {
        match self.write_state(ino) {
            Some(state) => state.lock().await.has_handles(),
            None => false,
        }
    }

    /// `O_TRUNC` or `truncate(2)` on a file open for writing in this mount. The InodeLock is
    /// held, so an append whose outcome is unknown is settled by committing it.
    async fn truncate_buffer(
        &self,
        inode: &InodeGuard,
        state: &mut WriteState,
        size: u64,
    ) -> Result<(), Errno> {
        debug_assert_eq!(inode.ino(), state.ino());
        state.ensure_live()?;
        if state.is_appending() {
            if state.pending().is_some() {
                self.commit(inode, state).await?;
            }
            // Emptied, nothing of the old content survives: no need to load it, only to know
            // which version the next save replaces (`truncate` handles that case).
            if size > 0 {
                self.switch_to_whole(state).await?;
            }
        }
        let ino = state.ino();
        state
            .truncate(size)
            .map_err(|error| self.buffer_failure_of(ino, &error))
    }

    /// `truncate(2)` on a file nobody here has open: load (only the bytes that survive),
    /// cut, conditional save; errors reach the caller.
    async fn truncate_closed_file(&self, inode: &InodeGuard, size: u64) -> Result<(), Errno> {
        let ino = inode.ino();
        let path = self.path_of(ino)?;
        let meta = self.existing_meta(&path).await?;
        match Kind::of(&meta) {
            Kind::Dir => return Err(Errno::EISDIR),
            Kind::Symlink => return Err(Errno::EINVAL),
            Kind::File => {}
        }
        let base_etag = self.base_etag_for(ino, meta.etag.as_ref());
        let mut buffer = self.new_buffer(&path)?;
        let etag = self.etag_of(&path, &meta)?;
        self.load_into(&path, &etag, size.min(file_size(&meta)), &mut buffer)
            .await?;
        let mut state = WriteState::on_server(ino, buffer, base_etag);
        state
            .truncate(size)
            .map_err(|error| self.buffer_failure(&path, &error))?;
        self.commit(inode, &mut state).await
    }

    /// An append whose response was lost may or may not be on the server, so the version
    /// the buffer is based on is uncertain. Only a commit (under the InodeLock) settles it;
    /// paths without that lock refuse.
    fn check_append_settled(&self, state: &WriteState) -> Result<(), Errno> {
        if state.pending().is_none() {
            return Ok(());
        }
        let path = self.path_of(state.ino())?;
        Err(self.log_failure(Op::Append, &path, Errno::EIO, APPEND_OUTCOME_UNKNOWN))
    }

    /// An append-only buffer becomes a whole-file buffer: old content (pinned to the base
    /// ETag, loaded in 1 MiB ranges) followed by the appended bytes. A changed file means the
    /// appended bytes were based on content that no longer exists: `ESTALE`.
    pub(crate) async fn switch_to_whole(&self, state: &mut WriteState) -> Result<(), Errno> {
        let BufferMode::Append {
            base_size,
            base_etag,
        } = state.mode().clone()
        else {
            return Ok(());
        };
        self.check_append_settled(state)?;
        let path = self.path_of(state.ino())?;
        let mut whole = self.new_buffer(&path)?;
        if let Err(errno) = self
            .load_into(&path, &base_etag, base_size, &mut whole)
            .await
        {
            if errno == Errno::ESTALE {
                state.mark_lost();
            }
            return Err(errno);
        }
        whole
            .append_from(state.buffer())
            .await
            .map_err(|error| self.buffer_failure(&path, &error))?;
        state.replace_with_whole(whole);
        Ok(())
    }

    /// Reads a file this mount is writing from its buffer (Concurrency model rule 3). A
    /// rejected save discarded the buffer: its handles read `ESTALE`.
    pub(crate) async fn read_from_buffer(
        &self,
        state: Arc<AsyncMutex<WriteState>>,
        readable: bool,
        offset: u64,
        size: u32,
    ) -> Result<Bytes, Errno> {
        if !readable {
            return Err(Errno::EBADF);
        }
        let mut state = lock_live(&state).await?;
        self.switch_to_whole(&mut state).await?;
        state
            .buffer()
            .read_at(offset, size)
            .map_err(|error| self.buffer_failure_of(state.ino(), &error))
    }

    pub(crate) fn write_handle_state(
        &self,
        fh: Fh,
    ) -> Result<(Ino, Arc<AsyncMutex<WriteState>>), Errno> {
        match self.handle(fh)? {
            Handle::Write { ino, state, .. } => Ok((ino, state)),
            Handle::Virtual(_) | Handle::Read { .. } => Err(Errno::EBADF),
        }
    }
}
