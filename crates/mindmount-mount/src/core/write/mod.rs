use std::io;
use std::sync::Arc;

use bytes::Bytes;
use mindmount_proto::ids::ETag;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard};

use crate::attr::{Entry, Fh, Ino, Kind, SetAttr, file_size};
use crate::buffer::{WriteBuffer, WriteState};
use crate::config::MAX_FILE_BYTES;
use crate::errno::{Errno, LoggedOp, Op};
use crate::locks::InodeGuard;
use crate::names::{NameCheck, check_new_name};

use super::file_table::ServedVersion;
use super::{Handle, MountCore, Placement, VirtualNode};

mod delta;
mod holes;
mod open;
mod release;
mod rewrite;
mod upload;
mod warm;

#[cfg(any(test, feature = "test-seams"))]
pub use rewrite::SignatureHold;

pub(super) use release::ReleasedWrites;
pub(super) use upload::{Attempt, UploadOutcome, may_have_landed, outcome_unknown};

const WRITE_AFTER_RELEASE: &str = "a write to a closed handle was discarded (writes through a memory mapping after the last close are not saved)";
const RECORD_WITHOUT_ETAG: &str = "record has no ETag";

/// The state's lock, once the state is known not to be lost: a rejected save's handles fail
/// with `ESTALE` (spec "Lost saves").
async fn lock_live(state: &AsyncMutex<WriteState>) -> Result<MutexGuard<'_, WriteState>, Errno> {
    let state = state.lock().await;
    state.ensure_live()?;
    Ok(state)
}

/// The version `meta` describes, if it names one.
fn current_version(meta: &EntryMeta) -> Option<ServedVersion> {
    meta.etag.clone().map(|etag| ServedVersion {
        etag,
        size: file_size(meta),
    })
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

    /// Whether a new entry `name` in `parent` may be made, and where it goes.
    pub(crate) fn check_create_name(
        &self,
        parent: &FsPath,
        name: &str,
    ) -> Result<Placement, Errno> {
        let config = &self.inner.config;
        match check_new_name(
            &config.rejected_names,
            &config.local_only_names,
            &config.root,
            parent,
            name,
        ) {
            NameCheck::Allowed => Ok(Placement::Server),
            NameCheck::LocalOnly => Ok(Placement::LocalOnly),
            NameCheck::Rejected | NameCheck::Reserved => Err(Errno::EPERM),
            NameCheck::TooLong => Err(Errno::ENAMETOOLONG),
        }
    }

    /// Spec "The base ETag": the content this mount last served, else the current ETag.
    pub(crate) fn base_etag_for(&self, ino: Ino, current: Option<&ETag>) -> Option<ETag> {
        let served = self.inner.files.served(ino).map(|served| served.etag);
        served.or_else(|| current.cloned())
    }

    /// The base of a save over `meta`'s file (`base_etag_for`), with its size from the same
    /// record as its ETag: the served version's, or `meta`'s.
    fn base_version(&self, ino: Ino, meta: &EntryMeta) -> Option<ServedVersion> {
        self.inner
            .files
            .served(ino)
            .or_else(|| current_version(meta))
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
    /// anything else. A single write longer than `u32::MAX` bytes is `EINVAL` before
    /// anything is written, because the reply cannot count it (the kernel's `max_write` keeps real
    /// writes far below that). A handle released lately (a memory mapping's write-back) is
    /// `EBADF`, logged once.
    pub async fn write(&self, fh: Fh, offset: u64, data: Bytes) -> Result<u32, Errno> {
        check_file_size(offset.saturating_add(data.len() as u64))?;
        // The kernel never sends more than its `max_write`, far below `u32::MAX`.
        let written = u32::try_from(data.len()).map_err(|_| Errno::EINVAL)?;
        if let Ok(Handle::LocalOnly { ino, file }) = self.handle(fh) {
            self.write_local_only(ino, &file, offset, &data)?;
            return Ok(written);
        }
        let (ino, shared) = self.write_handle_state(fh).inspect_err(|_| {
            if let Some(ino) = self.inner.released_writes.take(fh) {
                let path = self.path_for_log(ino);
                self.inner
                    .errors
                    .record(LoggedOp::Write, &path, Errno::EBADF, WRITE_AFTER_RELEASE);
            }
        })?;
        self.use_folder_of(ino);
        let mut state = lock_live(&shared).await?;
        state
            .write_at(offset, &data)
            .map_err(|error| self.buffer_failure_of(ino, &error))?;
        Ok(written)
    }

    /// Only a size change is acted on; mode, owner and times are accepted and not stored. It
    /// cuts the open buffer, or cuts and saves a file nobody here has open. Virtual files are
    /// read-only (`EROFS`). A local-only file is cut in place; a server entry with a
    /// local-only name is never written (`EPERM`).
    pub async fn setattr(&self, ino: Ino, fh: Option<Fh>, change: SetAttr) -> Result<Entry, Errno> {
        if let Some(size) = change.size {
            self.set_size(ino, fh, size).await?;
        }
        self.getattr(ino).await
    }

    /// `setattr`'s size change, without the attributes it answers with (the NFS backend
    /// answers from what it knows, with no request).
    pub(crate) async fn set_size(&self, ino: Ino, fh: Option<Fh>, size: u64) -> Result<(), Errno> {
        if VirtualNode::from_ino(ino).is_some() {
            return Err(Errno::EROFS);
        }
        self.check_writable_mount()?;
        check_file_size(size)?;
        if self.is_local_only(ino) {
            return self.truncate_local_only(ino, fh, size);
        }
        self.refuse_server_local_only(ino)?;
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
                self.truncate_buffer(&inode, &mut state, size)?;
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
        Ok(())
    }

    /// A write handle has the file open here. A state held only for its queued save
    /// (spec "Holding the file") does not count.
    async fn has_open_write(&self, ino: Ino) -> bool {
        match self.write_state(ino) {
            Some(state) => state.lock().await.has_handles(),
            None => false,
        }
    }

    /// `O_TRUNC` or `truncate(2)` on a file open for writing in this mount, under its
    /// InodeLock. Nothing is fetched: a cut only lowers the bytes kept from the base. A cut
    /// to 0 is a rewrite: the base's signature starts if the base is cached.
    fn truncate_buffer(
        &self,
        inode: &InodeGuard,
        state: &mut WriteState,
        size: u64,
    ) -> Result<(), Errno> {
        debug_assert_eq!(inode.ino(), state.ino());
        state.ensure_live()?;
        let ino = state.ino();
        state
            .truncate(size)
            .map_err(|error| self.buffer_failure_of(ino, &error))?;
        if size == 0 {
            self.start_signature(state);
        }
        Ok(())
    }

    /// `truncate(2)` on a file nobody here has open: a fresh partial buffer on the base (no
    /// load), cut, and a conditional save; errors reach the caller.
    async fn truncate_closed_file(&self, inode: &InodeGuard, size: u64) -> Result<(), Errno> {
        let ino = inode.ino();
        let path = self.path_of(ino)?;
        let meta = self.existing_meta(&path).await?;
        match Kind::of(&meta) {
            Kind::Dir => return Err(Errno::EISDIR),
            Kind::Symlink => return Err(Errno::EINVAL),
            Kind::File => {}
        }
        // The bytes kept are read at the save, pinned to a version the record must name.
        let current = ServedVersion {
            etag: self.etag_of(&path, &meta)?,
            size: file_size(&meta),
        };
        let base = self.inner.files.served(ino).unwrap_or(current);
        let buffer = self.new_buffer(&path)?;
        let mut state = WriteState::on_server(ino, buffer, Some(base.etag), base.size)
            .map_err(|error| self.buffer_failure(&path, &error))?;
        state
            .truncate(size)
            .map_err(|error| self.buffer_failure(&path, &error))?;
        self.commit(inode, &mut state).await
    }

    /// Reads a file this mount is writing from its buffer (Concurrency model rule 3), after
    /// fetching the holes the read covers. A pending save is settled first, under the locks
    /// a save takes, in their order (spec "Lock order"): the state's lock is let go, the
    /// path pass and the InodeLock taken, then the state's lock again; another handle may
    /// have settled it meanwhile (`fill_holes` checks). A rejected save discarded the
    /// buffer: its handles read `ESTALE`.
    pub(crate) async fn read_from_buffer(
        &self,
        shared: Arc<AsyncMutex<WriteState>>,
        readable: bool,
        offset: u64,
        size: u32,
    ) -> Result<Bytes, Errno> {
        if !readable {
            return Err(Errno::EBADF);
        }
        let range = offset..offset.saturating_add(u64::from(size));
        let mut state = lock_live(&shared).await?;
        if state.pending().is_none() || state.holes_in(range.clone()).is_empty() {
            self.fill_holes(None, &mut state, range).await?;
            return self.read_buffer(&state, offset, size);
        }
        let ino = state.ino();
        drop(state);
        let _pass = self.pass_for(ino).await?;
        let inode = self.lock_inode(ino).await;
        let mut state = lock_live(&shared).await?;
        self.fill_holes(Some(&inode), &mut state, range).await?;
        self.read_buffer(&state, offset, size)
    }

    fn read_buffer(&self, state: &WriteState, offset: u64, size: u32) -> Result<Bytes, Errno> {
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
            Handle::Virtual(_) | Handle::Read { .. } | Handle::LocalOnly { .. } => {
                Err(Errno::EBADF)
            }
        }
    }
}
