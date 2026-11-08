use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};

use agent_fs_client::{ClientError, WriteCondition, reqwest};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, parse_etag};
use bytes::Bytes;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard};
use uuid::Uuid;

use crate::attr::{Entry, Ino, Kind, OpenMode, Opened, SetAttr, file_size};
use crate::buffer::{BufferMode, PendingUpload, WriteBuffer, WriteState};
use crate::config::{IN_MEMORY_UPLOAD_MAX_BYTES, MAX_FILE_BYTES};
use crate::content::ContentKey;
use crate::errno::{Errno, Op, errno_for};
use crate::inodes::Origin;
use crate::locks::InodeGuard;
use crate::names::{NameCheck, check_new_name, join_errno};
use crate::remote::Fresh;

use super::virtual_node::refuse_virtual;
use super::{
    Binding, Handle, MountCore, OwnChange, RecordOnFailure, VirtualNode, log_failure_records,
};

const DISCARDED_AT_RELEASE: &str = "unsaved changes discarded at the last close: no flush or fsync saved them (a failed upload, or writes through a memory mapping after close)";
const SAVE_AT_RELEASE_FAILED: &str = "the save left to the last close (a truncate or an empty create, no write) failed; the change is discarded";
const WRITE_AFTER_RELEASE: &str = "a write to a closed handle was discarded (writes through a memory mapping after the last close are not saved)";
const APPEND_OUTCOME_UNKNOWN: &str = "an earlier append's outcome is unknown; fsync first";
const APPEND_WITHOUT_BASE: &str = "append buffer has no base version";

/// Released write handles remembered by `ReleasedWrites`.
const RECENTLY_RELEASED_WRITES: usize = 64;

/// A commit sends at most this many requests: a replay of a lost upload plus the current
/// content (Concurrency model rule 4).
const MAX_UPLOADS_PER_COMMIT: usize = 2;

/// The response never arrived, so the server may or may not have applied the upload: keep
/// its key for the next commit (Concurrency model rule 4).
fn outcome_unknown(error: &ClientError) -> bool {
    match error {
        ClientError::Api { status, .. } => *status >= 500,
        ClientError::Timeout | ClientError::Http(_) => true,
        _ => false,
    }
}

/// One upload request: what it sent and how the server answered.
struct Attempt {
    result: Result<Fresh<EntryMeta>, ClientError>,
    /// An append's byte count, or the whole size that was uploaded.
    sent_len: u64,
    /// The SHA-256 of a whole-file upload's body.
    sent_sha: Option<String>,
}

/// What an upload did to the file on the server.
enum UploadOutcome {
    /// The server holds the buffer as `meta`'s version.
    Saved(Fresh<EntryMeta>),
    /// A retried whole-file upload was answered with the *earlier* attempt's recorded
    /// result: the buffer still needs saving, on top of it.
    ReplayedOlder(Fresh<EntryMeta>),
    /// The base version is gone (`ESTALE`): the save is lost.
    Conflict,
    /// The response never arrived: the key is kept for the next commit (rule 4).
    OutcomeUnknown(ClientError),
    /// The server did not apply it: kept dirty, the next flush or fsync tries again.
    Failed(ClientError),
}

impl Attempt {
    /// `retried`: the request reused the key of an upload whose outcome was unknown.
    fn outcome(self, retried: bool) -> UploadOutcome {
        match self.result {
            Ok(meta) => {
                let replayed_older = retried
                    && self.sent_sha.is_some()
                    && meta.content_sha256.as_deref() != self.sent_sha.as_deref();
                if replayed_older {
                    UploadOutcome::ReplayedOlder(meta)
                } else {
                    UploadOutcome::Saved(meta)
                }
            }
            Err(error) if errno_for(&error, Op::Save) == Errno::ESTALE => UploadOutcome::Conflict,
            Err(error) if outcome_unknown(&error) => UploadOutcome::OutcomeUnknown(error),
            Err(error) => UploadOutcome::Failed(error),
        }
    }
}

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

/// Write handles released lately, oldest first. A write through one can still arrive (a
/// memory mapping's pages written back after the last close): it is discarded, and logged
/// once.
#[derive(Default)]
pub(crate) struct ReleasedWrites {
    released: Mutex<VecDeque<ReleasedWrite>>,
}

struct ReleasedWrite {
    fh: u64,
    ino: Ino,
}

impl ReleasedWrites {
    /// Remembers the handle, forgetting the oldest beyond `RECENTLY_RELEASED_WRITES`.
    pub fn remember(&self, fh: u64, ino: Ino) {
        let mut released = self.released.lock().unwrap();
        if released.len() >= RECENTLY_RELEASED_WRITES {
            released.pop_front();
        }
        released.push_back(ReleasedWrite { fh, ino });
    }

    /// The file of a recently released write handle, forgotten once asked for.
    pub fn take(&self, fh: u64) -> Option<Ino> {
        let mut released = self.released.lock().unwrap();
        let position = released.iter().position(|released| released.fh == fh)?;
        released.remove(position).map(|released| released.ino)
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
    pub(crate) fn base_etag_for(&self, ino: Ino, current: Option<&str>) -> Option<String> {
        let served = self.inner.files.base_etag(ino);
        served.or_else(|| current.map(str::to_owned))
    }

    /// A failure of this mount's own disk (a write buffer), such as `ENOSPC`: always worth a
    /// line, and reported with the system's own error number.
    fn buffer_failure(&self, path: &FsPath, error: &io::Error) -> Errno {
        let errno = error.raw_os_error().map_or(Errno::EIO, Errno);
        self.inner
            .errors
            .record("buffer", path, errno, &error.to_string());
        errno
    }

    fn buffer_failure_of(&self, ino: Ino, error: &io::Error) -> Errno {
        self.buffer_failure(&self.path_for_log(ino), error)
    }

    fn new_buffer(&self, path: &FsPath) -> Result<WriteBuffer, Errno> {
        WriteBuffer::new(&self.buffers_dir()).map_err(|error| self.buffer_failure(path, &error))
    }

    /// Spec "Creating": a plain create lives in this mount until its first upload; an
    /// exclusive create (`O_EXCL`) asks the server at once, because only the server can
    /// make it exclusive across mounts.
    pub async fn create(
        &self,
        parent: Ino,
        name: &str,
        mode: OpenMode,
    ) -> Result<(Entry, Opened), Errno> {
        self.check_writable_mount()?;
        refuse_virtual(parent, name)?;
        let parent_path = self.path_of(parent)?;
        self.check_create_name(&parent_path, name)?;
        let path = parent_path.join(name).map_err(join_errno)?;

        let buffer = self.new_buffer(&path)?;
        let (state, server_record) = if mode.exclusive {
            let (state, record) = self.create_exclusive(&path, buffer).await?;
            (state, Some(record))
        } else {
            (self.create_local(&path, buffer), None)
        };
        let ino = state.ino;
        // Installing a write state happens under the file's InodeLock (Concurrency model
        // rule 1), even though a new name rarely has one yet.
        let inode = self.lock_inode(ino).await;
        self.inner
            .files
            .set_served_etag(ino, state.base_etag.clone());
        let state = self.install_write(&inode, state);
        let fh = self.insert_write_handle(ino, state, mode);
        // The kernel caches this answer: it carries the times later `getattr`s report.
        let attr = match server_record {
            Some(record) => self.attr_of(&path, &record),
            None => {
                let mut attr = self.local_attr(ino, Kind::File, 0);
                self.show_unsaved_write(&mut attr);
                attr
            }
        };
        Ok((self.entry(attr), Opened::fresh(fh)))
    }

    /// `O_EXCL`: a `PUT` with `If-None-Match: *` creates the empty file on the server now.
    /// Its answer is the base of the next save and the record `create` answers with.
    async fn create_exclusive(
        &self,
        path: &FsPath,
        buffer: WriteBuffer,
    ) -> Result<(WriteState, EntryMeta), Errno> {
        let meta = self
            .inner
            .remote
            .put(
                path,
                reqwest::Body::from(Bytes::new()),
                Some(0),
                WriteCondition::IfAbsent,
                Uuid::new_v4(),
            )
            .await
            .map_err(|error| {
                self.remote_failure(Op::ExclusiveCreate, path, &error, RecordOnFailure::Keep)
            })?;
        let base_etag = meta.etag.clone();
        let record = meta.clone().into_inner();
        self.apply_own_change(path, OwnChange::Created { meta });
        let ino = self.inner.inodes.lock().unwrap().ino_for(path, Kind::File);
        Ok((WriteState::new(ino, buffer, base_etag), record))
    }

    /// A plain create: an empty, dirty file that only this mount knows until its first upload.
    fn create_local(&self, path: &FsPath, buffer: WriteBuffer) -> WriteState {
        let ino =
            self.inner
                .inodes
                .lock()
                .unwrap()
                .add_local(path, Kind::File, Origin::PendingCreate);
        let mut state = WriteState::new(ino, buffer, None);
        state.mark_dirty();
        state.on_server = false;
        state
    }

    /// Spec "Writing": every write handle on a file in this mount shares one buffer. The
    /// InodeLock makes "is there a buffer? if not, load one and install it" one step, so two
    /// opens can never build two buffers (Concurrency model rule 1). A lost state counts as
    /// none: the new handle starts from the server.
    pub(crate) async fn open_for_write(&self, ino: Ino, mode: OpenMode) -> Result<Opened, Errno> {
        self.check_writable_mount()?;
        let inode = self.lock_inode(ino).await;
        let state = match self.joinable_write_state(&inode, mode).await? {
            Some(state) => state,
            None => self.new_write_state(&inode, mode).await?,
        };
        let fh = self.insert_write_handle(ino, state, mode);
        Ok(Opened::fresh(fh))
    }

    /// Joins the file's live write state, if any. A handle that holds the state's lock can
    /// mark it lost without the InodeLock (a failed switch to whole-file), so the state is
    /// checked again once its lock is ours.
    async fn joinable_write_state(
        &self,
        inode: &InodeGuard,
        mode: OpenMode,
    ) -> Result<Option<Arc<AsyncMutex<WriteState>>>, Errno> {
        let Some(state) = self.write_state(inode.ino()) else {
            return Ok(None);
        };
        let mut guard = state.lock().await;
        if guard.is_lost() {
            return Ok(None);
        }
        self.join_write_state(inode, &mut guard, mode).await?;
        drop(guard);
        Ok(Some(state))
    }

    fn insert_write_handle(
        &self,
        ino: Ino,
        state: Arc<AsyncMutex<WriteState>>,
        mode: OpenMode,
    ) -> u64 {
        self.insert_handle(Handle::Write {
            ino,
            state,
            readable: mode.read,
        })
    }

    /// Another handle on a file this mount already writes. The handle is counted only once
    /// the open succeeded, so a failed open never keeps the state alive.
    async fn join_write_state(
        &self,
        inode: &InodeGuard,
        state: &mut WriteState,
        mode: OpenMode,
    ) -> Result<(), Errno> {
        debug_assert_eq!(inode.ino(), state.ino);
        if mode.truncate {
            self.truncate_buffer(inode, state, 0).await?;
        } else if mode.read {
            self.switch_to_whole(state).await?;
        }
        state.handles += 1;
        Ok(())
    }

    /// The first write handle on a file in this mount: `O_TRUNC` starts empty, a write-only
    /// `O_APPEND` keeps only the appended bytes, and anything else loads the version this open
    /// saw. A readable handle makes that version the base of the next save.
    async fn new_write_state(
        &self,
        inode: &InodeGuard,
        mode: OpenMode,
    ) -> Result<Arc<AsyncMutex<WriteState>>, Errno> {
        let ino = inode.ino();
        let path = self.path_of(ino)?;
        let meta = self.existing_meta(&path).await?;
        match Kind::of(&meta) {
            Kind::Dir => return Err(Errno::EISDIR),
            Kind::Symlink => return Err(Errno::ELOOP),
            Kind::File => {}
        }
        let base_etag = self.base_etag_for(ino, meta.etag.as_deref());
        let mut buffer = self.new_buffer(&path)?;
        if mode.truncate {
            let mut state = WriteState::new(ino, buffer, base_etag);
            state.mark_dirty();
            return Ok(self.install_write(inode, state));
        }
        if mode.append && !mode.read {
            let mut state = WriteState::new(ino, buffer, base_etag);
            state.start_append(file_size(&meta));
            return Ok(self.install_write(inode, state));
        }
        // Pinned to the version this open saw (`meta`), never the whole file in memory.
        let etag = meta.etag.clone().ok_or(Errno::EIO)?;
        self.load_into(&path, &etag, file_size(&meta), &mut buffer)
            .await?;
        if !mode.read {
            return Ok(self.install_write(inode, WriteState::new(ino, buffer, base_etag)));
        }
        // A readable handle shows the program this version: the mount (one actor) has read
        // it, so it is the base of the next save.
        self.inner.files.set_served_etag(ino, Some(etag.clone()));
        Ok(self.install_write(inode, WriteState::new(ino, buffer, Some(etag))))
    }

    /// Fills `buffer` with the first `len` bytes of version `etag`: from the content cache when
    /// that version is cached, else as version-pinned ranges of `range_chunk_bytes` (1 MiB)
    /// written straight to the temp file — memory stays bounded whatever the file size
    /// (Concurrency model rule 6). A version that changed meanwhile fails with `ESTALE`.
    pub(crate) async fn load_into(
        &self,
        path: &FsPath,
        etag: &str,
        len: u64,
        buffer: &mut WriteBuffer,
    ) -> Result<(), Errno> {
        let local = |error: io::Error| self.buffer_failure(path, &error);
        buffer.set_len(0).map_err(local)?;
        if len == 0 {
            return Ok(());
        }
        if let Some((node, version)) = parse_etag(etag)
            && let Some(mut file) = self.inner.content.get(&ContentKey::whole(node, version))
        {
            return buffer.copy_from(&mut file, len).map_err(local);
        }
        let step = self.inner.config.range_chunk_bytes;
        let mut start = 0;
        while start < len {
            let end = (start + step).min(len);
            let chunk = self
                .inner
                .remote
                .read_range(path, start..end, etag)
                .await
                .map_err(|error| {
                    self.remote_failure(Op::Load, path, &error, RecordOnFailure::DropIfStale)
                })?;
            buffer.write_at(start, &chunk).map_err(local)?;
            start = end;
        }
        Ok(())
    }

    /// Writes into the file's shared buffer. Past `MAX_FILE_BYTES` it is `EFBIG` before
    /// anything else; a write that does not continue an append-only buffer switches it to a
    /// whole-file buffer first. A handle released lately (a memory mapping's write-back) is
    /// `EBADF`, logged once.
    pub async fn write(&self, fh: u64, offset: u64, data: Bytes) -> Result<u32, Errno> {
        check_file_size(offset.saturating_add(data.len() as u64))?;
        let (ino, shared) = self.write_handle_state(fh).inspect_err(|_| {
            if let Some(ino) = self.inner.released_writes.take(fh) {
                let path = self.path_for_log(ino);
                self.inner
                    .errors
                    .record("write", &path, Errno::EBADF, WRITE_AFTER_RELEASE);
            }
        })?;
        let mut state = lock_live(&shared).await?;
        let appending = offset == state.size();
        if matches!(state.mode(), BufferMode::Append { .. }) && !appending {
            self.switch_to_whole(&mut state).await?;
        }
        state
            .write_at(offset, &data)
            .map_err(|error| self.buffer_failure_of(ino, &error))?;
        Ok(data.len() as u32)
    }

    /// Spec "When uploads happen": each `close` uploads a written file, so its errors reach
    /// the program. A file changed only by a truncate or a plain create (no `write` since
    /// its last upload) is saved at its last release instead: the shell's `>` opens the
    /// file, `dup2`s it and closes the original before the command writes, and saving at
    /// that close would put an empty version on the server before the real one. A flush of
    /// a read handle has nothing to save.
    pub async fn flush(&self, fh: u64) -> Result<(), Errno> {
        self.save_handle(fh, true).await
    }

    /// Always uploads a dirty file now: a program that asks for durability never has its
    /// save left to release.
    pub async fn fsync(&self, fh: u64) -> Result<(), Errno> {
        self.save_handle(fh, false).await
    }

    async fn save_handle(&self, fh: u64, may_wait_for_release: bool) -> Result<(), Errno> {
        match self.write_handle_state(fh) {
            Ok((ino, state)) => {
                let inode = self.lock_inode(ino).await;
                let mut state = state.lock().await;
                if may_wait_for_release && state.can_save_at_release() {
                    state.defer_save_to_release();
                    return Ok(());
                }
                self.commit(&inode, &mut state).await
            }
            Err(_) if self.inner.handles.lock().unwrap().contains_key(&fh) => Ok(()),
            Err(errno) => Err(errno),
        }
    }

    /// Only a size change is acted on; mode, owner and times are accepted and not stored. It
    /// cuts the open buffer, or loads, cuts and saves a file nobody here has open. Virtual
    /// files are read-only (`EROFS`).
    pub async fn setattr(
        &self,
        ino: Ino,
        _fh: Option<u64>,
        change: SetAttr,
    ) -> Result<Entry, Errno> {
        if let Some(size) = change.size {
            if VirtualNode::from_ino(ino).is_some() {
                return Err(Errno::EROFS);
            }
            self.check_writable_mount()?;
            check_file_size(size)?;
            let inode = self.lock_inode(ino).await;
            match self.write_state(ino) {
                Some(state) => {
                    self.truncate_buffer(&inode, &mut *state.lock().await, size)
                        .await?;
                }
                // An orphan's path names another file or nothing; only a handle whose save
                // was rejected (its buffer discarded) gets here.
                None if self.is_orphaned(ino) => return Err(Errno::ESTALE),
                None => self.truncate_closed_file(&inode, size).await?,
            }
        }
        self.getattr(ino).await
    }

    /// `O_TRUNC` or `truncate(2)` on a file open for writing in this mount. The InodeLock is
    /// held, so an append whose outcome is unknown is settled by committing it.
    async fn truncate_buffer(
        &self,
        inode: &InodeGuard,
        state: &mut WriteState,
        size: u64,
    ) -> Result<(), Errno> {
        debug_assert_eq!(inode.ino(), state.ino);
        state.ensure_live()?;
        if matches!(state.mode(), BufferMode::Append { .. }) {
            if state.pending().is_some() {
                self.commit(inode, state).await?;
            }
            // Emptied, nothing of the old content survives: no need to load it, only to know
            // which version the next save replaces (`truncate` handles that case).
            if size > 0 {
                self.switch_to_whole(state).await?;
            }
        }
        let ino = state.ino;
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
        let base_etag = self.base_etag_for(ino, meta.etag.as_deref());
        let mut buffer = self.new_buffer(&path)?;
        let etag = meta.etag.clone().ok_or(Errno::EIO)?;
        self.load_into(&path, &etag, size.min(file_size(&meta)), &mut buffer)
            .await?;
        let mut state = WriteState::new(ino, buffer, base_etag);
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
        let path = self.path_of(state.ino)?;
        Err(self.log_failure(Op::Append, &path, Errno::EIO, APPEND_OUTCOME_UNKNOWN))
    }

    /// An append-only buffer becomes a whole-file buffer: old content (pinned to the base
    /// ETag, loaded in 1 MiB ranges) followed by the appended bytes. A changed file means the
    /// appended bytes were based on content that no longer exists: `ESTALE`.
    pub(crate) async fn switch_to_whole(&self, state: &mut WriteState) -> Result<(), Errno> {
        let BufferMode::Append { base_size } = state.mode() else {
            return Ok(());
        };
        self.check_append_settled(state)?;
        let path = self.path_of(state.ino)?;
        let Some(base) = state.base_etag.clone() else {
            return Err(self.log_failure(Op::Append, &path, Errno::EIO, APPEND_WITHOUT_BASE));
        };
        let mut whole = self.new_buffer(&path)?;
        if let Err(errno) = self.load_into(&path, &base, base_size, &mut whole).await {
            if errno == Errno::ESTALE {
                state.mark_lost();
            }
            return Err(errno);
        }
        whole
            .append_from(state.buffer())
            .map_err(|error| self.buffer_failure(&path, &error))?;
        state.replace_with_whole(whole);
        Ok(())
    }

    /// Uploads a dirty buffer, conditional on the base ETag (spec "When uploads happen"),
    /// under the file's InodeLock (Concurrency model rule 1). An upload whose response was
    /// lost keeps its key (`SaveStatus::OutcomeUnknown`), and the next commit reuses it
    /// (rule 4).
    pub(crate) async fn commit(
        &self,
        inode: &InodeGuard,
        state: &mut WriteState,
    ) -> Result<(), Errno> {
        debug_assert_eq!(inode.ino(), state.ino);
        state.ensure_live()?;
        for _ in 0..MAX_UPLOADS_PER_COMMIT {
            if !state.is_dirty() {
                return Ok(());
            }
            let path = match self.binding(state.ino) {
                Binding::Live { path, .. } => path,
                // Unlinked or replaced while open: never recreate it (spec "Writing").
                Binding::Orphaned => {
                    state.mark_clean();
                    return Ok(());
                }
                Binding::Virtual(_) | Binding::Unknown => return Err(Errno::ENOENT),
            };
            self.upload_once(state, &path).await?;
        }
        Ok(())
    }

    /// One upload of the buffer (or, for a lost append, of exactly the bytes that append sent).
    async fn upload_once(&self, state: &mut WriteState, path: &FsPath) -> Result<(), Errno> {
        let retrying = state.pending();
        let too_big_for_an_append = state.buffer().len() > IN_MEMORY_UPLOAD_MAX_BYTES;
        if retrying.is_none() && too_big_for_an_append {
            // An append body is sent from memory; more bytes than that go as a streamed
            // whole-file upload instead.
            self.switch_to_whole(state).await?;
        }
        let key = retrying.map_or_else(Uuid::new_v4, |pending| pending.key);
        let attempt = match state.mode() {
            BufferMode::Append { base_size } => {
                self.send_append(state, path, base_size, retrying, key)
                    .await?
            }
            BufferMode::Whole => self.send_whole(state, path, key).await?,
        };
        let sent_len = attempt.sent_len;
        match attempt.outcome(retrying.is_some()) {
            UploadOutcome::Saved(meta) => {
                self.after_upload(state, path, meta, sent_len, true);
                Ok(())
            }
            UploadOutcome::ReplayedOlder(meta) => {
                self.after_upload(state, path, meta, sent_len, false);
                state.mark_unsaved_after_replay();
                Ok(())
            }
            UploadOutcome::Conflict => {
                state.mark_lost();
                let detail = self.conflict_detail(path, state.base_etag.as_deref()).await;
                Err(self.log_failure(Op::Save, path, Errno::ESTALE, &detail))
            }
            UploadOutcome::OutcomeUnknown(error) => {
                Err(self.remote_failure(Op::Save, path, &error, RecordOnFailure::Keep))
            }
            UploadOutcome::Failed(error) => {
                state.upload_not_applied();
                Err(self.remote_failure(Op::Save, path, &error, RecordOnFailure::Keep))
            }
        }
    }

    /// Appended bytes never change: a retry re-sends exactly the bytes the lost append sent.
    async fn send_append(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        base_size: u64,
        retrying: Option<PendingUpload>,
        key: Uuid,
    ) -> Result<Attempt, Errno> {
        let Some(base) = state.base_etag.clone() else {
            return Err(self.log_failure(Op::Save, path, Errno::EIO, APPEND_WITHOUT_BASE));
        };
        let sent_len = retrying.map_or(state.buffer().len(), |pending| pending.sent_len);
        let bytes = state
            .buffer()
            .read_prefix(sent_len)
            .map_err(|error| self.buffer_failure(path, &error))?;
        state.start_upload(PendingUpload { key, sent_len });
        let result = self
            .inner
            .remote
            .append(path, bytes, base_size, &base, key)
            .await;
        Ok(Attempt {
            result,
            sent_len,
            sent_sha: None,
        })
    }

    /// Uploads the whole buffer: `If-None-Match: *` for a file not on the server yet, else
    /// `If-Match` on the base ETag (unconditional when none is known). The key is recorded as
    /// pending before the request, so a lost answer is retried with it (rule 4).
    async fn send_whole(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        key: Uuid,
    ) -> Result<Attempt, Errno> {
        let condition = match (&state.base_etag, state.on_server) {
            (_, false) => WriteCondition::IfAbsent,
            (Some(base), true) => WriteCondition::IfMatch(base.clone()),
            (None, true) => WriteCondition::None,
        };
        let (body, sha) = state
            .buffer()
            .upload_body()
            .map_err(|error| self.buffer_failure(path, &error))?;
        let sent_len = state.size();
        state.start_upload(PendingUpload { key, sent_len });
        let result = self
            .inner
            .remote
            .put(path, body, Some(sent_len), condition, key)
            .await;
        Ok(Attempt {
            result,
            sent_len,
            sent_sha: Some(sha),
        })
    }

    /// `sent_len`: an append's byte count (those bytes leave the buffer; any written since
    /// stay dirty), or the whole size that was uploaded. `buffer_is_this_version`: false when
    /// the server replayed an older attempt, so neither the content cache nor the kernel's
    /// pages hold `meta`'s version.
    fn after_upload(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        meta: Fresh<EntryMeta>,
        sent_len: u64,
        buffer_is_this_version: bool,
    ) {
        let changed_at = state.facts().unsaved_change_at();
        state.mark_saved(meta.etag.clone());
        let version = ContentKey::whole_of(&meta);
        match state.mode() {
            BufferMode::Append { .. } => {
                if let Err(error) = state.rebase_append(file_size(&meta), sent_len) {
                    // The saved bytes cannot leave the buffer, so a later append would send
                    // them twice: refuse further changes on these handles instead.
                    state.mark_lost();
                    self.buffer_failure(path, &error);
                }
            }
            BufferMode::Whole if buffer_is_this_version => self.cache_saved(state, &meta),
            BufferMode::Whole => {}
        }
        if buffer_is_this_version {
            self.inner
                .files
                .note_saved_from_kernel(state.ino, meta.etag.clone(), version);
            if let (Some(etag), Some(changed_at)) = (meta.etag.clone(), changed_at) {
                self.inner
                    .files
                    .remember_saved_change(state.ino, etag, changed_at);
            }
        } else {
            self.inner
                .files
                .set_served_etag(state.ino, meta.etag.clone());
        }
        self.apply_own_change(path, OwnChange::Wrote { meta });
    }

    /// Keeps a just-saved small file in the content cache, so the next open needs no `GET`.
    /// A file above `whole_file_max_bytes` is read by ranges, never as a cached whole copy.
    fn cache_saved(&self, state: &WriteState, meta: &EntryMeta) {
        let len = state.buffer().len();
        let fits =
            len <= self.inner.config.whole_file_max_bytes && len <= self.inner.content.capacity();
        let (Some(key), Some(etag)) = (ContentKey::whole_of(meta), &meta.etag) else {
            return;
        };
        if !fits {
            return;
        }
        if self
            .inner
            .content
            .insert_from(key, state.buffer().file(), len)
            .is_ok()
        {
            self.inner.files.set_cached(state.ino, key, etag.clone());
        }
    }

    /// For the error log: base and current versions, and who changed the file when.
    async fn conflict_detail(&self, path: &FsPath, base: Option<&str>) -> String {
        let base = base.unwrap_or("none");
        match self.inner.remote.stat(path).await {
            Ok(current) => {
                let current = current.into_inner();
                format!(
                    "base={base} current={} by={} at={}",
                    current.etag.unwrap_or_default(),
                    current.modified_by.unwrap_or_default(),
                    current
                        .modified_at
                        .map(|t| t.to_rfc3339())
                        .unwrap_or_default()
                )
            }
            Err(_) => format!("base={base} current=unknown"),
        }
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
            .map_err(|error| self.buffer_failure_of(state.ino, &error))
    }

    /// Under the InodeLock, so an open for write cannot pick up a state that is being dropped
    /// (Concurrency model rule 1). The last release uploads only a save a flush left to it
    /// (a file changed only by a truncate or a plain create, see `flush`); any other dirty
    /// buffer is discarded (spec "When uploads happen").
    pub(crate) async fn release_write(&self, ino: Ino, state: Arc<AsyncMutex<WriteState>>) {
        let inode = self.lock_inode(ino).await;
        let mut guard = state.lock().await;
        guard.handles = guard.handles.saturating_sub(1);
        if guard.handles > 0 {
            return;
        }
        if let Binding::Live { path, .. } = self.binding(ino)
            && guard.is_dirty()
        {
            if guard.saves_at_release() {
                self.save_at_release(&inode, &mut guard, &path).await;
            } else {
                // Its errors could not reach the program any more: always worth a line.
                self.inner
                    .errors
                    .record("release", &path, Errno::EIO, DISCARDED_AT_RELEASE);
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
            self.inner.inodes.lock().unwrap().detach(path);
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
                .record("release", path, errno, SAVE_AT_RELEASE_FAILED);
        }
    }

    pub(crate) fn write_handle_state(
        &self,
        fh: u64,
    ) -> Result<(Ino, Arc<AsyncMutex<WriteState>>), Errno> {
        match self.handle(fh)? {
            Handle::Write { ino, state, .. } => Ok((ino, state)),
            Handle::Virtual(_) | Handle::Read { .. } => Err(Errno::EBADF),
        }
    }
}
