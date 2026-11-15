use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use mindmount_client::{WriteCondition, reqwest};
use mindmount_proto::content_hash::{ContentHash, ContentHasher};
use mindmount_proto::ids::ETag;
use uuid::Uuid;

use crate::attr::Ino;
use crate::config::IN_MEMORY_UPLOAD_MAX_BYTES;
use crate::errno::Errno;

/// Copies between files move at most this much at a time (Concurrency model rule 6).
const COPY_CHUNK_BYTES_U32: u32 = 1 << 20;
const COPY_CHUNK_BYTES: usize = COPY_CHUNK_BYTES_U32 as usize;

/// A file being written, held in an unnamed temp file in the mount's storage. A queued file
/// with no handle left holds its content in memory instead (`hold_in_memory`): up to two full
/// batches of files are held after their last close (spec "Holding the file"), and an open
/// temp file each would pass the usual limit of 1,024 open files per process.
pub struct WriteBuffer {
    content: Content,
    len: u64,
    /// Where a buffer held in memory gets a temp file again at its next change.
    dir: PathBuf,
}

enum Content {
    File(File),
    /// Never changed in place: a change moves the content back into a temp file first.
    Memory(Bytes),
}

impl WriteBuffer {
    pub fn new(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            content: Content::File(temp_file_in(dir)?),
            len: 0,
            dir: dir.to_owned(),
        })
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The temp file; none while the content is held in memory.
    pub fn file(&self) -> Option<&File> {
        match &self.content {
            Content::File(file) => Some(file),
            Content::Memory(_) => None,
        }
    }

    /// Reads the content into memory and closes the temp file. For a small buffer no handle
    /// writes to (a queued file after its last close).
    pub fn hold_in_memory(&mut self) -> io::Result<()> {
        if let Content::File(_) = self.content {
            self.content = Content::Memory(self.read_all()?);
        }
        Ok(())
    }

    /// The temp file to change, made again from the content held in memory if need be.
    fn writable(&mut self) -> io::Result<&File> {
        if let Content::Memory(bytes) = &self.content {
            let file = temp_file_in(&self.dir)?;
            file.write_all_at(bytes, 0)?;
            self.content = Content::File(file);
        }
        match &self.content {
            Content::File(file) => Ok(file),
            Content::Memory(_) => unreachable!("moved into a temp file above"),
        }
    }

    pub fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.writable()?.write_all_at(data, offset)?;
        self.len = self.len.max(offset + data.len() as u64);
        Ok(())
    }

    pub fn read_at(&self, offset: u64, size: u32) -> io::Result<Bytes> {
        let end = (offset + u64::from(size)).min(self.len);
        if offset >= end {
            return Ok(Bytes::new());
        }
        let file = match &self.content {
            Content::File(file) => file,
            Content::Memory(bytes) => {
                let range = usize::try_from(offset).map_err(io::Error::other)?
                    ..usize::try_from(end).map_err(io::Error::other)?;
                return Ok(bytes.slice(range));
            }
        };
        let mut out = vec![0u8; usize::try_from(end - offset).map_err(io::Error::other)?];
        file.read_exact_at(&mut out, offset)?;
        Ok(Bytes::from(out))
    }

    pub fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.writable()?.set_len(len)?;
        self.len = len;
        Ok(())
    }

    pub fn read_all(&self) -> io::Result<Bytes> {
        self.read_prefix(self.len)
    }

    /// The first `len` bytes (an append buffer's already-sent part, Concurrency model rule 4).
    pub fn read_prefix(&self, len: u64) -> io::Result<Bytes> {
        let len = u32::try_from(len.min(self.len))
            .map_err(|_| io::Error::other("buffer too large to read whole"))?;
        self.read_at(0, len)
    }

    /// Appends the first `len` bytes of `source`, 1 MiB at a time. It reads by position and
    /// never moves the source's offset, which every clone of that file shares.
    fn copy_prefix_of(&mut self, source: &File, len: u64) -> io::Result<()> {
        let mut chunk = vec![0u8; COPY_CHUNK_BYTES];
        let mut copied = 0;
        while copied < len {
            let want = usize::try_from(len - copied)
                .map_or(COPY_CHUNK_BYTES, |left| left.min(COPY_CHUNK_BYTES));
            source.read_exact_at(&mut chunk[..want], copied)?;
            let at = self.len;
            self.write_at(at, &chunk[..want])?;
            copied += want as u64;
        }
        Ok(())
    }

    /// The content from `start` to the end, 1 MiB at a time; it ends after the first error.
    pub fn chunks_from(&self, start: u64) -> impl Iterator<Item = io::Result<Bytes>> + '_ {
        let mut offset = start;
        std::iter::from_fn(move || {
            if offset >= self.len {
                return None;
            }
            let chunk = self.read_at(offset, COPY_CHUNK_BYTES_U32);
            offset = match &chunk {
                Ok(bytes) => offset + bytes.len() as u64,
                Err(_) => self.len,
            };
            Some(chunk)
        })
    }

    /// Appends another buffer's content, 1 MiB at a time (turning an append-only buffer into
    /// a whole-file buffer without holding either in memory).
    pub async fn append_from(&mut self, other: &WriteBuffer) -> io::Result<()> {
        self.writable()?;
        let mut target = self.try_clone()?;
        let source = other.try_clone()?;
        off_runtime(move || target.append_chunks(&source)).await?;
        self.len += other.len;
        Ok(())
    }

    /// Appends the first `len` bytes of `source` (a cached version), 1 MiB at a time.
    pub async fn append_file(&mut self, source: File, len: u64) -> io::Result<()> {
        self.writable()?;
        let mut target = self.try_clone()?;
        off_runtime(move || target.copy_prefix_of(&source, len)).await?;
        self.len += len;
        Ok(())
    }

    /// The same temp file (or bytes in memory) and length: a copy that blocking work can own.
    pub fn try_clone(&self) -> io::Result<Self> {
        let content = match &self.content {
            Content::File(file) => Content::File(file.try_clone()?),
            Content::Memory(bytes) => Content::Memory(bytes.clone()),
        };
        Ok(Self {
            content,
            len: self.len,
            dir: self.dir.clone(),
        })
    }

    fn append_chunks(&mut self, other: &WriteBuffer) -> io::Result<()> {
        for chunk in other.chunks_from(0) {
            let at = self.len;
            self.write_at(at, &chunk?)?;
        }
        Ok(())
    }

    /// Removes the first `count` bytes (an append buffer after its first `count` bytes were
    /// saved), shifting the rest down 1 MiB at a time.
    pub fn drop_front(&mut self, count: u64) -> io::Result<()> {
        let count = count.min(self.len);
        if let Content::Memory(bytes) = &self.content {
            let kept = bytes.slice(usize::try_from(count).map_err(io::Error::other)?..);
            self.content = Content::Memory(kept);
            self.len -= count;
            return Ok(());
        }
        let file = self.writable()?.try_clone()?;
        let mut moved = 0;
        for chunk in self.chunks_from(count) {
            let chunk = chunk?;
            file.write_all_at(&chunk, moved)?;
            moved += chunk.len() as u64;
        }
        self.set_len(self.len - count)
    }

    /// The upload body and the content hash of exactly what it sends, computed in the one
    /// pass that reads it. In memory (so the client can retry it) up to 64 MiB, else streamed
    /// from the temp file (sent once; a failed upload keeps its buffer for the next
    /// `flush`/`fsync`).
    pub async fn upload_body(&self) -> io::Result<(reqwest::Body, ContentHash)> {
        if self.len <= IN_MEMORY_UPLOAD_MAX_BYTES {
            let (bytes, hash) = self.bytes_and_hash().await?;
            return Ok((reqwest::Body::from(bytes), hash));
        }
        let content = self.try_clone()?;
        let hash = off_runtime(move || content.content_hash()).await?;
        Ok((reqwest::Body::wrap_stream(self.streamed_chunks()?), hash))
    }

    /// The whole content in memory and its content hash, read on the blocking pool. Only for
    /// a buffer known to be small (an upload body, a batch item).
    pub async fn bytes_and_hash(&self) -> io::Result<(Bytes, ContentHash)> {
        let content = self.try_clone()?;
        off_runtime(move || {
            let bytes = content.read_all()?;
            let mut hasher = ContentHasher::new();
            hasher.update(&bytes);
            Ok((bytes, hasher.finish().0))
        })
        .await
    }

    /// The content as a body stream, 1 MiB at a time, each read on the blocking pool. It
    /// reads by position: a detached cache copy of the same buffer may run meanwhile, and
    /// every clone of the file shares one offset.
    fn streamed_chunks(
        &self,
    ) -> io::Result<impl futures::Stream<Item = io::Result<Bytes>> + Send + 'static> {
        let content = self.try_clone()?;
        Ok(futures::stream::try_unfold(
            (content, 0),
            |(content, offset)| async move {
                if offset >= content.len {
                    return Ok(None);
                }
                let (content, chunk) = off_runtime(move || {
                    let chunk = content.read_at(offset, COPY_CHUNK_BYTES_U32)?;
                    Ok((content, chunk))
                })
                .await?;
                let next = offset + chunk.len() as u64;
                Ok(Some((chunk, (content, next))))
            },
        ))
    }

    fn content_hash(&self) -> io::Result<ContentHash> {
        let mut hasher = ContentHasher::new();
        for chunk in self.chunks_from(0) {
            hasher.update(&chunk?);
        }
        Ok(hasher.finish().0)
    }
}

fn temp_file_in(dir: &Path) -> io::Result<File> {
    std::fs::create_dir_all(dir)?;
    tempfile::tempfile_in(dir)
}

/// Runs blocking file work on tokio's blocking pool. FUSE requests are answered from the
/// runtime's workers, so work that reads or hashes up to 5 GiB must not run on them: every
/// other operation on the mount would wait for it. A panic in the work (a poisoned lock,
/// say) panics here too instead of turning into `EIO`: a bug fails loudly (B-51).
pub(crate) async fn off_runtime<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => Err(io::Error::other(error)),
    }
}

/// An upload whose outcome is unknown: the next commit reuses its key (Concurrency model
/// rule 4). `sent_len` is the length that upload sent (an append's bytes, or the whole file).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingUpload {
    pub key: Uuid,
    pub sent_len: u64,
}

/// What the buffer holds, and the version its next save replaces (spec "The base ETag").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BufferMode {
    /// The buffer holds the whole file.
    Whole { base: SaveBase },
    /// `O_APPEND` without reading: the buffer holds only bytes after the first `base_size`
    /// bytes of version `base_etag`. An append is conditional on that version, so it always
    /// has one.
    Append { base_size: u64, base_etag: ETag },
}

/// What a whole-file save is conditional on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveBase {
    /// A plain create not uploaded yet.
    NotOnServer,
    /// A file on the server, last seen at `etag` (unknown: `None`).
    OnServer { etag: Option<ETag> },
}

impl SaveBase {
    /// `If-None-Match: *` for a file not on the server yet, else `If-Match` on the base
    /// (unconditional when none is known).
    pub fn condition(&self) -> WriteCondition {
        match self {
            SaveBase::NotOnServer => WriteCondition::IfAbsent,
            SaveBase::OnServer { etag: Some(etag) } => WriteCondition::IfMatch(etag.clone()),
            SaveBase::OnServer { etag: None } => WriteCondition::None,
        }
    }
}

/// Whether a file's changes are saved: the write lifecycle of a `WriteState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveStatus {
    /// Nothing to upload: the last upload saved the buffer, or the file was unlinked or
    /// replaced while open (it is never recreated).
    Clean,
    /// Changed since the last upload (a write, a plain create, `O_TRUNC`, a truncate).
    Dirty,
    /// Changed, and an upload whose response never arrived: the server may or may not have
    /// applied it, so the next commit reuses its key (Concurrency model rule 4).
    OutcomeUnknown(PendingUpload),
    /// A save was rejected (`ESTALE`): the buffer is discarded and every later read, write
    /// or save on these handles fails until they are closed (spec "Lost saves").
    Lost,
}

/// What `getattr`, `lookup` and `open` need to know about a write state without waiting for
/// its lock, which uploads and loads hold for as long as the network takes.
#[derive(Debug, Default)]
pub struct WriteFacts {
    size: AtomicU64,
    lost: AtomicBool,
    /// Nanoseconds since the epoch of the last change no upload has saved yet; 0 when the
    /// server holds every change.
    unsaved_change_nanos: AtomicU64,
    /// Counts changes to the buffer's content, each counted before it touches the file: a
    /// copy made without the state's lock saw a single version when this did not move.
    changes: AtomicU64,
}

impl WriteFacts {
    pub fn size(&self) -> u64 {
        self.size.load(Ordering::Acquire)
    }

    /// When the buffer last changed, while that change is not on the server: the file's
    /// mtime until its save, since the server's times describe the version it replaces.
    pub fn unsaved_change_at(&self) -> Option<SystemTime> {
        match self.unsaved_change_nanos.load(Ordering::Acquire) {
            0 => None,
            nanos => Some(UNIX_EPOCH + Duration::from_nanos(nanos)),
        }
    }

    fn note_change_now(&self) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |since| {
                u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
            });
        self.unsaved_change_nanos.store(nanos, Ordering::Release);
    }

    fn note_saved(&self) {
        self.unsaved_change_nanos.store(0, Ordering::Release);
    }

    pub fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    pub fn changes(&self) -> u64 {
        self.changes.load(Ordering::Acquire)
    }

    fn note_content_change(&self) {
        self.changes.fetch_add(1, Ordering::AcqRel);
    }
}

/// One file's pending changes, shared by every write handle on it in this mount. The buffer
/// and its mode change only through its methods, which keep `facts` current.
pub struct WriteState {
    ino: Ino,
    buffer: WriteBuffer,
    mode: BufferMode,
    /// Open write handles sharing this state.
    handles: u32,
    status: SaveStatus,
    /// A `write` changed the buffer since the last successful upload. A truncate or a plain
    /// create does not count: only a written file is saved at every flush.
    written_since_upload: bool,
    /// A flush found the file changed only by a truncate or a plain create, and left its
    /// save to the last release. Cleared by a successful upload and by a later `write`.
    save_at_release: bool,
    /// `WriteFacts::changes` when a batch carrying this buffer was refused as a whole: the
    /// mount never saves that content again on its own (spec "A whole batch refused"); only
    /// a change after it makes the file unsaved again.
    refused_at: Option<u64>,
    /// An exclusive create (`O_EXCL`) not saved yet: its first save claims the name, and a
    /// conflict means the name was created elsewhere (spec "Exclusive create and the
    /// immediate-claim list").
    exclusive_create: bool,
    /// Where the file's save stands in the group-commit queue.
    group: GroupSave,
    facts: Arc<WriteFacts>,
}

/// A save through the group-commit queue (spec "Mount: group commit"): queued, and the copy
/// the batch in flight carries. Both can hold at once: a write during the send queues the
/// file again.
#[derive(Debug, Default)]
struct GroupSave {
    queued: bool,
    sending: Option<GroupSend>,
}

/// The copy of the buffer a batch in flight carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupSend {
    /// The item's key: an answer that never arrives leaves it pending for the next commit
    /// (Concurrency model rule 4).
    pub key: Uuid,
    pub sent_len: u64,
    /// `WriteFacts::changes` when the copy was taken: if it moved, the answer saved an older
    /// buffer than this one.
    pub changes: u64,
}

impl WriteState {
    /// A clean whole-file state of a file on the server, with one handle.
    pub fn on_server(ino: Ino, buffer: WriteBuffer, base_etag: Option<ETag>) -> Self {
        let base = SaveBase::OnServer { etag: base_etag };
        Self::start(ino, buffer, BufferMode::Whole { base })
    }

    /// A plain create: an empty file only this mount knows, dirty until its first upload.
    pub fn plain_create(ino: Ino, buffer: WriteBuffer) -> Self {
        let base = SaveBase::NotOnServer;
        let mut state = Self::start(ino, buffer, BufferMode::Whole { base });
        state.mark_dirty();
        state
    }

    /// An exclusive create claimed by its first save: a plain create that must not exist.
    pub fn exclusive_create(ino: Ino, buffer: WriteBuffer) -> Self {
        let mut state = Self::plain_create(ino, buffer);
        state.exclusive_create = true;
        state
    }

    /// An exclusive create whose first save has not landed yet.
    pub fn is_exclusive_create(&self) -> bool {
        self.exclusive_create
    }

    /// `O_TRUNC`: an empty whole file, dirty, replacing `base_etag` on save.
    pub fn truncated(ino: Ino, buffer: WriteBuffer, base_etag: Option<ETag>) -> Self {
        let mut state = Self::on_server(ino, buffer, base_etag);
        state.mark_dirty();
        state
    }

    /// `O_APPEND` without reading: the (empty) buffer collects bytes after the first
    /// `base_size` bytes of version `base_etag`.
    pub fn appending(ino: Ino, buffer: WriteBuffer, base_size: u64, base_etag: ETag) -> Self {
        debug_assert!(buffer.is_empty());
        let mode = BufferMode::Append {
            base_size,
            base_etag,
        };
        Self::start(ino, buffer, mode)
    }

    fn start(ino: Ino, buffer: WriteBuffer, mode: BufferMode) -> Self {
        let state = Self {
            ino,
            buffer,
            mode,
            handles: 1,
            status: SaveStatus::Clean,
            written_since_upload: false,
            save_at_release: false,
            refused_at: None,
            exclusive_create: false,
            group: GroupSave::default(),
            facts: Arc::default(),
        };
        state.publish_size();
        state
    }

    pub fn ino(&self) -> Ino {
        self.ino
    }

    /// The version the next save replaces, if one is known.
    pub fn base_etag(&self) -> Option<&ETag> {
        match &self.mode {
            BufferMode::Whole {
                base: SaveBase::OnServer { etag },
            } => etag.as_ref(),
            BufferMode::Whole {
                base: SaveBase::NotOnServer,
            } => None,
            BufferMode::Append { base_etag, .. } => Some(base_etag),
        }
    }

    pub fn is_appending(&self) -> bool {
        matches!(self.mode, BufferMode::Append { .. })
    }

    /// Some handle still has this state open.
    pub fn has_handles(&self) -> bool {
        self.handles > 0
    }

    /// The save is queued, or a batch in flight carries it: the sender, not the last
    /// release, lets go of this state (spec "Holding the file").
    pub fn in_group_commit(&self) -> bool {
        self.group.queued || self.group.sending.is_some()
    }

    /// Changes neither the queue nor the batch in flight holds: a flush has something to
    /// queue.
    pub fn has_unqueued_changes(&self) -> bool {
        if self.group.queued {
            return false;
        }
        self.group
            .sending
            .is_none_or(|send| send.changes != self.facts.changes())
    }

    /// The save went into the group-commit queue.
    pub fn mark_queued(&mut self) {
        self.group.queued = true;
    }

    /// The queue's entry for this file was taken into a batch: whether the save was still
    /// queued (a save made some other way meanwhile leaves nothing to send).
    pub fn leave_queue(&mut self) -> bool {
        std::mem::take(&mut self.group.queued)
    }

    /// The sender copied the buffer into the batch it is about to send.
    pub fn start_group_send(&mut self, key: Uuid) -> GroupSend {
        let send = GroupSend {
            key,
            sent_len: self.size(),
            changes: self.facts.changes(),
        };
        self.group.sending = Some(send);
        send
    }

    /// The batch's answer for this file arrived (or never will): the copy is no longer in
    /// flight. Whether the buffer changed since the copy was taken.
    pub fn finish_group_send(&mut self, send: GroupSend) -> bool {
        self.group.sending = None;
        send.changes != self.facts.changes()
    }

    /// Another handle opened on this state.
    pub fn join_handle(&mut self) {
        self.handles += 1;
    }

    /// A handle on this state closed; true when it was the last one.
    pub fn leave_handle(&mut self) -> bool {
        self.handles = self.handles.saturating_sub(1);
        self.handles == 0
    }

    pub fn size(&self) -> u64 {
        match self.mode {
            BufferMode::Whole { .. } => self.buffer.len(),
            BufferMode::Append { base_size, .. } => base_size + self.buffer.len(),
        }
    }

    pub fn buffer(&self) -> &WriteBuffer {
        &self.buffer
    }

    /// See `WriteBuffer::hold_in_memory`: not a change to the content.
    pub fn hold_in_memory(&mut self) -> io::Result<()> {
        self.buffer.hold_in_memory()
    }

    pub fn mode(&self) -> &BufferMode {
        &self.mode
    }

    pub fn facts(&self) -> Arc<WriteFacts> {
        self.facts.clone()
    }

    fn publish_size(&self) {
        self.facts.size.store(self.size(), Ordering::Release);
    }

    /// An append buffer became `whole`: the old content followed by the appended bytes.
    pub fn replace_with_whole(&mut self, whole: WriteBuffer) {
        self.facts.note_content_change();
        self.buffer = whole;
        self.become_whole();
        self.publish_size();
    }

    /// The buffer now holds the whole file: an append's base becomes the whole file's.
    fn become_whole(&mut self) {
        // `ETag` has no `Default` to `take`: move the mode out and rebuild it.
        let placeholder = BufferMode::Whole {
            base: SaveBase::NotOnServer,
        };
        self.mode = match std::mem::replace(&mut self.mode, placeholder) {
            BufferMode::Append { base_etag, .. } => BufferMode::Whole {
                base: SaveBase::OnServer {
                    etag: Some(base_etag),
                },
            },
            whole => whole,
        };
    }

    /// The first `sent_len` appended bytes were saved as version `base_etag`, `base_size`
    /// long: they leave the buffer, and any bytes appended since stay dirty.
    pub fn rebase_append(
        &mut self,
        base_size: u64,
        base_etag: ETag,
        sent_len: u64,
    ) -> io::Result<()> {
        debug_assert!(self.is_appending());
        self.facts.note_content_change();
        self.mode = BufferMode::Append {
            base_size,
            base_etag,
        };
        let dropped = self.buffer.drop_front(sent_len);
        if !self.buffer.is_empty() {
            // Only a `write` puts bytes in an append buffer.
            self.mark_dirty();
            self.written_since_upload = true;
        }
        self.publish_size();
        dropped
    }

    /// An upload saved the buffer as the server's version `etag`. A whole-file buffer's next
    /// save replaces that version; an append buffer's base moves with `rebase_append`.
    pub fn mark_saved(&mut self, etag: Option<ETag>) {
        self.mark_clean();
        if let BufferMode::Whole { base } = &mut self.mode {
            *base = SaveBase::OnServer { etag };
        }
        self.written_since_upload = false;
        self.save_at_release = false;
        self.exclusive_create = false;
    }

    /// Dirty only from a truncate or a plain create, with no upload in flight: a flush may
    /// leave its save to the last release (spec "When uploads happen").
    pub fn can_save_at_release(&self) -> bool {
        self.status == SaveStatus::Dirty && !self.written_since_upload
    }

    /// The server answered with an older attempt's result, so the buffer is still unsaved.
    /// It counts as written: the next flush saves it, whatever changed it.
    pub fn mark_unsaved_after_replay(&mut self) {
        self.mark_dirty();
        self.written_since_upload = true;
    }

    /// A flush left this file's save to the last release.
    pub fn defer_save_to_release(&mut self) {
        debug_assert!(self.can_save_at_release());
        self.save_at_release = true;
    }

    /// The last release saves this file instead of discarding it.
    pub fn saves_at_release(&self) -> bool {
        self.save_at_release && self.is_dirty()
    }

    #[cfg(test)]
    pub fn status(&self) -> SaveStatus {
        self.status
    }

    /// Has changes no upload is known to have saved.
    pub fn is_dirty(&self) -> bool {
        matches!(
            self.status,
            SaveStatus::Dirty | SaveStatus::OutcomeUnknown(_)
        )
    }

    pub fn is_lost(&self) -> bool {
        self.status == SaveStatus::Lost
    }

    /// The upload whose response never arrived, if any.
    pub fn pending(&self) -> Option<PendingUpload> {
        match self.status {
            SaveStatus::OutcomeUnknown(pending) => Some(pending),
            _ => None,
        }
    }

    /// `ESTALE` once a save was rejected (spec "Lost saves").
    pub fn ensure_live(&self) -> Result<(), Errno> {
        if self.is_lost() {
            Err(Errno::ESTALE)
        } else {
            Ok(())
        }
    }

    /// The buffer changed. An upload whose outcome is unknown stays pending: its key must
    /// still be reused.
    pub fn mark_dirty(&mut self) {
        if self.status == SaveStatus::Clean {
            self.status = SaveStatus::Dirty;
        }
        self.facts.note_change_now();
    }

    /// Nothing is left to upload.
    pub fn mark_clean(&mut self) {
        self.status = SaveStatus::Clean;
        self.facts.note_saved();
    }

    /// An upload of the dirty buffer is being sent with `pending`'s key: until its answer
    /// arrives, its outcome is unknown.
    pub fn start_upload(&mut self, pending: PendingUpload) {
        debug_assert!(self.is_dirty());
        self.status = SaveStatus::OutcomeUnknown(pending);
    }

    /// The upload failed in a way that proves the server did not apply it: still dirty, and
    /// the next commit uses a new key.
    pub fn upload_not_applied(&mut self) {
        if let SaveStatus::OutcomeUnknown(_) = self.status {
            self.status = SaveStatus::Dirty;
        }
    }

    /// A batch carrying the copy `send` was refused as a whole. A change made after the
    /// copy was not refused: it stays unsaved, for its handle's next save.
    pub fn mark_refused(&mut self, send: GroupSend) {
        self.refused_at = Some(send.changes);
    }

    /// The buffer is what a refused batch carried, unchanged since: nothing to save until a
    /// new write or truncate.
    pub fn is_refused(&self) -> bool {
        self.refused_at == Some(self.facts.changes())
    }

    /// A save was rejected: the buffer is discarded (spec "Lost saves").
    pub fn mark_lost(&mut self) {
        self.status = SaveStatus::Lost;
        self.facts.lost.store(true, Ordering::Release);
    }

    /// Writes at a file offset. An append buffer takes only bytes at its end; the caller
    /// switches it to whole-file first for any other offset.
    pub fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        let at = match self.mode {
            BufferMode::Whole { .. } => offset,
            BufferMode::Append { base_size, .. } => offset - base_size,
        };
        self.facts.note_content_change();
        self.buffer.write_at(at, data)?;
        self.mark_dirty();
        self.written_since_upload = true;
        self.save_at_release = false;
        self.publish_size();
        Ok(())
    }

    /// Cuts or extends a whole-file buffer to `len`. An append buffer can only be emptied:
    /// nothing of the old content survives, so it becomes an empty whole-file buffer without
    /// loading it.
    pub fn truncate(&mut self, len: u64) -> io::Result<()> {
        if self.is_appending() {
            debug_assert_eq!(len, 0, "an append buffer loads the old content first");
            self.become_whole();
        }
        self.facts.note_content_change();
        self.buffer.set_len(len)?;
        self.mark_dirty();
        self.publish_size();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Seek, SeekFrom};

    use super::*;

    #[test]
    fn writes_past_the_end_grow_the_buffer_and_truncate_shrinks_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut buffer = WriteBuffer::new(dir.path()).unwrap();
        buffer.write_at(0, b"abcd").unwrap();
        buffer.write_at(1, b"XY").unwrap();
        assert_eq!(&buffer.read_all().unwrap()[..], b"aXYd");
        buffer.set_len(2).unwrap();
        assert_eq!(&buffer.read_all().unwrap()[..], b"aX");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn append_from_turns_a_suffix_into_the_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut suffix = WriteBuffer::new(dir.path()).unwrap();
        suffix.write_at(0, b"row\n").unwrap();
        let mut whole = WriteBuffer::new(dir.path()).unwrap();
        whole.write_at(0, b"old\n").unwrap();
        whole.append_from(&suffix).await.unwrap();
        assert_eq!(&whole.read_all().unwrap()[..], b"old\nrow\n");
    }

    #[test]
    fn drop_front_keeps_the_unsent_tail_across_chunk_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let mut buffer = WriteBuffer::new(dir.path()).unwrap();
        let data: Vec<u8> = (0..(3 * COPY_CHUNK_BYTES + 17))
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        buffer.write_at(0, &data).unwrap();
        buffer.drop_front(COPY_CHUNK_BYTES as u64 + 5).unwrap();
        assert_eq!(
            &buffer.read_all().unwrap()[..],
            &data[COPY_CHUNK_BYTES + 5..]
        );
    }

    /// One step of `the_buffer_matches_a_byte_vector_model`. `WriteAt` and `AppendFrom` carry
    /// a length; their bytes come from `pattern`.
    #[derive(Debug, Clone, Copy)]
    enum Step {
        WriteAt(u64, usize),
        SetLen(u64),
        DropFront(u64),
        AppendFrom(usize),
        ReadAt(u64, u32),
    }

    fn pattern(len: usize, seed: usize) -> Vec<u8> {
        (0..len)
            .map(|i| u8::try_from((i + seed) % 251).unwrap())
            .collect()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_buffer_matches_a_byte_vector_model() {
        const MIB: usize = COPY_CHUNK_BYTES;
        let cases: [(&str, &[Step]); 12] = [
            ("a write into an empty buffer", &[Step::WriteAt(0, 10)]),
            (
                "a write past the end leaves a zero gap",
                &[Step::WriteAt(0, 4), Step::WriteAt(10, 3)],
            ),
            (
                "an overwrite inside keeps the rest",
                &[Step::WriteAt(0, 8), Step::WriteAt(2, 3)],
            ),
            (
                "set_len shrinks, then grows with zeros",
                &[Step::WriteAt(0, 10), Step::SetLen(4), Step::SetLen(12)],
            ),
            (
                "drop_front inside the first chunk",
                &[Step::WriteAt(0, 100), Step::DropFront(30)],
            ),
            (
                "drop_front across chunk boundaries",
                &[
                    Step::WriteAt(0, 3 * MIB + 17),
                    Step::DropFront(MIB as u64 + 5),
                ],
            ),
            (
                "drop_front of more than the length empties it",
                &[Step::WriteAt(0, 10), Step::DropFront(20)],
            ),
            (
                "a write after drop_front lands at the shifted offset",
                &[
                    Step::WriteAt(0, 10),
                    Step::DropFront(4),
                    Step::WriteAt(6, 3),
                ],
            ),
            (
                "append_from a buffer longer than two chunks",
                &[Step::WriteAt(0, 5), Step::AppendFrom(2 * MIB + 3)],
            ),
            (
                "append_from an empty buffer changes nothing",
                &[Step::WriteAt(0, 5), Step::AppendFrom(0)],
            ),
            (
                "read_at is clamped at the end and empty past it",
                &[
                    Step::WriteAt(0, 10),
                    Step::ReadAt(8, 10),
                    Step::ReadAt(10, 4),
                    Step::ReadAt(20, 4),
                ],
            ),
            (
                "read_at across a chunk boundary",
                &[Step::WriteAt(0, MIB + 10), Step::ReadAt(MIB as u64 - 5, 20)],
            ),
        ];
        for (description, steps) in cases {
            let dir = tempfile::tempdir().unwrap();
            let mut buffer = WriteBuffer::new(dir.path()).unwrap();
            let mut model: Vec<u8> = Vec::new();
            for (index, &step) in steps.iter().enumerate() {
                let at = format!("{description}, step {index}: {step:?}");
                match step {
                    Step::WriteAt(offset, len) => {
                        let data = pattern(len, index);
                        buffer.write_at(offset, &data).unwrap();
                        let start = usize::try_from(offset).unwrap();
                        let end = start + len;
                        if model.len() < end {
                            model.resize(end, 0);
                        }
                        model[start..end].copy_from_slice(&data);
                    }
                    Step::SetLen(len) => {
                        buffer.set_len(len).unwrap();
                        model.resize(usize::try_from(len).unwrap(), 0);
                    }
                    Step::DropFront(count) => {
                        buffer.drop_front(count).unwrap();
                        let cut = usize::try_from(count).unwrap().min(model.len());
                        model = model.split_off(cut);
                    }
                    Step::AppendFrom(len) => {
                        let data = pattern(len, index);
                        let mut other = WriteBuffer::new(dir.path()).unwrap();
                        other.write_at(0, &data).unwrap();
                        buffer.append_from(&other).await.unwrap();
                        model.extend_from_slice(&data);
                    }
                    Step::ReadAt(offset, size) => {
                        let offset_index = usize::try_from(offset).unwrap();
                        let start = offset_index.min(model.len());
                        let end = (offset_index + size as usize).min(model.len());
                        assert_eq!(
                            &buffer.read_at(offset, size).unwrap()[..],
                            &model[start..end],
                            "{at}"
                        );
                    }
                }
                assert_eq!(buffer.len(), model.len() as u64, "length after {at}");
                // Compared with `==`, not `assert_eq!`: a failure would print megabytes.
                assert!(
                    buffer.read_all().unwrap()[..] == model[..],
                    "content after {at}"
                );
            }
        }
    }

    fn buffer_holding(dir: &tempfile::TempDir, len: usize) -> (WriteBuffer, Vec<u8>) {
        let mut buffer = WriteBuffer::new(dir.path()).unwrap();
        let data: Vec<u8> = (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect();
        buffer.write_at(0, &data).unwrap();
        (buffer, data)
    }

    fn chunk_lengths(buffer: &WriteBuffer, start: u64) -> Vec<usize> {
        buffer
            .chunks_from(start)
            .map(|chunk| chunk.unwrap().len())
            .collect()
    }

    #[test]
    fn a_buffer_held_in_memory_reads_the_same_and_changes_in_a_new_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut buffer = WriteBuffer::new(dir.path()).unwrap();
        buffer.write_at(0, b"hello world").unwrap();
        buffer.hold_in_memory().unwrap();
        assert!(buffer.file().is_none(), "no temp file is held");
        assert_eq!(&buffer.read_at(6, 5).unwrap()[..], b"world");
        let copy = buffer.try_clone().unwrap();
        buffer.write_at(0, b"HELLO").unwrap();
        assert!(buffer.file().is_some());
        assert_eq!(&buffer.read_all().unwrap()[..], b"HELLO world");
        assert_eq!(
            &copy.read_all().unwrap()[..],
            b"hello world",
            "a copy keeps its bytes"
        );
        buffer.hold_in_memory().unwrap();
        buffer.drop_front(6).unwrap();
        assert_eq!(&buffer.read_all().unwrap()[..], b"world");
        buffer.set_len(2).unwrap();
        assert_eq!(&buffer.read_all().unwrap()[..], b"wo");
    }

    #[test]
    fn an_empty_buffer_has_no_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let (buffer, _) = buffer_holding(&dir, 0);
        assert!(chunk_lengths(&buffer, 0).is_empty());
    }

    #[test]
    fn an_exact_multiple_of_the_chunk_size_ends_on_a_full_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let (buffer, _) = buffer_holding(&dir, 2 * COPY_CHUNK_BYTES);
        assert_eq!(
            chunk_lengths(&buffer, 0),
            [COPY_CHUNK_BYTES, COPY_CHUNK_BYTES]
        );
    }

    #[test]
    fn a_ragged_tail_is_the_last_short_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let (buffer, data) = buffer_holding(&dir, COPY_CHUNK_BYTES + 17);
        assert_eq!(chunk_lengths(&buffer, 0), [COPY_CHUNK_BYTES, 17]);
        let joined: Vec<u8> = buffer
            .chunks_from(0)
            .flat_map(|chunk| chunk.unwrap().to_vec())
            .collect();
        assert_eq!(joined, data);
    }

    #[test]
    fn chunks_from_mid_chunk_cover_the_rest_of_the_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let (buffer, data) = buffer_holding(&dir, 2 * COPY_CHUNK_BYTES);
        let start = COPY_CHUNK_BYTES / 2;
        assert_eq!(
            chunk_lengths(&buffer, start as u64),
            [COPY_CHUNK_BYTES, COPY_CHUNK_BYTES / 2]
        );
        let joined: Vec<u8> = buffer
            .chunks_from(start as u64)
            .flat_map(|chunk| chunk.unwrap().to_vec())
            .collect();
        assert_eq!(joined, data[start..]);
        assert!(chunk_lengths(&buffer, data.len() as u64).is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    #[should_panic(expected = "a bug in blocking work")]
    async fn a_panic_off_the_runtime_is_not_an_io_error() {
        let _ = off_runtime(|| -> io::Result<()> { panic!("a bug in blocking work") }).await;
    }

    /// A cached file may share its offset with another clone: the load reads it by
    /// position from its start, wherever that offset stands.
    #[tokio::test(flavor = "current_thread")]
    async fn append_file_reads_its_source_from_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = tempfile::tempfile_in(dir.path()).unwrap();
        source.write_all_at(b"cached", 0).unwrap();
        source.seek(SeekFrom::Start(4)).unwrap();
        let mut buffer = WriteBuffer::new(dir.path()).unwrap();
        buffer.append_file(source, 6).await.unwrap();
        assert_eq!(&buffer.read_all().unwrap()[..], b"cached");
    }

    /// A streamed body reads the buffer by position: a seek on a clone of the buffer's file
    /// (which shares its offset) while the body is sent changes nothing it sends.
    #[tokio::test(flavor = "current_thread")]
    async fn a_streamed_body_ignores_the_shared_offset() {
        use futures::TryStreamExt;
        let dir = tempfile::tempdir().unwrap();
        let mut buffer = WriteBuffer::new(dir.path()).unwrap();
        let data: Vec<u8> = (0..(2 * COPY_CHUNK_BYTES + 9))
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        buffer.write_at(0, &data).unwrap();
        let mut stream = std::pin::pin!(buffer.streamed_chunks().unwrap());
        let mut sent = stream.try_next().await.unwrap().unwrap().to_vec();
        let mut shared = buffer.file().unwrap();
        shared.seek(SeekFrom::Start(5)).unwrap();
        while let Some(chunk) = stream.try_next().await.unwrap() {
            sent.extend_from_slice(&chunk);
        }
        assert!(sent == data, "sent {} bytes", sent.len());
    }

    /// The content hash of `hello`: SHA-256 of its one block's SHA-256.
    const HELLO_HASH: &str = "9595c9df90075148eb06860365df33584b75bff782a510c6cd4883a419833d50";
    /// rclone's vector for 4,194,305 bytes of `A`: one byte past the first block.
    const TWO_BLOCK_HASH: &str = "8f553da8d00d0bf509d8470e242888be33019c20c0544811f5b2b89e98360b92";

    #[tokio::test(flavor = "current_thread")]
    async fn the_upload_hash_matches_the_content() {
        let dir = tempfile::tempdir().unwrap();
        let mut buffer = WriteBuffer::new(dir.path()).unwrap();
        buffer.write_at(0, b"hello").unwrap();
        let (_, hash) = buffer.upload_body().await.unwrap();
        assert_eq!(hash.to_hex(), HELLO_HASH);
    }

    /// A body streamed from the temp file is hashed chunk by chunk, across block boundaries.
    #[test]
    fn the_streamed_hash_matches_the_content() {
        let dir = tempfile::tempdir().unwrap();
        let mut buffer = WriteBuffer::new(dir.path()).unwrap();
        buffer.write_at(0, &vec![b'A'; 4_194_305]).unwrap();
        assert_eq!(buffer.content_hash().unwrap().to_hex(), TWO_BLOCK_HASH);
    }

    /// Building an upload body awaits its file work, so other tasks on the runtime run
    /// meanwhile (FUSE requests are answered from the same workers). The runtime's only
    /// blocking thread is busy until the other task has run, so the body cannot be built
    /// before the first await: no timing decides the outcome.
    #[test]
    fn building_an_upload_body_yields_to_other_tasks() {
        const NEVER_RELEASED: Duration = Duration::from_secs(10);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let mut buffer = WriteBuffer::new(dir.path()).unwrap();
            buffer.write_at(0, &[7u8; 4096]).unwrap();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let busy = tokio::task::spawn_blocking(move || released.recv_timeout(NEVER_RELEASED));
            let ran = Arc::new(AtomicBool::new(false));
            tokio::spawn({
                let ran = ran.clone();
                async move {
                    ran.store(true, Ordering::SeqCst);
                    let _ = release.send(());
                }
            });
            buffer.upload_body().await.unwrap();
            assert!(
                ran.load(Ordering::SeqCst),
                "the other task ran while the body was built"
            );
            busy.await.unwrap().unwrap();
        });
    }

    fn state(dir: &tempfile::TempDir) -> WriteState {
        WriteState::on_server(Ino(16), WriteBuffer::new(dir.path()).unwrap(), None)
    }

    const BASE_ETAG: &str = "\"n:1\"";

    fn appending(dir: &tempfile::TempDir, base_size: u64) -> WriteState {
        let buffer = WriteBuffer::new(dir.path()).unwrap();
        WriteState::appending(Ino(16), buffer, base_size, ETag::from(BASE_ETAG))
    }

    fn pending() -> PendingUpload {
        PendingUpload {
            key: Uuid::new_v4(),
            sent_len: 3,
        }
    }

    #[test]
    fn a_write_makes_a_clean_state_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state(&dir);
        assert_eq!(state.status(), SaveStatus::Clean);
        state.write_at(0, b"abc").unwrap();
        assert_eq!(state.status(), SaveStatus::Dirty);
        assert!(state.is_dirty());
    }

    #[test]
    fn a_truncate_without_a_write_can_save_at_release() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state(&dir);
        state.truncate(0).unwrap();
        assert!(state.can_save_at_release());
        state.defer_save_to_release();
        assert!(state.saves_at_release());
    }

    #[test]
    fn a_write_after_a_deferred_save_saves_at_the_next_flush() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state(&dir);
        state.truncate(0).unwrap();
        state.defer_save_to_release();
        state.write_at(0, b"new").unwrap();
        assert!(!state.can_save_at_release());
        assert!(!state.saves_at_release());
    }

    #[test]
    fn a_successful_upload_forgets_the_write_and_the_deferred_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state(&dir);
        state.write_at(0, b"abc").unwrap();
        state.mark_saved(Some("\"n:2\"".into()));
        state.truncate(1).unwrap();
        assert!(state.can_save_at_release());
        state.defer_save_to_release();
        state.mark_saved(Some("\"n:3\"".into()));
        assert!(!state.saves_at_release());
    }

    #[test]
    fn an_upload_in_flight_is_never_left_to_release() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state(&dir);
        state.truncate(0).unwrap();
        state.start_upload(pending());
        assert!(!state.can_save_at_release());
    }

    #[test]
    fn a_replayed_older_upload_saves_at_the_next_flush() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state(&dir);
        state.truncate(0).unwrap();
        state.mark_saved(Some("\"n:2\"".into()));
        state.mark_unsaved_after_replay();
        assert!(state.is_dirty());
        assert!(!state.can_save_at_release());
    }

    #[test]
    fn a_write_during_an_unknown_outcome_keeps_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state(&dir);
        state.mark_dirty();
        let upload = pending();
        state.start_upload(upload);
        state.write_at(0, b"more").unwrap();
        assert_eq!(state.status(), SaveStatus::OutcomeUnknown(upload));
        assert_eq!(state.pending(), Some(upload));
        assert!(state.is_dirty());
    }

    #[test]
    fn an_upload_the_server_did_not_apply_stays_dirty_without_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state(&dir);
        state.mark_dirty();
        state.start_upload(pending());
        state.upload_not_applied();
        assert_eq!(state.status(), SaveStatus::Dirty);
        assert_eq!(state.pending(), None);
    }

    #[test]
    fn rebasing_an_append_keeps_the_bytes_written_since_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = appending(&dir, 10);
        state.write_at(10, b"sentmore").unwrap();
        assert_eq!(state.facts().size(), 18);
        state.mark_saved(Some("\"n:2\"".into()));
        state.rebase_append(14, "\"n:2\"".into(), 4).unwrap();
        assert_eq!(
            state.mode(),
            &BufferMode::Append {
                base_size: 14,
                base_etag: "\"n:2\"".into()
            }
        );
        assert_eq!(&state.buffer().read_all().unwrap()[..], b"more");
        assert_eq!(state.status(), SaveStatus::Dirty);
        assert_eq!(state.facts().size(), 18);
    }

    #[test]
    fn emptying_an_append_buffer_makes_it_an_empty_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = appending(&dir, 10);
        state.write_at(10, b"tail").unwrap();
        state.truncate(0).unwrap();
        let base = SaveBase::OnServer {
            etag: Some(ETag::from(BASE_ETAG)),
        };
        assert_eq!(state.mode(), &BufferMode::Whole { base });
        assert_eq!(state.facts().size(), 0);
    }

    #[test]
    fn replacing_with_a_whole_buffer_publishes_its_size() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = appending(&dir, 3);
        let mut whole = WriteBuffer::new(dir.path()).unwrap();
        whole.write_at(0, b"oldnew").unwrap();
        state.replace_with_whole(whole);
        let base = SaveBase::OnServer {
            etag: Some(ETag::from(BASE_ETAG)),
        };
        assert_eq!(state.mode(), &BufferMode::Whole { base });
        assert_eq!(state.facts().size(), 6);
    }

    #[test]
    fn a_plain_create_saves_if_absent_until_its_first_upload() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = WriteState::plain_create(Ino(16), WriteBuffer::new(dir.path()).unwrap());
        let BufferMode::Whole { base } = state.mode() else {
            panic!("a create holds the whole file");
        };
        assert_eq!(base.condition(), WriteCondition::IfAbsent);
        state.mark_saved(Some("\"n:2\"".into()));
        let BufferMode::Whole { base } = state.mode() else {
            panic!("a create holds the whole file");
        };
        assert_eq!(base.condition(), WriteCondition::IfMatch("\"n:2\"".into()));
        assert_eq!(
            SaveBase::OnServer { etag: None }.condition(),
            WriteCondition::None
        );
    }

    #[test]
    fn only_the_last_handle_to_leave_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state(&dir);
        state.join_handle();
        assert!(!state.leave_handle());
        assert!(state.leave_handle());
    }

    #[test]
    fn a_lost_state_stays_lost_and_refuses_everything() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state(&dir);
        state.mark_dirty();
        state.mark_lost();
        state.mark_dirty();
        assert_eq!(state.status(), SaveStatus::Lost);
        assert!(!state.is_dirty());
        assert!(state.facts().is_lost());
        assert_eq!(state.ensure_live(), Err(Errno::ESTALE));
    }
}
