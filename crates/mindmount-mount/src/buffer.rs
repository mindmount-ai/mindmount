use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use mindmount_client::{WriteCondition, reqwest};
use mindmount_proto::content_hash::{ContentHash, ContentHasher};
use mindmount_proto::ids::ETag;
use uuid::Uuid;

use crate::attr::Ino;
use crate::errno::Errno;
use crate::ranges::RangeSet;

/// Reads of the buffer for a body or a hash move at most this much at a time (Concurrency
/// model rule 6).
const COPY_CHUNK_BYTES_U32: u32 = 1 << 20;
#[cfg(test)]
const COPY_CHUNK_BYTES: usize = COPY_CHUNK_BYTES_U32 as usize;
/// Upload bodies up to this size are sent from memory, so the client can retry them.
const RETRYABLE_BODY_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// A file being written, held in an unnamed temp file in the mount's storage. A queued file
/// with no handle left holds its content in memory instead (`hold_in_memory`): up to two full
/// batches of files are held after their last close (spec "Holding the file"), and an open
/// temp file each would pass the usual limit of 1,024 open files per process.
pub struct WriteBuffer {
    content: Content,
    len: u64,
    /// Where a buffer held in memory gets a temp file again at its next change.
    dir: PathBuf,
    /// The maps of the temp file alive now (`map`), shared by the buffer's clones.
    maps: Arc<AtomicUsize>,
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
            maps: Arc::default(),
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

    /// The temp file to change, made again from the content held in memory if need be. A
    /// file mapped now is never changed in place: its content moves to a new temp file first
    /// (see `map`).
    fn writable(&mut self) -> io::Result<&File> {
        if let Content::Memory(bytes) = &self.content {
            let file = temp_file_in(&self.dir)?;
            file.write_all_at(bytes, 0)?;
            self.content = Content::File(file);
            self.maps = Arc::default();
        }
        if self.maps.load(Ordering::Acquire) > 0 {
            let file = temp_file_in(&self.dir)?;
            for (offset, chunk) in (0..)
                .step_by(COPY_CHUNK_BYTES_U32 as usize)
                .zip(self.chunks_from(0))
            {
                file.write_all_at(&chunk?, offset)?;
            }
            self.content = Content::File(file);
            self.maps = Arc::default();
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
        let len = u32::try_from(self.len)
            .map_err(|_| io::Error::other("buffer too large to read whole"))?;
        self.read_at(0, len)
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
            maps: self.maps.clone(),
        })
    }

    /// The temp file mapped read-only (the page cache holds it, not the heap), for blocking
    /// work that reads the whole buffer: a rewrite's diff. `None` for a buffer held in memory
    /// or empty. The map can outlive the state's lock: blocking work runs on when the save
    /// awaiting it is dropped (a shutdown's deadline), and the lock is released meanwhile. So
    /// while a map lives, a change moves the content to a new temp file (`writable`) instead
    /// of writing or truncating the mapped one, which would race the reads or end them with
    /// `SIGBUS`.
    pub fn map(&self) -> io::Result<Option<MappedBuffer>> {
        let Some(file) = self.file().filter(|_| !self.is_empty()) else {
            return Ok(None);
        };
        let len = usize::try_from(self.len).map_err(io::Error::other)?;
        let lease = MapLease::take(&self.maps);
        // SAFETY: a mapping is undefined behaviour if the file changes under it. The lease
        // counted above makes every change of this buffer, and of its clones, go to a new
        // temp file while the map lives (`writable`), and the caller holds the state's lock,
        // so no change is running now. The file is unnamed, in this mount's own folder: no
        // other process can open it.
        let map = unsafe { memmap2::MmapOptions::new().len(len).map(file)? };
        Ok(Some(MappedBuffer { map, _lease: lease }))
    }

    /// The upload body and the content hash of exactly what it sends, computed in the one
    /// pass that reads it. In memory (so the client can retry it) up to 64 MiB, else streamed
    /// from the temp file (sent once; a failed upload keeps its buffer for the next
    /// `flush`/`fsync`). `known_hash`, the hash of this content computed already (a rewrite's
    /// diff hashes the buffer), is not computed again.
    pub async fn upload_body(
        &self,
        known_hash: Option<ContentHash>,
    ) -> io::Result<(reqwest::Body, ContentHash)> {
        if self.len <= RETRYABLE_BODY_MAX_BYTES {
            let (bytes, hash) = match known_hash {
                Some(hash) => {
                    let content = self.try_clone()?;
                    (off_runtime(move || content.read_all()).await?, hash)
                }
                None => self.bytes_and_hash().await?,
            };
            return Ok((reqwest::Body::from(bytes), hash));
        }
        let hash = match known_hash {
            Some(hash) => hash,
            None => {
                let content = self.try_clone()?;
                off_runtime(move || content.content_hash()).await?
            }
        };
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

/// A read-only map of a buffer's temp file (`WriteBuffer::map`); the file is not changed
/// in place while it lives.
pub struct MappedBuffer {
    map: memmap2::Mmap,
    _lease: MapLease,
}

impl std::ops::Deref for MappedBuffer {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.map
    }
}

/// Counts one live map of a temp file, until dropped (after the map, as the field order of
/// `MappedBuffer` drops it).
struct MapLease(Arc<AtomicUsize>);

impl MapLease {
    fn take(maps: &Arc<AtomicUsize>) -> Self {
        maps.fetch_add(1, Ordering::AcqRel);
        Self(maps.clone())
    }
}

impl Drop for MapLease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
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
/// rule 4), with the same kind of request, since the server replays a key only to the
/// operation that recorded it (large-file writes spec, decision 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingUpload {
    pub key: Uuid,
    /// The length of the file the pending request would build (a `PUT`'s body, a `PATCH`'s
    /// result).
    pub sent_len: u64,
    pub kind: SaveKind,
    /// The request asked for the written version's manifest (`?manifest`): a retry under the
    /// key sends the same flag, since a replay answers as the first request was answered.
    pub with_manifest: bool,
}

/// The request a save is sent with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveKind {
    /// The whole file.
    Put,
    /// A delta onto the base version.
    Patch,
}

/// A rewrite's signature of its base (large-file writes spec, "A rewrite's signature"),
/// computed in the background from the content cache at `O_TRUNC` or a cut to 0. Only it is
/// kept of the base; it stays valid until the base moves.
pub enum SignatureSlot {
    /// No rewrite, or the base was not wholly cached: a rewrite is a full upload.
    None,
    /// Being computed; `None` when a chunk was evicted before it was read.
    Computing(SignatureTask),
    Ready(fast_rsync::Signature),
}

/// A signature being computed on the blocking pool. Dropped (the base moved, the slot was
/// cleared, the state went away), it tells the task to stop at its next piece: blocking work
/// cannot be aborted, and its result would only be thrown away.
pub struct SignatureTask {
    handle: tokio::task::JoinHandle<Option<fast_rsync::Signature>>,
    cancel: Arc<AtomicBool>,
}

impl SignatureTask {
    /// `cancel` is the flag the task checks between pieces.
    pub fn new(
        handle: tokio::task::JoinHandle<Option<fast_rsync::Signature>>,
        cancel: Arc<AtomicBool>,
    ) -> Self {
        Self { handle, cancel }
    }

    /// Waits for the task's signature.
    pub async fn finish(mut self) -> Result<Option<fast_rsync::Signature>, tokio::task::JoinError> {
        (&mut self.handle).await
    }
}

impl Drop for SignatureTask {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

/// What a save is conditional on: the version it replaces (spec "The base ETag").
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

/// One file's pending changes, shared by every write handle on it in this mount: a partial
/// buffer (large-file writes spec, "The mount: one partial buffer"). The temp file is as long
/// as the file and holds only the `present` ranges; a hole, a range below `kept_base_len` not
/// present, still equals the base and is fetched from it when read or saved. The buffer
/// changes only through these methods, which keep `facts` current.
pub struct WriteState {
    ino: Ino,
    buffer: WriteBuffer,
    /// The version the next save replaces.
    base: SaveBase,
    /// The base version's size, from the same record as its ETag; none for a file not on
    /// the server, or a base not known.
    base_size: Option<u64>,
    /// Bytes below this length that were not written still equal the base: the smallest
    /// length the file was cut to since the base. Never above the file's length.
    kept_base_len: u64,
    /// The ranges the temp file holds: written, or fetched from the base.
    present: RangeSet,
    /// The ranges written since the base. Every byte at or past `kept_base_len` differs from
    /// the base too (a cut and a regrowth leaves zeros, not base bytes).
    changed: RangeSet,
    /// The base's signature for a rewrite delta; cleared when the base moves.
    signature: SignatureSlot,
    /// A retried delta was answered with a result that may be an earlier attempt's: the
    /// next save sends the changes again as a delta onto it, whatever their size (spec
    /// decision 2). Cleared by a save.
    resend_delta: bool,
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
    /// The copy's length.
    pub sent_len: u64,
    /// `WriteFacts::changes` when the copy was taken: if it moved, the answer saved an older
    /// buffer than this one.
    pub changes: u64,
}

impl WriteState {
    /// A clean state of a file on the server, with one handle: nothing is fetched, the whole
    /// base is one hole (spec "Opening").
    pub fn on_server(
        ino: Ino,
        mut buffer: WriteBuffer,
        base_etag: Option<ETag>,
        base_size: u64,
    ) -> io::Result<Self> {
        buffer.set_len(base_size)?;
        let base = SaveBase::OnServer { etag: base_etag };
        Ok(Self::start(ino, buffer, base, Some(base_size)))
    }

    /// A plain create: an empty file only this mount knows, dirty until its first upload.
    pub fn plain_create(ino: Ino, buffer: WriteBuffer) -> Self {
        let mut state = Self::start(ino, buffer, SaveBase::NotOnServer, None);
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

    /// `O_TRUNC`: an empty file, dirty, replacing `base_etag` (`base_size` long) on save.
    /// Nothing of the base is kept.
    pub fn truncated(
        ino: Ino,
        buffer: WriteBuffer,
        base_etag: Option<ETag>,
        base_size: Option<u64>,
    ) -> Self {
        debug_assert!(buffer.is_empty());
        let base = SaveBase::OnServer { etag: base_etag };
        let mut state = Self::start(ino, buffer, base, base_size);
        state.mark_dirty();
        state
    }

    /// A state whose buffer is as long as the bytes it keeps of `base`.
    fn start(ino: Ino, buffer: WriteBuffer, base: SaveBase, base_size: Option<u64>) -> Self {
        let state = Self {
            ino,
            kept_base_len: buffer.len(),
            buffer,
            base,
            base_size,
            present: RangeSet::default(),
            changed: RangeSet::default(),
            signature: SignatureSlot::None,
            resend_delta: false,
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
        match &self.base {
            SaveBase::OnServer { etag } => etag.as_ref(),
            SaveBase::NotOnServer => None,
        }
    }

    pub fn base(&self) -> &SaveBase {
        &self.base
    }

    /// The base version's size, when the base is on the server and known.
    pub fn base_size(&self) -> Option<u64> {
        self.base_size
    }

    /// Some handle still has this state open.
    pub fn has_handles(&self) -> bool {
        self.handles > 0
    }

    /// The save is queued, or a batch in flight carries it: the sender, not the last
    /// release, lets go of this state (spec "Holding the file").
    pub fn is_sending(&self) -> bool {
        self.group.sending.is_some()
    }

    /// Queued for a batch, or carried by the batch in flight.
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
        self.buffer.len()
    }

    pub fn buffer(&self) -> &WriteBuffer {
        &self.buffer
    }

    /// See `WriteBuffer::hold_in_memory`: not a change to the content.
    pub fn hold_in_memory(&mut self) -> io::Result<()> {
        self.buffer.hold_in_memory()
    }

    pub fn facts(&self) -> Arc<WriteFacts> {
        self.facts.clone()
    }

    fn publish_size(&self) {
        self.facts.size.store(self.size(), Ordering::Release);
    }

    /// The ranges of `range` that are holes: below the bytes kept from the base (and the
    /// file's end), and not held here.
    pub fn holes_in(&self, range: Range<u64>) -> Vec<Range<u64>> {
        let kept = self.kept_base_len.min(self.size());
        let end = range.end.min(kept);
        if range.start >= end {
            return Vec::new();
        }
        self.present.missing_in(range.start..end)
    }

    /// Writes base bytes fetched for `at..` into the holes they cover, and only there: a
    /// byte written here is never overwritten by the base (spec "Reading and writing"). Not
    /// a change of the content: the file already showed these bytes.
    pub fn fill(&mut self, at: u64, bytes: &[u8]) -> io::Result<()> {
        let end = at + bytes.len() as u64;
        for hole in self.holes_in(at..end) {
            let from = usize::try_from(hole.start - at).map_err(io::Error::other)?;
            let to = usize::try_from(hole.end - at).map_err(io::Error::other)?;
            self.buffer.write_at(hole.start, &bytes[from..to])?;
            self.present.insert(hole);
        }
        Ok(())
    }

    /// A save made the server's version `etag`, `size` long, from this buffer: it is the
    /// base from now on, and every byte here equals it (spec "Saving"). Bytes at or past the
    /// old kept length are held here (written, or the zeros of a regrowth); a hole below it
    /// is still one, now of the new version.
    pub fn rebase(&mut self, etag: ETag, size: u64) {
        let len = self.size();
        self.present.insert(self.kept_base_len.min(len)..len);
        self.base = SaveBase::OnServer { etag: Some(etag) };
        self.base_size = Some(size);
        self.kept_base_len = len;
        self.changed.clear();
        self.signature = SignatureSlot::None;
        self.resend_delta = false;
    }

    /// A copy by reference made the server's version `etag`, `size` long, this file's
    /// content: the buffer, empty before, becomes that version, every byte a hole of it, and
    /// nothing is left to save (a pending truncate or create is dropped).
    pub fn replace_with_copy(&mut self, etag: ETag, size: u64) -> io::Result<()> {
        debug_assert!(self.buffer.is_empty());
        self.facts.note_content_change();
        self.buffer.set_len(size)?;
        self.kept_base_len = size;
        self.present = RangeSet::default();
        self.changed = RangeSet::default();
        self.base = SaveBase::OnServer { etag: Some(etag) };
        self.base_size = Some(size);
        self.signature = SignatureSlot::None;
        self.resend_delta = false;
        self.refused_at = None;
        self.mark_saved();
        self.publish_size();
        Ok(())
    }

    /// A retried key was answered with a version, `size` long, that may be an earlier
    /// attempt's result, sent as `kind` (spec "Lost answer"). That attempt sent this buffer
    /// as it was then, and a byte not changed since the base was the base's byte then too,
    /// at an offset below the kept length then: so the answered version equals the base
    /// wherever the buffer did not change, and it becomes the base with `changed` and the
    /// kept length as they are. The buffer is unsaved: one more save sends the changes onto
    /// it (a delta after a delta), and a byte the earlier attempt already wrote is written
    /// again with the same offset and value.
    pub fn rebase_after_replay(&mut self, etag: ETag, size: u64, kind: SaveKind) {
        self.base = SaveBase::OnServer { etag: Some(etag) };
        self.base_size = Some(size);
        self.kept_base_len = self.kept_base_len.min(size);
        // A rewrite delta's follow-up is a full upload: its signature is of the old base, and
        // a range delta of a rewrite would send every byte without the expected hash.
        let rewrite = std::mem::replace(&mut self.signature, SignatureSlot::None);
        self.resend_delta = kind == SaveKind::Patch && matches!(rewrite, SignatureSlot::None);
        self.mark_dirty();
        self.written_since_upload = true;
    }

    /// A signature of the base is kept or being computed: the next save is a rewrite delta.
    pub fn has_signature(&self) -> bool {
        !matches!(self.signature, SignatureSlot::None)
    }

    /// The signature slot, for the rewrite code that fills, awaits and drops it.
    pub fn signature_slot(&mut self) -> &mut SignatureSlot {
        &mut self.signature
    }

    /// The save after a retried delta's answer sends the changes again as a delta.
    pub fn resends_delta(&self) -> bool {
        self.resend_delta
    }

    /// The ranges a save sends: those written since the base, and every byte at or past the
    /// kept length (written, or the zeros of a regrowth). Every other byte equals the base's
    /// byte at the same offset.
    pub fn changed_ranges(&self) -> RangeSet {
        let len = self.size();
        let mut changed = self.changed.clone();
        changed.insert(self.kept_base_len.min(len)..len);
        changed
    }

    /// An upload saved the buffer: nothing is left to save until the next change. The base
    /// moves with `rebase`.
    pub fn mark_saved(&mut self) {
        self.mark_clean();
        self.written_since_upload = false;
        self.save_at_release = false;
        self.exclusive_create = false;
    }

    /// Dirty only from a truncate or a plain create, with no upload in flight: a flush may
    /// leave its save to the last release (spec "When uploads happen").
    pub fn can_save_at_release(&self) -> bool {
        self.status == SaveStatus::Dirty && !self.written_since_upload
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

    /// Writes at a file offset; a write past the end leaves zeros between.
    pub fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.facts.note_content_change();
        self.buffer.write_at(offset, data)?;
        let written = offset..offset + data.len() as u64;
        self.present.insert(written.clone());
        self.changed.insert(written);
        self.mark_dirty();
        self.written_since_upload = true;
        self.save_at_release = false;
        self.publish_size();
        Ok(())
    }

    /// Cuts or extends the file to `len`. A cut lowers the length kept from the base: bytes
    /// past it read as zeros from now on, even once the file grows again.
    pub fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.facts.note_content_change();
        self.buffer.set_len(len)?;
        self.kept_base_len = self.kept_base_len.min(len);
        self.present.cut(len);
        self.changed.cut(len);
        self.mark_dirty();
        self.publish_size();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Seek, SeekFrom};

    use super::*;

    /// A rewrite's diff may read its map after the save awaiting it was dropped and the
    /// state's lock released: a cut or a write meanwhile must not reach the mapped file.
    #[test]
    fn a_change_while_the_buffer_is_mapped_leaves_the_map_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let mut buffer = WriteBuffer::new(dir.path()).unwrap();
        let before = vec![7u8; 3 * (1 << 20) + 5];
        buffer.write_at(0, &before).unwrap();
        let map = buffer.map().unwrap().expect("a buffer in a temp file maps");

        buffer.set_len(0).unwrap();
        buffer.write_at(0, b"new").unwrap();

        assert_eq!(&map[..], &before[..]);
        assert_eq!(buffer.read_all().unwrap(), Bytes::from_static(b"new"));
        drop(map);
        buffer.write_at(3, b"er").unwrap();
        assert_eq!(buffer.read_all().unwrap(), Bytes::from_static(b"newer"));
    }

    #[test]
    fn a_change_while_a_clone_is_mapped_keeps_the_content() {
        let dir = tempfile::tempdir().unwrap();
        let mut buffer = WriteBuffer::new(dir.path()).unwrap();
        buffer.write_at(0, b"hello world").unwrap();
        let map = buffer.try_clone().unwrap().map().unwrap().unwrap();

        buffer.write_at(0, b"HELLO").unwrap();

        assert_eq!(&map[..], b"hello world");
        assert_eq!(
            buffer.read_all().unwrap(),
            Bytes::from_static(b"HELLO world")
        );
    }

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

    /// One step of `the_buffer_matches_a_byte_vector_model`. `WriteAt` carries a length; its
    /// bytes come from `pattern`.
    #[derive(Debug, Clone, Copy)]
    enum Step {
        WriteAt(u64, usize),
        SetLen(u64),
        ReadAt(u64, u32),
    }

    fn pattern(len: usize, seed: usize) -> Vec<u8> {
        (0..len)
            .map(|i| u8::try_from((i + seed) % 251).unwrap())
            .collect()
    }

    #[test]
    fn the_buffer_matches_a_byte_vector_model() {
        const MIB: usize = COPY_CHUNK_BYTES;
        let cases: [(&str, &[Step]); 6] = [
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
        buffer.set_len(2).unwrap();
        assert_eq!(&buffer.read_all().unwrap()[..], b"HE");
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
        let (_, hash) = buffer.upload_body(None).await.unwrap();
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
            buffer.upload_body(None).await.unwrap();
            assert!(
                ran.load(Ordering::SeqCst),
                "the other task ran while the body was built"
            );
            busy.await.unwrap().unwrap();
        });
    }

    fn state(dir: &tempfile::TempDir) -> WriteState {
        WriteState::on_server(Ino(16), WriteBuffer::new(dir.path()).unwrap(), None, 0).unwrap()
    }

    const BASE_ETAG: &str = "\"n:1\"";

    /// A clean state of a `base_size`-byte file on the server, nothing fetched.
    fn lazy(dir: &tempfile::TempDir, base_size: u64) -> WriteState {
        let buffer = WriteBuffer::new(dir.path()).unwrap();
        WriteState::on_server(Ino(16), buffer, Some(ETag::from(BASE_ETAG)), base_size).unwrap()
    }

    fn pending() -> PendingUpload {
        PendingUpload {
            key: Uuid::new_v4(),
            sent_len: 0,
            kind: SaveKind::Put,
            with_manifest: false,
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
        state.mark_saved();
        state.truncate(1).unwrap();
        assert!(state.can_save_at_release());
        state.defer_save_to_release();
        state.mark_saved();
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
        state.mark_saved();
        state.rebase_after_replay(ETag::from("\"16:2\""), 0, SaveKind::Put);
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
    #[expect(
        clippy::single_range_in_vec_init,
        reason = "a list of one range is the expected holes, not a range of numbers"
    )]
    fn an_opened_file_is_one_hole_as_long_as_its_base() {
        let dir = tempfile::tempdir().unwrap();
        let state = lazy(&dir, 10);
        assert_eq!(state.facts().size(), 10);
        assert_eq!(state.holes_in(0..100), [0..10], "clipped at the end");
        assert_eq!(state.holes_in(4..6), [4..6]);
    }

    #[test]
    fn a_fill_writes_only_into_holes() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = lazy(&dir, 10);
        state.write_at(3, b"ab").unwrap();
        let changes = state.facts().changes();
        state.fill(0, b"0123456789").unwrap();
        assert_eq!(&state.buffer().read_all().unwrap()[..], b"012ab56789");
        assert!(state.holes_in(0..10).is_empty());
        assert_eq!(
            state.facts().changes(),
            changes,
            "a fill changes no content"
        );
    }

    #[test]
    #[expect(
        clippy::single_range_in_vec_init,
        reason = "a list of one range is the expected holes, not a range of numbers"
    )]
    fn a_cut_keeps_no_base_bytes_past_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = lazy(&dir, 10);
        state.truncate(4).unwrap();
        state.write_at(8, b"z").unwrap();
        assert_eq!(state.holes_in(0..9), [0..4], "past the cut: zeros, no hole");
        state.fill(0, b"0123456789").unwrap();
        assert_eq!(&state.buffer().read_all().unwrap()[..], b"0123\0\0\0\0z");
    }

    #[test]
    fn a_rebase_keeps_holes_below_the_kept_length_and_holds_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = lazy(&dir, 10);
        state.truncate(6).unwrap();
        state.write_at(8, b"zz").unwrap();
        state.write_at(1, b"a").unwrap();
        state.rebase("\"n:2\"".into(), 10);
        assert_eq!(state.base_etag(), Some(&ETag::from("\"n:2\"")));
        assert_eq!(state.base_size(), Some(10));
        assert_eq!(state.holes_in(0..10), [0..1, 2..6]);
        state.truncate(9).unwrap();
        assert_eq!(
            state.holes_in(0..10),
            [0..1, 2..6],
            "kept up to the new cut"
        );
    }

    #[test]
    fn a_truncated_open_keeps_nothing_of_its_base() {
        let dir = tempfile::tempdir().unwrap();
        let buffer = WriteBuffer::new(dir.path()).unwrap();
        let mut state =
            WriteState::truncated(Ino(16), buffer, Some(ETag::from(BASE_ETAG)), Some(10));
        state.truncate(5).unwrap();
        assert!(state.holes_in(0..5).is_empty());
        assert_eq!(
            state.base().condition(),
            WriteCondition::IfMatch(BASE_ETAG.into())
        );
    }

    #[test]
    fn a_plain_create_saves_if_absent_until_its_first_upload() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = WriteState::plain_create(Ino(16), WriteBuffer::new(dir.path()).unwrap());
        assert_eq!(state.base().condition(), WriteCondition::IfAbsent);
        state.mark_saved();
        state.rebase("\"n:2\"".into(), 0);
        assert_eq!(
            state.base().condition(),
            WriteCondition::IfMatch("\"n:2\"".into())
        );
        assert_eq!(
            SaveBase::OnServer { etag: None }.condition(),
            WriteCondition::None
        );
    }

    /// `cp` to a new path: the plain create's pending save is dropped, so its last release
    /// uploads nothing over the copy, and every byte is a hole of the copied version.
    #[test]
    fn a_copy_replaces_a_pending_create_with_the_copied_version() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = WriteState::plain_create(Ino(16), WriteBuffer::new(dir.path()).unwrap());
        let changes = state.facts().changes();
        state.replace_with_copy("\"n:1\"".into(), 10).unwrap();
        assert_eq!(state.status(), SaveStatus::Clean);
        assert!(!state.saves_at_release());
        assert_eq!(state.size(), 10);
        assert_eq!(state.facts().size(), 10);
        assert_eq!(state.holes_in(0..10), vec![0..10]);
        assert_eq!(
            state.base().condition(),
            WriteCondition::IfMatch("\"n:1\"".into())
        );
        assert_eq!(state.base_size(), Some(10));
        assert!(
            state.facts().changes() > changes,
            "a change for copies taken meanwhile"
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
