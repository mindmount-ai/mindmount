//! Chunked-storage spec, "6. The mount": a whole-file `copy_file_range` is one copy request
//! by reference, with no bytes written. Every other call is refused, and the kernel copies
//! it through read and write.

use std::sync::Arc;

use mindmount_client::ClientError;
use mindmount_proto::ids::ETag;
use mindmount_proto::path::FsPath;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::attr::{Fh, Ino, Kind, file_size};
use crate::buffer::WriteState;
use crate::core::file_table::ServedVersion;
use crate::core::read::ReadSource;
use crate::core::write::outcome_unknown;
use crate::core::{Binding, Handle, MountCore, OwnChange, RecordOnFailure};
use crate::errno::{Errno, Op};
use crate::locks::InodeGuard;

/// The answer to every call that is not a whole-file copy, and to every copy known not to
/// have landed (refused before it is sent, or by the server): the kernel then copies that
/// call through FUSE read and write (`fuse_copy_file_range` falls back to a splice copy), so
/// the program's call succeeds. Never `ENOSYS`, which turns copies off for the whole
/// connection. A copy that may have landed is `copy_outcome_unknown`.
const NOT_BY_REFERENCE: Errno = Errno::EOPNOTSUPP;

const COPIED_WITHOUT_ETAG: &str = "the copy's answer has no ETag";

/// The version of the source a copy names, with `x-mindmount-copy-source-if-match`.
struct SourceVersion {
    path: FsPath,
    etag: ETag,
    size: u64,
}

impl MountCore {
    /// A whole-file copy (`off_in = off_out = 0`, a destination of size 0 with no unsaved
    /// bytes, `len` at least the source's size, a size that fits the reply's `u32`) asks the
    /// server to copy the source by reference and answers the bytes copied. The source's
    /// unsaved edits are saved first; a failed save leaves them to the kernel's own copy,
    /// which reads them from this mount. Any other call answers `EOPNOTSUPP`. The handler
    /// uses both files' folders, as open, read and write do.
    #[allow(clippy::too_many_arguments)] // the kernel request's fields, as `fuser` passes them
    pub async fn copy_file_range(
        &self,
        ino_in: Ino,
        fh_in: Fh,
        off_in: u64,
        ino_out: Ino,
        fh_out: Fh,
        off_out: u64,
        len: u64,
    ) -> Result<u32, Errno> {
        self.use_folder_of(ino_in);
        self.use_folder_of(ino_out);
        if off_in != 0 || off_out != 0 || ino_in == ino_out {
            return Err(NOT_BY_REFERENCE);
        }
        // Checked again under its locks; first here, so a refused call saves no source.
        let dest = match self.handle(fh_out) {
            Ok(Handle::Write { ino, state, .. }) if ino == ino_out => state,
            _ => return Err(NOT_BY_REFERENCE),
        };
        if !is_empty_destination(&*dest.lock().await) {
            return Err(NOT_BY_REFERENCE);
        }
        let Some(source) = self.copy_source(ino_in, fh_in).await else {
            return Err(NOT_BY_REFERENCE);
        };
        let copied = u32::try_from(source.size).map_err(|_| NOT_BY_REFERENCE)?;
        if len < source.size {
            return Err(NOT_BY_REFERENCE);
        }
        self.copy_into(ino_out, &dest, &source).await?;
        Ok(copied)
    }

    /// Step 1: the version the source's handle shows, once its unsaved edits are saved.
    /// `None` for anything but a file at its path, or a version this mount cannot name.
    async fn copy_source(&self, ino: Ino, fh: Fh) -> Option<SourceVersion> {
        if self.inner.inodes.lock().get(ino)?.kind != Kind::File {
            return None;
        }
        let Binding::Live { path, .. } = self.binding(ino) else {
            return None;
        };
        let (etag, size) = match self.handle(fh).ok()? {
            Handle::Read {
                ino: open_on,
                source,
                ..
            } if open_on == ino => match source {
                ReadSource::Ranged(file) => (file.etag.clone(), file.size),
                ReadSource::Whole { version, .. } => (version.etag, version.size),
                ReadSource::Buffer(state) => self.saved_version(ino, &state).await?,
            },
            Handle::Write {
                ino: open_on,
                state,
                ..
            } if open_on == ino => self.saved_version(ino, &state).await?,
            _ => return None,
        };
        Some(SourceVersion { path, etag, size })
    }

    /// The version a file this mount writes is saved at, after saving its unsaved edits.
    async fn saved_version(
        &self,
        ino: Ino,
        shared: &Arc<AsyncMutex<WriteState>>,
    ) -> Option<(ETag, u64)> {
        let dirty = shared.lock().await.is_dirty();
        if dirty && let Err(errno) = self.save_now(ino, shared, None).await {
            tracing::debug!(
                ?errno,
                ?ino,
                "a copy's source was not saved: no copy by reference"
            );
            return None;
        }
        let state = shared.lock().await;
        if state.is_lost() || state.is_dirty() {
            return None;
        }
        Some((state.base_etag()?.clone(), state.base_size()?))
    }

    /// Step 2: waits for the queue's pending create, save or delete of the destination
    /// (holding nothing, as an immediate claim waits for a queued delete), then copies under
    /// the destination's path pass and InodeLock.
    async fn copy_into(
        &self,
        ino: Ino,
        shared: &Arc<AsyncMutex<WriteState>>,
        source: &SourceVersion,
    ) -> Result<(), Errno> {
        loop {
            let pass = self.pass_for(ino).await.map_err(|_| NOT_BY_REFERENCE)?;
            let (Some(pass), Binding::Live { path, .. }) = (pass, self.binding(ino)) else {
                return Err(NOT_BY_REFERENCE);
            };
            let inode = self.lock_inode(ino).await;
            let mut state = shared.lock().await;
            if !is_empty_destination(&state) {
                return Err(NOT_BY_REFERENCE);
            }
            // As `save_now`: a state marked queued while the queue is idle has no batch to race.
            let queued = state.in_group_commit() && !self.inner.group_commit.is_idle();
            if queued || self.inner.group_commit.hides(&path) {
                drop((state, inode, pass));
                self.send_queue_and_wait()
                    .await
                    .map_err(|_| NOT_BY_REFERENCE)?;
                continue;
            }
            let copied = self.send_copy(&inode, &mut state, &path, source).await;
            drop((state, inode, pass));
            // A copy that may have landed: the kernel's attributes (size 0) are dropped with no
            // lock held, since an invalidation can wait on page write-back, whose writes need
            // the state's lock.
            if copied.is_err_and(|errno| errno != NOT_BY_REFERENCE) {
                self.inner.notifier.inval_inode(ino);
            }
            return copied;
        }
    }

    /// Step 3: one copy request, on the version the destination's empty state replaces
    /// (`If-None-Match: *` for a file not on the server). The destination then is the copied
    /// version with nothing to save; its ranges are the source's chunk ids, so nothing new
    /// is cached, and its manifest is kept.
    async fn send_copy(
        &self,
        inode: &InodeGuard,
        state: &mut WriteState,
        path: &FsPath,
        source: &SourceVersion,
    ) -> Result<(), Errno> {
        let condition = state.base().condition();
        let answer = self
            .inner
            .remote
            .copy(&source.path, &source.etag, path, condition, Uuid::new_v4())
            .await;
        let (meta, manifest) = match answer {
            Ok(answer) => answer,
            Err(error) if may_have_landed(&error) => {
                return Err(self.copy_outcome_unknown(state, path, &error));
            }
            Err(error) => {
                tracing::debug!(%error, from = %source.path, to = %path, "no copy by reference: the kernel copies through read and write");
                return Err(NOT_BY_REFERENCE);
            }
        };
        let Some(etag) = meta.etag.clone() else {
            // As a save answered with no version: the copy happened, nothing can be pinned.
            state.mark_lost();
            self.apply_own_change(path, OwnChange::Wrote { meta });
            return Err(self.log_failure(Op::Save, path, Errno::EIO, COPIED_WITHOUT_ETAG));
        };
        let size = file_size(&meta);
        if let Err(error) = state.replace_with_copy(etag.clone(), size) {
            state.mark_lost();
            self.apply_own_change(path, OwnChange::Wrote { meta });
            return Err(self.buffer_failure(path, &error));
        }
        if self.wants_manifest(size) {
            self.keep_saved_manifest(&meta, manifest);
        }
        // The kernel drops its pages of the copied range itself.
        let version = meta.node_id.zip(meta.version);
        let served = ServedVersion { etag, size };
        self.inner
            .files
            .note_saved_from_kernel(inode.ino(), Some(served), version);
        self.apply_own_change(path, OwnChange::Wrote { meta });
        Ok(())
    }

    /// A copy whose outcome is unknown, or that landed with an answer that cannot be read.
    /// `EOPNOTSUPP` would claim nothing was copied, and the kernel's own copy would then
    /// save over what may have landed: the destination's state is lost instead (its close
    /// and release upload nothing), this mount's record of it is dropped (the kernel's
    /// attributes by `copy_into`, once its locks are gone), and the call fails as a save
    /// does, with a line in the errors file.
    fn copy_outcome_unknown(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        error: &ClientError,
    ) -> Errno {
        state.mark_lost();
        self.inner.meta.lock().invalidate(path);
        self.remote_failure(Op::Save, path, error, RecordOnFailure::Keep)
    }
}

/// The copy may be on the server: its answer never arrived (a `5xx` after retries, a
/// timeout, a dropped connection), or a `2xx` arrived that could not be read.
fn may_have_landed(error: &ClientError) -> bool {
    outcome_unknown(error)
        || matches!(
            error,
            ClientError::Decode { .. } | ClientError::MissingHeader(_)
        )
}

/// A destination the copy may replace: live, of size 0 (nothing written, or a pending
/// truncate or create), with no upload of unknown outcome and no refused batch to answer for.
fn is_empty_destination(state: &WriteState) -> bool {
    !state.is_lost() && state.size() == 0 && state.pending().is_none() && !state.is_refused()
}
