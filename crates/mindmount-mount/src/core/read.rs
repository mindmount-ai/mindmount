use std::io;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use mindmount_client::{ClientError, Fetched};
use mindmount_proto::ids::{ETag, NodeId, Version};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;

use crate::attr::{Fh, Ino, Kind, OpenMode, Opened, file_size};
use crate::buffer::{WriteState, off_runtime};
use crate::content::ContentKey;
use crate::errno::{Errno, Op, errno_for};

use super::file_table::ServedVersion;
use super::{
    CachedWhole, ChunkFailure, ChunkFetch, Handle, KernelCopy, MountCore, RecordOnFailure,
    VirtualNode,
};

const RECORD_WITHOUT_VERSION: &str = "the record names no node, version or ETag";

/// How many times `open` makes the small-or-large decision: on the record, then once more on
/// a fresh `stat` when the whole `GET` finds the file changed since that record. A file that
/// keeps changing fails with `ESTALE` rather than looping.
const WHOLE_OPEN_ATTEMPTS: usize = 2;

/// How a whole open ended.
enum WholeOpen {
    Opened(Opened),
    /// The server answered `412` to `If-Match`: the file is no longer the version (and size)
    /// the record describes.
    Changed,
}

#[derive(Clone)]
pub(crate) enum ReadSource {
    /// A small file, whole, from the content cache.
    Whole(Arc<std::fs::File>),
    /// A large file read by version-pinned ranges.
    Ranged(Arc<RangedFile>),
    /// A read-only handle on a file this mount is writing (Concurrency model rule 3).
    Buffer(Arc<tokio::sync::Mutex<WriteState>>),
}

pub(crate) struct RangedFile {
    pub node_id: NodeId,
    pub version: Version,
    pub etag: ETag,
    pub size: u64,
    /// Where the previous read ended: a read starting here is sequential.
    pub next_sequential: AtomicU64,
    /// Chunks below this index already had a read-ahead started: at most one per chunk, not
    /// one per kernel read (the kernel reads a chunk in several smaller pieces).
    pub read_ahead_below: AtomicU64,
}

impl MountCore {
    pub async fn open(&self, ino: Ino, mode: OpenMode) -> Result<Opened, Errno> {
        match VirtualNode::from_ino(ino) {
            Some(VirtualNode::StatusDir) => return Err(Errno::EISDIR),
            Some(file) => return self.open_virtual(file, mode),
            None => {}
        }
        self.use_folder_of(ino);
        if mode.write || mode.truncate {
            return self.open_for_write(ino, mode).await;
        }
        // Read your own writes: a pending create or a file open for writing in this mount
        // is read from its buffer, never from the (older or absent) server copy.
        if let Some(state) = self.write_state(ino) {
            let fh = self.insert_handle(Handle::Read {
                ino,
                source: ReadSource::Buffer(state),
                opened_at: self.inner.files.next_epoch(),
            });
            return Ok(Opened::fresh(fh));
        }
        let path = self.path_of(ino)?;
        for _ in 0..WHOLE_OPEN_ATTEMPTS {
            // A fresh record, else `stat`: it decides small vs large and pins ranged reads. A
            // stale one could pin a large file to a version that is already gone, making the
            // first read fail with a false `ESTALE`. (The kernel's own lookup or getattr right
            // before `open` usually leaves a fresh record, so this rarely costs a request.)
            let meta = self.existing_meta(&path).await?;
            match Kind::of(&meta) {
                Kind::Dir => return Err(Errno::EISDIR),
                Kind::Symlink => return Err(Errno::ELOOP),
                Kind::File => {}
            }
            let size = file_size(&meta);
            if size > self.inner.config.whole_file_max_bytes {
                return self.open_ranged(ino, &meta, size);
            }
            match self.open_whole(ino, &path, &meta).await? {
                WholeOpen::Opened(opened) => return Ok(opened),
                WholeOpen::Changed => {
                    // The record and the size the kernel got from it are wrong: decide again
                    // on a fresh `stat` (a file now large opens by ranges).
                    self.inner.meta.lock().invalidate(&path);
                    self.inner.notifier.inval_inode(ino);
                }
            }
        }
        Err(self.log_failure(Op::Read, &path, Errno::ESTALE, "changed during open"))
    }

    pub async fn read(&self, fh: Fh, offset: u64, size: u32) -> Result<Bytes, Errno> {
        let handle = self.handle(fh)?;
        if let Some(ino) = handle.ino() {
            self.use_folder_of(ino);
        }
        match handle {
            Handle::Virtual(bytes) => {
                let start =
                    usize::try_from(offset).map_or(bytes.len(), |start| start.min(bytes.len()));
                let end = (start + size as usize).min(bytes.len());
                Ok(bytes.slice(start..end))
            }
            Handle::Read {
                ino,
                source: ReadSource::Whole(file),
                ..
            } => read_at(&file, offset, size).map_err(|error| self.cache_read_failure(ino, &error)),
            Handle::Read {
                ino,
                source: ReadSource::Ranged(file),
                ..
            } => self.read_ranged(ino, &file, offset, size).await,
            Handle::Read {
                source: ReadSource::Buffer(state),
                ..
            } => self.read_from_buffer(state, true, offset, size).await,
            Handle::Write {
                state, readable, ..
            } => self.read_from_buffer(state, readable, offset, size).await,
        }
    }

    pub async fn release(&self, fh: Fh) {
        let handle = self.inner.handles.remove(fh);
        let ino = handle.as_ref().and_then(Handle::ino);
        if let Some(Handle::Write { ino, state, .. }) = handle {
            self.inner.released_writes.remember(fh, ino);
            self.release_write(ino, state).await;
        }
        // A kept error goes only to a handle opened before it: with the last one gone,
        // nothing can take it.
        if let Some(ino) = ino
            && !self.has_open_handle(ino)
        {
            self.inner.files.drop_kept_error(ino);
            self.forget_orphaned_file(ino);
        }
    }

    fn open_virtual(&self, file: VirtualNode, mode: OpenMode) -> Result<Opened, Errno> {
        if mode.write || mode.truncate {
            return Err(Errno::EROFS);
        }
        let text = self.render_virtual_file(file);
        let fh = self.insert_handle(Handle::Virtual(Bytes::from(text)));
        Ok(Opened {
            fh,
            keep_cache: false,
            direct_io: true,
        })
    }

    /// Spec "Content": a fresh record whose version is cached opens with no request;
    /// otherwise `GET` with `If-None-Match`. The record may be fresh yet older than the file
    /// (another writer saved since), so the `GET` sends `If-Match` with the record's ETag: a
    /// file that changed, possibly past `whole_file_max_bytes`, answers `412` (`Changed`)
    /// instead of a body of a size the decision never saw. A record without an ETag sends no
    /// `If-Match`.
    async fn open_whole(
        &self,
        ino: Ino,
        path: &FsPath,
        meta: &EntryMeta,
    ) -> Result<WholeOpen, Errno> {
        let recorded = ContentKey::whole_of(meta);
        if let (Some(key), Some(etag)) = (recorded, meta.etag.clone())
            && let Some(file) = self.inner.content.get(&key)
        {
            return Ok(WholeOpen::Opened(self.install_whole(ino, key, etag, file)?));
        }
        self.fetch_whole(
            ino,
            path,
            self.cached_whole(ino),
            recorded,
            meta.etag.as_ref(),
        )
        .await
    }

    /// `GET`s the file, conditional on `cached` when given and pinned to `if_match` (the
    /// record's ETag) when given. `recorded` is the version the metadata record describes:
    /// content of another version invalidates the record.
    async fn fetch_whole(
        &self,
        ino: Ino,
        path: &FsPath,
        cached: Option<CachedWhole>,
        recorded: Option<ContentKey>,
        if_match: Option<&ETag>,
    ) -> Result<WholeOpen, Errno> {
        let if_none_match = cached.as_ref().map(|cached| &cached.etag);
        let Some(fetched) = self.get_whole(path, if_none_match, if_match).await? else {
            return Ok(WholeOpen::Changed);
        };
        let (key, etag, file) = match fetched {
            Fetched::Content { bytes, etag } => {
                self.store_whole(ino, path, recorded, bytes, etag).await?
            }
            Fetched::NotModified => {
                let still_cached = cached.and_then(|CachedWhole { key, etag }| {
                    self.inner.content.get(&key).map(|file| (key, etag, file))
                });
                match still_cached {
                    Some(found) => found,
                    // Evicted between the check and the answer: fetch it plainly.
                    None => match self.get_whole(path, None, if_match).await? {
                        None => return Ok(WholeOpen::Changed),
                        Some(Fetched::Content { bytes, etag }) => {
                            self.store_whole(ino, path, recorded, bytes, etag).await?
                        }
                        Some(Fetched::NotModified) => {
                            return Err(self.log_failure(
                                Op::Read,
                                path,
                                Errno::EIO,
                                "not modified answer to an unconditional GET",
                            ));
                        }
                    },
                }
            }
        };
        Ok(WholeOpen::Opened(self.install_whole(ino, key, etag, file)?))
    }

    /// `None` when the file is no longer the version `if_match` names (`412`). Not logged:
    /// `open` decides again, and logs only when it gives up.
    async fn get_whole(
        &self,
        path: &FsPath,
        if_none_match: Option<&ETag>,
        if_match: Option<&ETag>,
    ) -> Result<Option<Fetched>, Errno> {
        match self
            .inner
            .remote
            .get_if_changed(path, if_none_match, if_match)
            .await
        {
            Ok(fetched) => Ok(Some(fetched)),
            Err(ClientError::Api { status: 412, .. }) => Ok(None),
            Err(error) => {
                Err(self.remote_failure(Op::Fetch, path, &error, RecordOnFailure::DropIfNotFound))
            }
        }
    }

    async fn store_whole(
        &self,
        ino: Ino,
        path: &FsPath,
        recorded: Option<ContentKey>,
        bytes: Bytes,
        etag: ETag,
    ) -> Result<(ContentKey, ETag, std::fs::File), Errno> {
        let (node, version) = etag.current_version().ok_or_else(|| {
            self.log_failure(
                Op::Read,
                path,
                Errno::EIO,
                &format!("unreadable ETag {etag}"),
            )
        })?;
        let key = ContentKey::whole(node, version);
        if Some(key) != recorded {
            // The record, and the size the kernel got from it, describe another version:
            // re-stat on the next getattr, so the new bytes are never cut to the old size.
            self.inner.meta.lock().invalidate(path);
            self.inner.notifier.inval_inode(ino);
        }
        let core = self.clone();
        let file = off_runtime(move || core.inner.content.insert(key, &bytes))
            .await
            .map_err(|error| self.log_failure(Op::Read, path, Errno::EIO, &error.to_string()))?;
        Ok((key, etag, file))
    }

    fn cached_whole(&self, ino: Ino) -> Option<CachedWhole> {
        self.inner
            .files
            .cached(ino)
            .filter(|cached| self.inner.content.contains(&cached.key))
    }

    /// The cached copy is the whole version: its length is the version's size.
    fn install_whole(
        &self,
        ino: Ino,
        key: ContentKey,
        etag: ETag,
        file: std::fs::File,
    ) -> Result<Opened, Errno> {
        let size = file
            .metadata()
            .map_err(|error| self.cache_read_failure(ino, &error))?
            .len();
        let served = ServedVersion {
            etag: etag.clone(),
            size,
        };
        let keep_cache = self.keep_kernel_cache_for(ino, key, served);
        self.inner.files.set_cached(ino, key, etag);
        let fh = self.insert_handle(Handle::Read {
            ino,
            source: ReadSource::Whole(Arc::new(file)),
            opened_at: self.inner.files.next_epoch(),
        });
        Ok(Opened::new(fh, keep_cache))
    }

    /// Records the version served to the program (the base of a later save) and decides
    /// whether the kernel's copy is still that version. A different version drops the
    /// kernel's attributes (so the size is re-read) and, by not keeping the cache, its pages.
    pub(crate) fn keep_kernel_cache_for(
        &self,
        ino: Ino,
        key: ContentKey,
        served: ServedVersion,
    ) -> bool {
        match self.inner.files.note_served(ino, key, served) {
            KernelCopy::Current => true,
            KernelCopy::Outdated => {
                self.inner.notifier.inval_inode(ino);
                false
            }
            KernelCopy::Unknown => false,
        }
    }

    /// Spec "Large files": nothing is fetched on open; the handle is pinned to the version
    /// in the record, and every range sends `If-Match` with its ETag.
    fn open_ranged(&self, ino: Ino, meta: &EntryMeta, size: u64) -> Result<Opened, Errno> {
        let (Some(node_id), Some(version), Some(etag)) =
            (meta.node_id, meta.version, meta.etag.clone())
        else {
            return Err(self.log_failure(Op::Read, &meta.path, Errno::EIO, RECORD_WITHOUT_VERSION));
        };
        let served = ServedVersion {
            etag: etag.clone(),
            size,
        };
        let keep_cache =
            self.keep_kernel_cache_for(ino, ContentKey::whole(node_id, version), served);
        let file = RangedFile {
            node_id,
            version,
            etag,
            size,
            next_sequential: AtomicU64::new(0),
            read_ahead_below: AtomicU64::new(0),
        };
        let fh = self.insert_handle(Handle::Read {
            ino,
            source: ReadSource::Ranged(Arc::new(file)),
            opened_at: self.inner.files.next_epoch(),
        });
        Ok(Opened::new(fh, keep_cache))
    }

    /// Reads a large file's range chunk by chunk, each chunk pinned to the version opened. A
    /// read that starts where the previous one ended is sequential and starts read-ahead past
    /// its last chunk.
    async fn read_ranged(
        &self,
        ino: Ino,
        file: &Arc<RangedFile>,
        offset: u64,
        size: u32,
    ) -> Result<Bytes, Errno> {
        let end = offset.saturating_add(u64::from(size)).min(file.size);
        if offset >= end {
            return Ok(Bytes::new());
        }
        let chunk_bytes = self.inner.config.range_chunk_bytes;
        let (first, last) = (offset / chunk_bytes, (end - 1) / chunk_bytes);
        let mut pieces = Vec::with_capacity(usize::try_from(last - first + 1).unwrap_or(0));
        for index in first..=last {
            let chunk_start = index * chunk_bytes;
            let from = offset.max(chunk_start) - chunk_start;
            let to = end.min(chunk_start + chunk_bytes) - chunk_start;
            let piece = self.chunk_piece(ino, file, index, from, to).await;
            pieces.push(piece.map_err(|failure| self.log_read_failure(ino, failure))?);
        }
        let out = match <[Bytes; 1]>::try_from(pieces) {
            // The usual kernel read lies inside one chunk: no copy.
            Ok([piece]) => piece,
            Err(pieces) => pieces.concat().into(),
        };
        let sequential = offset > 0 && file.next_sequential.load(Ordering::Relaxed) == offset;
        file.next_sequential.store(end, Ordering::Relaxed);
        if sequential {
            self.start_read_ahead(ino, file, last + 1);
        }
        Ok(out)
    }

    /// Only reads the program made are logged; joined readers of one failed fetch repeat
    /// the same line, which the error log drops.
    fn log_read_failure(&self, ino: Ino, failure: ChunkFailure) -> Errno {
        let path = self.path_for_log(ino);
        self.log_failure(Op::Read, &path, failure.errno, &failure.detail)
    }

    /// A cached whole copy this mount cannot read back (its own disk): `EIO`, logged with the
    /// cause.
    fn cache_read_failure(&self, ino: Ino, error: &io::Error) -> Errno {
        let path = self.path_for_log(ino);
        let detail = format!("the cached copy could not be read: {error}");
        self.log_failure(Op::Read, &path, Errno::EIO, &detail)
    }

    /// Bytes `from..to` of one chunk: only those bytes from a cached chunk, else a slice of
    /// the fetched chunk (no copy).
    #[expect(
        clippy::cast_possible_truncation,
        reason = "`to - from` is at most one chunk, and the config caps `range_chunk_bytes` at \
                  `MAX_RANGE_CHUNK_BYTES` (64 MiB)"
    )]
    async fn chunk_piece(
        &self,
        ino: Ino,
        file: &RangedFile,
        index: u64,
        from: u64,
        to: u64,
    ) -> Result<Bytes, ChunkFailure> {
        let key = ContentKey::chunk(file.node_id, file.version, index);
        if let Some(cached) = self.inner.content.get(&key) {
            return read_at(&cached, from, (to - from) as u32).map_err(unreadable_cached_chunk);
        }
        let chunk = self.fetch_chunk(ino, file, index).await?;
        let len = chunk.len();
        let clamp = |at: u64| usize::try_from(at).map_or(len, |at| at.min(len));
        Ok(chunk.slice(clamp(from)..clamp(to)))
    }

    /// Keeps `read_ahead_chunks` chunks from `next` on fetched or being fetched, starting only
    /// those that never had a read-ahead (at most one per chunk).
    fn start_read_ahead(&self, ino: Ino, file: &Arc<RangedFile>, next: u64) {
        let chunk_bytes = self.inner.config.range_chunk_bytes;
        let window = self.inner.config.read_ahead_chunks as u64;
        let window_end = (next + window).min(file.size.div_ceil(chunk_bytes));
        let started_below = file
            .read_ahead_below
            .fetch_max(window_end, Ordering::Relaxed);
        for index in started_below.max(next)..window_end {
            let (core, file) = (self.clone(), file.clone());
            tokio::spawn(async move {
                core.read_ahead(ino, &file, index).await;
            });
        }
    }

    /// Fetches a chunk the reader will probably want next, unless it is cached already.
    async fn read_ahead(&self, ino: Ino, file: &RangedFile, index: u64) {
        let key = ContentKey::chunk(file.node_id, file.version, index);
        if !self.inner.content.contains(&key) {
            let _ = self.fetch_chunk(ino, file, index).await;
        }
    }

    /// One chunk of the pinned version: from the cache, else a ranged `GET` with `If-Match`.
    /// Concurrent reads of the same chunk (the kernel's pieces in flight, a read-ahead) join
    /// one request: the first caller sends it, the rest wait for its result. A foreground
    /// read joined to a read-ahead that fails fails too.
    pub(crate) async fn fetch_chunk(
        &self,
        ino: Ino,
        file: &RangedFile,
        index: u64,
    ) -> Result<Bytes, ChunkFailure> {
        let key = ContentKey::chunk(file.node_id, file.version, index);
        let fetch = self.inner.chunk_fetches.join(key);
        let _forget = ForgetChunkFetch {
            core: self,
            key,
            fetch: &fetch,
        };
        fetch
            .get_or_init(|| async {
                // A fetch that settled between the caller's cache check and joining left
                // the chunk cached.
                match self.cached_chunk(&key) {
                    Some(cached) => cached,
                    None => self.download_chunk(ino, file, index, &fetch).await,
                }
            })
            .await
            .clone()
    }

    /// Stores a downloaded chunk off the reader's path (a temp file, a 1 MiB write and a
    /// rename). Its fetch stays joinable until the chunk is cached, so a read in between
    /// joins it instead of downloading the chunk again.
    fn cache_chunk_in_background(&self, key: ContentKey, bytes: Bytes, fetch: Arc<ChunkFetch>) {
        let core = self.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(error) = core.inner.content.insert(key, &bytes) {
                // Only the next read of this chunk pays: it fetches the chunk again.
                tracing::debug!(%error, ?key, "caching a range chunk failed");
            }
            core.inner.chunk_fetches.finish(&key, &fetch);
        });
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "the config caps `range_chunk_bytes` at `MAX_RANGE_CHUNK_BYTES` (64 MiB)"
    )]
    fn cached_chunk(&self, key: &ContentKey) -> Option<Result<Bytes, ChunkFailure>> {
        let chunk_bytes = self.inner.config.range_chunk_bytes;
        let cached = self.inner.content.get(key)?;
        Some(read_at(&cached, 0, chunk_bytes as u32).map_err(unreadable_cached_chunk))
    }

    /// A ranged `GET` with `If-Match`. A `412` means another writer saved a new version since
    /// open: `ESTALE`. Not logged here: only the foreground read that fails logs it.
    async fn download_chunk(
        &self,
        ino: Ino,
        file: &RangedFile,
        index: u64,
        fetch: &Arc<ChunkFetch>,
    ) -> Result<Bytes, ChunkFailure> {
        let chunk_bytes = self.inner.config.range_chunk_bytes;
        let path = self.path_of(ino).map_err(|errno| ChunkFailure {
            errno,
            detail: "the file is gone".to_owned(),
        })?;
        let start = index * chunk_bytes;
        let end = (start + chunk_bytes).min(file.size);
        match self
            .inner
            .remote
            .read_range(&path, start..end, &file.etag)
            .await
        {
            Ok(bytes) => {
                let key = ContentKey::chunk(file.node_id, file.version, index);
                self.cache_chunk_in_background(key, bytes.clone(), fetch.clone());
                Ok(bytes)
            }
            Err(error) => {
                let errno = errno_for(&error, Op::Read);
                let detail = if errno == Errno::ESTALE {
                    self.inner.meta.lock().invalidate(&path);
                    format!("changed since open (opened at {})", file.etag)
                } else {
                    error.to_string()
                };
                Err(ChunkFailure { errno, detail })
            }
        }
    }
}

/// Removes a chunk's fetch from `chunk_fetches` once it failed or its chunk is cached (a
/// downloaded chunk is removed by its background insert), or once no reader waits for it
/// any more (every reader cancelled), so the entry never outlives its readers.
struct ForgetChunkFetch<'a> {
    core: &'a MountCore,
    key: ContentKey,
    fetch: &'a Arc<ChunkFetch>,
}

impl Drop for ForgetChunkFetch<'_> {
    fn drop(&mut self) {
        let settled = match self.fetch.get() {
            Some(Ok(_)) => self.core.inner.content.contains(&self.key),
            Some(Err(_)) => true,
            None => false,
        };
        self.core
            .inner
            .chunk_fetches
            .leave(&self.key, self.fetch, settled);
    }
}

fn unreadable_cached_chunk(error: io::Error) -> ChunkFailure {
    ChunkFailure {
        errno: Errno::EIO,
        detail: format!("the cached chunk could not be read: {error}"),
    }
}

/// Up to `size` bytes at `offset`, fewer at the end of the file. An interrupted read is
/// retried; any other error is returned for the caller to log.
pub(crate) fn read_at(file: &std::fs::File, offset: u64, size: u32) -> io::Result<Bytes> {
    let mut buffer = vec![0u8; size as usize];
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read_at(&mut buffer[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    buffer.truncate(filled);
    Ok(Bytes::from(buffer))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file this mount cannot read back reports the system's own error, for the log.
    #[test]
    fn read_at_keeps_the_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let write_only = std::fs::File::create(dir.path().join("f")).unwrap();
        let error = read_at(&write_only, 0, 4).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EBADF));
    }
}
