//! Rewrites (large-file writes spec, "A rewrite's signature" and "Saving"): `O_TRUNC`, or a
//! cut to 0, of a file over the inline limit whose base is wholly in the content cache starts
//! the base's signature on the blocking pool. The save diffs the buffer against it and sends
//! the delta with the expected content hash; the mount never downloads a base to diff it.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::ops::Deref;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use fast_rsync::{DiffError, Signature};
use mindmount_client::reqwest;
use mindmount_proto::content_hash::{ContentHash, ContentHasher};
use mindmount_proto::ids::{NodeId, Version};
use mindmount_proto::path::FsPath;

use crate::buffer::{SignatureSlot, SignatureTask, WriteBuffer, WriteState, off_runtime};
use crate::content::ContentKey;
use crate::core::MountCore;
use crate::errno::Errno;
use crate::signature::{SignatureBuilder, block_size_for};

#[cfg(any(test, feature = "test-seams"))]
pub use seam::SignatureHold;

/// Cached base files and delta files are read this much at a time (Concurrency model rule 6).
const PIECE_BYTES: usize = 1 << 20;

/// A rewrite's delta, written to an unnamed temp file in the buffers folder.
pub(super) struct RewriteDelta {
    pub file: File,
    pub encoded_len: u64,
    /// The content hash of the file the delta builds: the buffer's.
    pub hash: ContentHash,
}

/// What a rewrite's save sends.
pub(super) enum Rewrite {
    Delta(RewriteDelta),
    /// The delta reached half the file: a full upload, whose content hash the diff's pass
    /// computed already.
    HalfTheFile {
        hash: ContentHash,
    },
    /// The signature was cancelled (a chunk evicted): a full upload.
    NoSignature,
}

/// A base version whose bytes are all in the content cache, to sign.
#[derive(Debug, Clone, Copy)]
struct CachedBase {
    node_id: NodeId,
    version: Version,
    size: u64,
    chunk_bytes: u64,
}

impl CachedBase {
    fn whole_key(&self) -> ContentKey {
        ContentKey::whole(self.node_id, self.version)
    }

    fn chunk_keys(&self) -> impl Iterator<Item = (u64, ContentKey)> + '_ {
        (0..self.size.div_ceil(self.chunk_bytes))
            .map(|index| (index, ContentKey::chunk(self.node_id, self.version, index)))
    }

    /// Chunk `index`'s length: the last one may be short.
    fn chunk_len(&self, index: u64) -> u64 {
        let start = index * self.chunk_bytes;
        self.chunk_bytes.min(self.size - start)
    }
}

impl MountCore {
    /// Starts the signature of the state's base, for a rewrite (`O_TRUNC` or a cut to 0),
    /// when the base is over the inline limit and every byte of it is in the content cache:
    /// the whole version, or every range chunk. Otherwise the rewrite is a full upload. A
    /// signature already kept or being computed is of the same base, and stays.
    pub(super) fn start_signature(&self, state: &mut WriteState) {
        if state.has_signature() {
            return;
        }
        let Some(base) = self.cached_base(state) else {
            return;
        };
        let core = self.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelled = cancel.clone();
        #[cfg(any(test, feature = "test-seams"))]
        let hold = self.inner.signature_hold.lock().unwrap().take();
        let handle = tokio::task::spawn_blocking(move || {
            core.sign_cached_base(base, &cancelled, |_index| {
                #[cfg(any(test, feature = "test-seams"))]
                if let Some(hold) = &hold {
                    hold.pass(_index);
                }
            })
        });
        *state.signature_slot() = SignatureSlot::Computing(SignatureTask::new(handle, cancel));
    }

    /// The state's base, if it is over the inline limit and wholly cached now.
    fn cached_base(&self, state: &WriteState) -> Option<CachedBase> {
        let (node_id, version) = state.base_etag()?.current_version()?;
        let size = state.base_size()?;
        if size <= self.inner.group_commit.inline_limit() {
            return None;
        }
        let base = CachedBase {
            node_id,
            version,
            size,
            chunk_bytes: self.inner.config.range_chunk_bytes,
        };
        let content = &self.inner.content;
        let cached = content.contains(&base.whole_key())
            || base.chunk_keys().all(|(_, key)| content.contains(&key));
        cached.then_some(base)
    }

    /// Signs the cached base in order, on the blocking pool: the whole version, else its
    /// chunks one by one. A chunk evicted before it is opened (or of another length) cancels
    /// the signature: `None`, as does `cancelled` (checked once per piece), set once nobody
    /// needs the signature. `before_chunk` runs before each chunk is opened (a test seam's
    /// hook). Opening a cached file counts as a read of it for the cache's recency.
    fn sign_cached_base(
        &self,
        base: CachedBase,
        cancelled: &AtomicBool,
        before_chunk: impl Fn(u64),
    ) -> Option<Signature> {
        let content = &self.inner.content;
        let mut builder = SignatureBuilder::new(block_size_for(base.size));
        if let Some(file) = content.get(&base.whole_key()) {
            push_file(&mut builder, &file, base.size, cancelled).ok()?;
            return Some(builder.finish());
        }
        for (index, key) in base.chunk_keys() {
            before_chunk(index);
            let Some(file) = content.get(&key) else {
                tracing::debug!(
                    ?key,
                    "a base chunk was evicted: the rewrite is a full upload"
                );
                return None;
            };
            if let Err(error) = push_file(&mut builder, &file, base.chunk_len(index), cancelled) {
                tracing::debug!(%error, ?key, "a base chunk could not be signed");
                return None;
            }
        }
        Some(builder.finish())
    }

    /// The rewrite delta of the buffer against its base's signature, written to an unnamed
    /// temp file, with the buffer's content hash; it waits for a signature still being
    /// computed. A full upload when the signature was cancelled, or when the delta reaches
    /// half the file, except on a retry of a pending `PATCH` (spec "Lost answer"); in the
    /// second case with the content hash, so the upload does not hash the buffer again. The
    /// caller holds the state's lock until the request is answered.
    pub(super) async fn rewrite_delta(
        &self,
        state: &mut WriteState,
        path: &FsPath,
    ) -> Result<Rewrite, Errno> {
        let Some(signature) = take_signature(state).await else {
            return Ok(Rewrite::NoSignature);
        };
        let len = state.size();
        let refuse_from = state.pending().is_none().then_some(len);
        let buffer = state
            .buffer()
            .try_clone()
            .map_err(|error| self.buffer_failure(path, &error))?;
        let dir = self.buffers_dir();
        let (signature, delta) = off_runtime(move || {
            let delta = diff_buffer(&buffer, &signature, &dir, refuse_from)?;
            Ok((signature, delta))
        })
        .await
        .map_err(|error| self.buffer_failure(path, &error))?;
        *state.signature_slot() = SignatureSlot::Ready(signature);
        Ok(delta)
    }
}

/// The signature, waiting for it if it is being computed. A cancelled one leaves the slot
/// empty: every later save of this base is a full upload. So does a task that panicked: it is
/// logged, and the save goes on as a full upload instead of failing under the state's lock.
async fn take_signature(state: &mut WriteState) -> Option<Signature> {
    match std::mem::replace(state.signature_slot(), SignatureSlot::None) {
        SignatureSlot::None => None,
        SignatureSlot::Ready(signature) => Some(signature),
        SignatureSlot::Computing(task) => match task.finish().await {
            Ok(signature) => signature,
            Err(error) => {
                tracing::error!(%error, "a rewrite's signature task failed: the save is a full upload");
                None
            }
        },
    }
}

/// Pushes the `len` bytes of a cached file into `builder`, by position. A file of another
/// length is not the cached content its key names.
fn push_file(
    builder: &mut SignatureBuilder,
    file: &File,
    len: u64,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    if file.metadata()?.len() != len {
        return Err(io::Error::other(
            "a cached file has another length than its key's",
        ));
    }
    let mut piece = vec![0u8; PIECE_BYTES];
    let mut offset = 0;
    while offset < len {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "the signature is no longer needed",
            ));
        }
        let want = usize::try_from(len - offset).map_or(PIECE_BYTES, |left| left.min(PIECE_BYTES));
        file.read_exact_at(&mut piece[..want], offset)?;
        builder.push(&piece[..want]);
        offset += want as u64;
    }
    Ok(())
}

/// Hashes the mapped buffer and diffs it against `signature` into an unnamed temp file in
/// `dir`. With `refuse_from` (the file's length), a delta that reaches half of it is given up,
/// and the hash goes to the full upload that replaces it.
fn diff_buffer(
    buffer: &WriteBuffer,
    signature: &Signature,
    dir: &Path,
    refuse_from: Option<u64>,
) -> io::Result<Rewrite> {
    let content = BufferBytes::of(buffer)?;
    let mut hasher = ContentHasher::new();
    hasher.update(&content);
    let hash = hasher.finish().0;
    std::fs::create_dir_all(dir)?;
    let mut out = HalfFileWriter {
        inner: BufWriter::new(tempfile::tempfile_in(dir)?),
        written: 0,
        refuse_from,
        refused: false,
    };
    match fast_rsync::diff(&signature.index(), &content, &mut out) {
        Ok(()) => {}
        Err(_) if out.refused => return Ok(Rewrite::HalfTheFile { hash }),
        Err(DiffError::Io(error)) => return Err(error),
        Err(error) => return Err(io::Error::other(error.to_string())),
    }
    let encoded_len = out.written;
    let file = out
        .inner
        .into_inner()
        .map_err(io::IntoInnerError::into_error)?;
    Ok(Rewrite::Delta(RewriteDelta {
        file,
        encoded_len,
        hash,
    }))
}

/// The buffer's bytes as one slice: its temp file mapped read-only (the page cache holds
/// it, not the heap), or the bytes a buffer holds in memory.
enum BufferBytes {
    Mapped(memmap2::Mmap),
    Memory(Bytes),
}

impl BufferBytes {
    fn of(buffer: &WriteBuffer) -> io::Result<Self> {
        let Some(file) = buffer.file().filter(|_| !buffer.is_empty()) else {
            return Ok(Self::Memory(buffer.read_all()?));
        };
        let len = usize::try_from(buffer.len()).map_err(io::Error::other)?;
        // SAFETY: a mapping is undefined behaviour if the file changes under it. The map lives
        // only inside `diff_buffer`, which runs while `rewrite_delta`'s caller holds the write
        // state's lock, so no handle of this mount writes the buffer while it is mapped; and
        // the buffer is an unnamed temp file in this mount's own folder, which no other
        // process can open, so only this mount ever writes it.
        let map = unsafe { memmap2::MmapOptions::new().len(len).map(file)? };
        Ok(Self::Mapped(map))
    }
}

impl Deref for BufferBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Mapped(map) => map,
            Self::Memory(bytes) => bytes,
        }
    }
}

/// A delta writer that refuses a delta reaching half the file (`refuse_from`, the file's
/// length): such a save is a full upload (spec "Saving").
struct HalfFileWriter {
    inner: BufWriter<File>,
    written: u64,
    refuse_from: Option<u64>,
    refused: bool,
}

impl Write for HalfFileWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let total = self.written + bytes.len() as u64;
        if self
            .refuse_from
            .is_some_and(|len| total.saturating_mul(2) >= len)
        {
            self.refused = true;
            return Err(io::Error::other("the delta reached half the file"));
        }
        let written = self.inner.write(bytes)?;
        self.written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// The delta file as a body stream, read by position on the blocking pool a piece at a time.
pub(super) fn delta_body(delta: &RewriteDelta) -> io::Result<reqwest::Body> {
    let file = delta.file.try_clone()?;
    let len = delta.encoded_len;
    let stream = futures::stream::try_unfold((file, 0u64), move |(file, offset)| async move {
        if offset >= len {
            return Ok::<_, io::Error>(None);
        }
        let (file, piece) = off_runtime(move || {
            let want =
                usize::try_from(len - offset).map_or(PIECE_BYTES, |left| left.min(PIECE_BYTES));
            let mut piece = vec![0u8; want];
            file.read_exact_at(&mut piece, offset)?;
            Ok((file, Bytes::from(piece)))
        })
        .await?;
        let next = offset + piece.len() as u64;
        Ok(Some((piece, (file, next))))
    });
    Ok(reqwest::Body::wrap_stream(stream))
}

#[cfg(any(test, feature = "test-seams"))]
mod seam {
    use std::sync::{Arc, Condvar, Mutex};

    /// Test seam: pauses the next signature task before it opens chunk `chunk` of its base,
    /// until released, so a test can evict that chunk meanwhile.
    pub struct SignatureHold {
        chunk: u64,
        released: Mutex<bool>,
        wake: Condvar,
        entered: tokio::sync::Notify,
    }

    impl SignatureHold {
        pub(crate) fn new(chunk: u64) -> Arc<Self> {
            Arc::new(Self {
                chunk,
                released: Mutex::new(false),
                wake: Condvar::new(),
                entered: tokio::sync::Notify::new(),
            })
        }

        /// Returns once a signature task waits at the hold.
        pub async fn entered(&self) {
            self.entered.notified().await;
        }

        pub fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.wake.notify_all();
        }

        /// Blocks the signature task (on the blocking pool) at chunk `index` until released.
        pub(super) fn pass(&self, index: u64) {
            if index != self.chunk {
                return;
            }
            self.entered.notify_one();
            let released = self.released.lock().unwrap();
            let _released = self
                .wake
                .wait_while(released, |released| !*released)
                .unwrap();
        }
    }
}
