use std::io;
use std::sync::Arc;

use agent_fs_client::{ClientError, WriteCondition, reqwest};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, parse_etag};
use bytes::Bytes;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::attr::{
    Attr, ERRORS_FILE_INO, Entry, Ino, Kind, OpenMode, Opened, STATUS_DIR_INO, STATUS_FILE_INO,
    SetAttr,
};
use crate::buffer::{BufferMode, PendingUpload, WriteBuffer, WriteState};
use crate::config::{IN_MEMORY_UPLOAD_MAX_BYTES, MAX_FILE_BYTES};
use crate::content::ContentKey;
use crate::errno::{Errno, Op, errno_for};
use crate::inodes::Origin;
use crate::names::{NameCheck, check_new_name, join_errno};

use super::{Handle, MountCore};

const DISCARDED_AT_RELEASE: &str = "unsaved changes discarded at the last close: no flush or fsync saved them (a failed upload, or writes through a memory mapping after close)";
const WRITE_AFTER_RELEASE: &str = "a write to a closed handle was discarded (writes through a memory mapping after the last close are not saved)";
const APPEND_OUTCOME_UNKNOWN: &str = "an earlier append's outcome is unknown; fsync first";
const APPEND_WITHOUT_BASE: &str = "append buffer has no base version";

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

fn file_size(meta: &EntryMeta) -> u64 {
    meta.size_bytes.unwrap_or(0).max(0) as u64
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
    pub(crate) fn base_etag_for(&self, ino: Ino, current: Option<&str>) -> Option<String> {
        let served = self
            .inner
            .files
            .lock()
            .unwrap()
            .get(&ino)
            .and_then(|file| file.served_etag.clone());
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
        let path = self
            .path_of(ino)
            .unwrap_or_else(|_| self.inner.config.root.clone());
        self.buffer_failure(&path, error)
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
        self.refuse_virtual(parent, name)?;
        let parent_path = self.path_of(parent)?;
        self.check_create_name(&parent_path, name)?;
        let path = parent_path.join(name).map_err(join_errno)?;

        let mut state = WriteState::new(0, self.new_buffer(&path)?, None);
        let ino = if mode.exclusive {
            let meta = self
                .inner
                .remote
                .put(
                    &path,
                    reqwest::Body::from(Bytes::new()),
                    Some(0),
                    WriteCondition::IfAbsent,
                    Uuid::new_v4(),
                )
                .await
                .map_err(|error| {
                    let errno = errno_for(&error, Op::ExclusiveCreate);
                    self.log_failure("create", &path, errno, &error.to_string())
                })?;
            state.base_etag = meta.etag.clone();
            self.inner.inodes.lock().unwrap().mark_on_server(&path);
            let ino = self.record_own_meta(&path, meta).ino;
            // The file is on the server now, not local: a subtree read must not hide it.
            self.invalidate_ancestors(&path);
            ino
        } else {
            state.dirty = true;
            state.on_server = false;
            self.inner
                .inodes
                .lock()
                .unwrap()
                .add_local(&path, Kind::File, Origin::PendingCreate)
        };
        state.ino = ino;
        // Installing a write state happens under the file's InodeLock (Concurrency model
        // rule 1), even though a new name rarely has one yet.
        let _inode = self.lock_inode(ino).await;
        let served_etag = state.base_etag.clone();
        self.inner
            .files
            .lock()
            .unwrap()
            .entry(ino)
            .or_default()
            .served_etag = served_etag;
        let state = self.install_write(state);
        let fh = self.insert_write_handle(ino, state, mode);
        let attr = Attr::new(
            ino,
            Kind::File,
            0,
            std::time::SystemTime::now(),
            true,
            self.owner(),
        );
        Ok((
            self.entry(attr),
            Opened {
                fh,
                keep_cache: false,
                direct_io: false,
            },
        ))
    }

    /// Spec "Writing": every write handle on a file in this mount shares one buffer. The
    /// InodeLock makes "is there a buffer? if not, load one and install it" one step, so two
    /// opens can never build two buffers (Concurrency model rule 1). A lost state counts as
    /// none: the new handle starts from the server.
    pub(crate) async fn open_for_write(&self, ino: Ino, mode: OpenMode) -> Result<Opened, Errno> {
        self.check_writable_mount()?;
        let _inode = self.lock_inode(ino).await;
        let state = match self.joinable_write_state(ino, mode).await? {
            Some(state) => state,
            None => self.new_write_state(ino, mode).await?,
        };
        let fh = self.insert_write_handle(ino, state, mode);
        Ok(Opened {
            fh,
            keep_cache: false,
            direct_io: false,
        })
    }

    /// Joins the file's live write state, if any. A handle that holds the state's lock can
    /// mark it lost without the InodeLock (a failed switch to whole-file), so the state is
    /// checked again once its lock is ours.
    async fn joinable_write_state(
        &self,
        ino: Ino,
        mode: OpenMode,
    ) -> Result<Option<Arc<AsyncMutex<WriteState>>>, Errno> {
        let Some(state) = self.write_state(ino) else {
            return Ok(None);
        };
        let mut guard = state.lock().await;
        if guard.is_lost() {
            return Ok(None);
        }
        self.join_write_state(&mut guard, mode).await?;
        drop(guard);
        Ok(Some(state))
    }

    fn insert_write_handle(
        &self,
        ino: Ino,
        state: Arc<AsyncMutex<WriteState>>,
        mode: OpenMode,
    ) -> u64 {
        let fh = self.new_fh();
        self.inner.handles.lock().unwrap().insert(
            fh,
            Handle::Write {
                ino,
                state,
                readable: mode.read,
            },
        );
        fh
    }

    /// Another handle on a file this mount already writes; the caller holds the InodeLock.
    /// The handle is counted only once the open succeeded, so a failed open never keeps the
    /// state alive.
    async fn join_write_state(&self, state: &mut WriteState, mode: OpenMode) -> Result<(), Errno> {
        if mode.truncate {
            self.truncate_buffer(state, 0).await?;
        } else if mode.read {
            self.switch_to_whole(state).await?;
        }
        state.handles += 1;
        Ok(())
    }

    async fn new_write_state(
        &self,
        ino: Ino,
        mode: OpenMode,
    ) -> Result<Arc<AsyncMutex<WriteState>>, Errno> {
        let path = self.path_of(ino)?;
        let meta = self.fetch_meta(&path).await?.ok_or(Errno::ENOENT)?;
        match Kind::of(&meta) {
            Kind::Dir => return Err(Errno::EISDIR),
            Kind::Symlink => return Err(Errno::ELOOP),
            Kind::File => {}
        }
        let base_etag = self.base_etag_for(ino, meta.etag.as_deref());
        let mut state = WriteState::new(ino, self.new_buffer(&path)?, base_etag);
        if mode.truncate {
            state.dirty = true;
        } else if mode.append && !mode.read {
            state.mode = BufferMode::Append {
                base_size: file_size(&meta),
            };
        } else {
            // Pinned to the version this open saw (`meta`), never the whole file in memory.
            let etag = meta.etag.clone().ok_or(Errno::EIO)?;
            self.load_into(&path, &etag, file_size(&meta), &mut state.buffer)
                .await?;
            if mode.read {
                // A readable handle shows the program this version: the mount (one actor)
                // has read it, so it is the base of the next save.
                state.base_etag = Some(etag.clone());
                self.inner
                    .files
                    .lock()
                    .unwrap()
                    .entry(ino)
                    .or_default()
                    .served_etag = Some(etag);
            }
        }
        state.publish_size();
        Ok(self.install_write(state))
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
                    let errno = errno_for(&error, Op::Read);
                    if errno == Errno::ESTALE {
                        // The record named a version that is gone: the kernel's retry re-stats.
                        self.inner.meta.lock().unwrap().invalidate(path);
                    }
                    self.log_failure("load", path, errno, &error.to_string())
                })?;
            buffer.write_at(start, &chunk).map_err(local)?;
            start = end;
        }
        Ok(())
    }

    pub async fn write(&self, fh: u64, offset: u64, data: Bytes) -> Result<u32, Errno> {
        check_file_size(offset.saturating_add(data.len() as u64))?;
        let (ino, state) = self.write_handle_state(fh).inspect_err(|_| {
            if let Some(ino) = self.take_released_write(fh) {
                let path = self
                    .path_of(ino)
                    .unwrap_or_else(|_| self.inner.config.root.clone());
                self.inner
                    .errors
                    .record("write", &path, Errno::EBADF, WRITE_AFTER_RELEASE);
            }
        })?;
        let mut state = state.lock().await;
        if state.is_lost() {
            return Err(Errno::ESTALE);
        }
        if let BufferMode::Append { base_size } = state.mode {
            let appending = offset == base_size + state.buffer.len();
            if !appending {
                self.switch_to_whole(&mut state).await?;
            }
        }
        state
            .write_at(offset, &data)
            .map_err(|error| self.buffer_failure_of(ino, &error))?;
        Ok(data.len() as u32)
    }

    /// Spec "When uploads happen": each `close` uploads a dirty file, so its errors reach
    /// the program. A flush of a read handle has nothing to save.
    pub async fn flush(&self, fh: u64) -> Result<(), Errno> {
        match self.write_handle_state(fh) {
            Ok((ino, state)) => {
                let _inode = self.lock_inode(ino).await;
                self.commit(&mut *state.lock().await).await
            }
            Err(_) if self.inner.handles.lock().unwrap().contains_key(&fh) => Ok(()),
            Err(errno) => Err(errno),
        }
    }

    pub async fn fsync(&self, fh: u64) -> Result<(), Errno> {
        self.flush(fh).await
    }

    pub async fn setattr(
        &self,
        ino: Ino,
        _fh: Option<u64>,
        change: SetAttr,
    ) -> Result<Entry, Errno> {
        if let Some(size) = change.size {
            if matches!(ino, STATUS_DIR_INO | ERRORS_FILE_INO | STATUS_FILE_INO) {
                return Err(Errno::EROFS);
            }
            self.check_writable_mount()?;
            check_file_size(size)?;
            let _inode = self.lock_inode(ino).await;
            match self.write_state(ino) {
                Some(state) => self.truncate_buffer(&mut *state.lock().await, size).await?,
                // An orphan's path names another file or nothing; only a handle whose save
                // was rejected (its buffer discarded) gets here.
                None if self.is_orphaned(ino) => return Err(Errno::ESTALE),
                None => self.truncate_closed_file(ino, size).await?,
            }
        }
        self.getattr(ino).await
    }

    /// `O_TRUNC` or `truncate(2)` on a file open for writing in this mount. The caller holds
    /// the InodeLock, so an append whose outcome is unknown is settled by committing it.
    async fn truncate_buffer(&self, state: &mut WriteState, size: u64) -> Result<(), Errno> {
        if state.is_lost() {
            return Err(Errno::ESTALE);
        }
        if matches!(state.mode, BufferMode::Append { .. }) {
            if state.pending.is_some() {
                self.commit(state).await?;
            }
            if size == 0 {
                // Nothing of the old content survives: no need to load it, only to know
                // which version the next save replaces.
                state.mode = BufferMode::Whole;
            } else {
                self.switch_to_whole(state).await?;
            }
        }
        let ino = state.ino;
        state
            .truncate(size)
            .map_err(|error| self.buffer_failure_of(ino, &error))
    }

    /// `truncate(2)` on a file nobody here has open: load (only the bytes that survive),
    /// cut, conditional save; errors reach the caller. The caller holds the InodeLock.
    async fn truncate_closed_file(&self, ino: Ino, size: u64) -> Result<(), Errno> {
        let path = self.path_of(ino)?;
        let meta = self.fetch_meta(&path).await?.ok_or(Errno::ENOENT)?;
        match Kind::of(&meta) {
            Kind::Dir => return Err(Errno::EISDIR),
            Kind::Symlink => return Err(Errno::EINVAL),
            Kind::File => {}
        }
        let base_etag = self.base_etag_for(ino, meta.etag.as_deref());
        let mut state = WriteState::new(ino, self.new_buffer(&path)?, base_etag);
        let etag = meta.etag.clone().ok_or(Errno::EIO)?;
        self.load_into(&path, &etag, size.min(file_size(&meta)), &mut state.buffer)
            .await?;
        state
            .truncate(size)
            .map_err(|error| self.buffer_failure(&path, &error))?;
        self.commit(&mut state).await
    }

    /// An append whose response was lost may or may not be on the server, so the version
    /// the buffer is based on is uncertain. Only a commit (under the InodeLock) settles it;
    /// paths without that lock refuse.
    fn check_append_settled(&self, state: &WriteState) -> Result<(), Errno> {
        if state.pending.is_none() {
            return Ok(());
        }
        let path = self.path_of(state.ino)?;
        Err(self.log_failure("append", &path, Errno::EIO, APPEND_OUTCOME_UNKNOWN))
    }

    /// An append-only buffer becomes a whole-file buffer: old content (pinned to the base
    /// ETag, loaded in 1 MiB ranges) followed by the appended bytes. A changed file means the
    /// appended bytes were based on content that no longer exists: `ESTALE`.
    pub(crate) async fn switch_to_whole(&self, state: &mut WriteState) -> Result<(), Errno> {
        let BufferMode::Append { base_size } = state.mode else {
            return Ok(());
        };
        self.check_append_settled(state)?;
        let path = self.path_of(state.ino)?;
        let Some(base) = state.base_etag.clone() else {
            return Err(self.log_failure("append", &path, Errno::EIO, APPEND_WITHOUT_BASE));
        };
        let mut whole = self.new_buffer(&path)?;
        if let Err(errno) = self.load_into(&path, &base, base_size, &mut whole).await {
            if errno == Errno::ESTALE {
                state.mark_lost();
            }
            return Err(errno);
        }
        whole
            .append_from(&state.buffer)
            .map_err(|error| self.buffer_failure(&path, &error))?;
        state.buffer = whole;
        state.mode = BufferMode::Whole;
        state.publish_size();
        Ok(())
    }

    /// Uploads a dirty buffer, conditional on the base ETag (spec "When uploads happen").
    /// The caller holds the file's InodeLock (Concurrency model rule 1). An upload whose
    /// response was lost keeps its key in `state.pending`, and the next commit reuses it
    /// (rule 4).
    pub(crate) async fn commit(&self, state: &mut WriteState) -> Result<(), Errno> {
        if state.is_lost() {
            return Err(Errno::ESTALE);
        }
        for _ in 0..MAX_UPLOADS_PER_COMMIT {
            if !state.dirty {
                return Ok(());
            }
            let (path, orphaned) = {
                let inodes = self.inner.inodes.lock().unwrap();
                let inode = inodes.get(state.ino).ok_or(Errno::ENOENT)?;
                (inode.path.clone(), inode.orphaned)
            };
            if orphaned {
                // Unlinked or replaced while open: never recreate it (spec "Writing").
                state.dirty = false;
                state.pending = None;
                return Ok(());
            }
            self.upload_once(state, &path).await?;
        }
        Ok(())
    }

    /// One upload of the buffer (or, for a lost append, of exactly the bytes that append sent).
    async fn upload_once(&self, state: &mut WriteState, path: &FsPath) -> Result<(), Errno> {
        let retrying = state.pending;
        let too_big_for_an_append = state.buffer.len() > IN_MEMORY_UPLOAD_MAX_BYTES;
        if retrying.is_none() && too_big_for_an_append {
            // An append body is sent from memory; more bytes than that go as a streamed
            // whole-file upload instead.
            self.switch_to_whole(state).await?;
        }
        let key = retrying.map_or_else(Uuid::new_v4, |pending| pending.key);
        let local = |error: io::Error| self.buffer_failure(path, &error);
        let (result, sent_len, sent_sha) = match state.mode {
            BufferMode::Append { base_size } => {
                let Some(base) = state.base_etag.clone() else {
                    return Err(self.log_failure("save", path, Errno::EIO, APPEND_WITHOUT_BASE));
                };
                // Appended bytes never change: a retry re-sends exactly what was sent before.
                let sent_len = retrying.map_or(state.buffer.len(), |pending| pending.sent_len);
                let bytes = state.buffer.read_prefix(sent_len).map_err(local)?;
                state.pending = Some(PendingUpload { key, sent_len });
                let result = self
                    .inner
                    .remote
                    .append(path, bytes, base_size, &base, key)
                    .await;
                (result, sent_len, None)
            }
            BufferMode::Whole => {
                let condition = match (&state.base_etag, state.on_server) {
                    (_, false) => WriteCondition::IfAbsent,
                    (Some(base), true) => WriteCondition::IfMatch(base.clone()),
                    (None, true) => WriteCondition::None,
                };
                let (body, sha) = state.buffer.upload_body().map_err(local)?;
                let sent_len = state.size();
                state.pending = Some(PendingUpload { key, sent_len });
                let result = self
                    .inner
                    .remote
                    .put(path, body, Some(sent_len), condition, key)
                    .await;
                (result, sent_len, Some(sha))
            }
        };
        match result {
            Ok(meta) => {
                state.pending = None;
                // A retried whole-file upload may have been answered with the *earlier*
                // attempt's recorded result: then the buffer still needs saving, on top of it.
                let replayed_older = retrying.is_some()
                    && sent_sha.is_some()
                    && meta.content_sha256.as_deref() != sent_sha.as_deref();
                self.after_upload(state, path, meta, sent_len, !replayed_older);
                if replayed_older {
                    state.dirty = true;
                }
                Ok(())
            }
            Err(error) => {
                if !outcome_unknown(&error) {
                    state.pending = None;
                }
                let errno = errno_for(&error, Op::Save);
                if errno == Errno::ESTALE {
                    state.mark_lost();
                    let detail = self.conflict_detail(path, state.base_etag.as_deref()).await;
                    return Err(self.log_failure("save", path, errno, &detail));
                }
                // Kept dirty: the next flush or fsync tries again (with the same key if the
                // outcome is unknown).
                Err(self.log_failure("save", path, errno, &error.to_string()))
            }
        }
    }

    /// `sent_len`: an append's byte count (those bytes leave the buffer; any written since
    /// stay dirty), or the whole size that was uploaded. `buffer_is_this_version`: false when
    /// the server replayed an older attempt, so neither the content cache nor the kernel's
    /// pages hold `meta`'s version.
    fn after_upload(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        meta: EntryMeta,
        sent_len: u64,
        buffer_is_this_version: bool,
    ) {
        state.dirty = false;
        state.on_server = true;
        state.base_etag = meta.etag.clone();
        let version = meta.node_id.zip(meta.version);
        match state.mode {
            BufferMode::Append { .. } => {
                state.mode = BufferMode::Append {
                    base_size: file_size(&meta),
                };
                if let Err(error) = state.buffer.drop_front(sent_len) {
                    // The saved bytes cannot leave the buffer, so a later append would send
                    // them twice: refuse further changes on these handles instead.
                    state.mark_lost();
                    self.buffer_failure(path, &error);
                }
                state.dirty = !state.is_lost() && !state.buffer.is_empty();
                state.publish_size();
            }
            BufferMode::Whole if buffer_is_this_version => self.cache_saved(state, &meta),
            BufferMode::Whole => {}
        }
        {
            let mut files = self.inner.files.lock().unwrap();
            let file = files.entry(state.ino).or_default();
            file.served_etag = meta.etag.clone();
            if buffer_is_this_version {
                // The kernel's pages already hold what was just written.
                file.kernel_version = version;
            }
        }
        self.inner.inodes.lock().unwrap().mark_on_server(path);
        self.invalidate_snapshots(path);
        self.record_own_meta(path, meta);
    }

    /// Keeps a just-saved small file in the content cache, so the next open needs no `GET`.
    /// A file above `whole_file_max_bytes` is read by ranges, never as a cached whole copy.
    fn cache_saved(&self, state: &WriteState, meta: &EntryMeta) {
        let len = state.buffer.len();
        let fits =
            len <= self.inner.config.whole_file_max_bytes && len <= self.inner.content.capacity();
        let (Some((node, version)), Some(etag)) = (meta.node_id.zip(meta.version), &meta.etag)
        else {
            return;
        };
        if !fits {
            return;
        }
        let key = ContentKey::whole(node, version);
        if self
            .inner
            .content
            .insert_from(key, state.buffer.file(), len)
            .is_ok()
        {
            self.inner
                .files
                .lock()
                .unwrap()
                .entry(state.ino)
                .or_default()
                .cached = Some((key, etag.clone()));
        }
    }

    /// For the error log: base and current versions, and who changed the file when.
    async fn conflict_detail(&self, path: &FsPath, base: Option<&str>) -> String {
        let base = base.unwrap_or("none");
        match self.inner.remote.stat(path).await {
            Ok(current) => format!(
                "base={base} current={} by={} at={}",
                current.etag.unwrap_or_default(),
                current.modified_by.unwrap_or_default(),
                current
                    .modified_at
                    .map(|t| t.to_rfc3339())
                    .unwrap_or_default()
            ),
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
        let mut state = state.lock().await;
        if state.is_lost() {
            return Err(Errno::ESTALE);
        }
        self.switch_to_whole(&mut state).await?;
        state
            .buffer
            .read_at(offset, size)
            .map_err(|error| self.buffer_failure_of(state.ino, &error))
    }

    /// Under the InodeLock, so an open for write cannot pick up a state that is being dropped
    /// (Concurrency model rule 1). Release never uploads (spec "When uploads happen").
    pub(crate) async fn release_write(&self, ino: Ino, state: Arc<AsyncMutex<WriteState>>) {
        let _inode = self.lock_inode(ino).await;
        let mut guard = state.lock().await;
        guard.handles = guard.handles.saturating_sub(1);
        if guard.handles > 0 {
            return;
        }
        let inode = self
            .inner
            .inodes
            .lock()
            .unwrap()
            .get(ino)
            .map(|inode| (inode.path.clone(), inode.origin, inode.orphaned));
        if let Some((path, _, false)) = &inode
            && guard.dirty
        {
            // Its errors could not reach the program any more: always worth a line.
            self.inner
                .errors
                .record("release", path, Errno::EIO, DISCARDED_AT_RELEASE);
        }
        drop(guard);
        // Only the state this handle shared: a newer one (after a rejected save, or a create
        // over a name whose file was deleted elsewhere) belongs to other handles.
        let installed = {
            let mut files = self.inner.files.lock().unwrap();
            match files.get_mut(&ino) {
                Some(file)
                    if file
                        .write
                        .as_ref()
                        .is_some_and(|write| Arc::ptr_eq(&write.state, &state)) =>
                {
                    file.write = None;
                    true
                }
                _ => false,
            }
        };
        // An orphan's path may name a newer file by now: only a still-attached pending
        // create is detached.
        if installed && let Some((path, Origin::PendingCreate, false)) = &inode {
            self.inner.inodes.lock().unwrap().detach(path);
        }
        self.forget_orphaned_file(ino);
    }

    pub(crate) fn write_handle_state(
        &self,
        fh: u64,
    ) -> Result<(Ino, Arc<AsyncMutex<WriteState>>), Errno> {
        match self.inner.handles.lock().unwrap().get(&fh) {
            Some(Handle::Write { ino, state, .. }) => Ok((*ino, state.clone())),
            _ => Err(Errno::EBADF),
        }
    }
}
