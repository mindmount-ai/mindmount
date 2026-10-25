use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_fs_client::Fetched;
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, parse_etag};
use bytes::Bytes;
use uuid::Uuid;

use crate::attr::{ERRORS_FILE_INO, Ino, Kind, OpenMode, Opened, STATUS_DIR_INO, STATUS_FILE_INO};
use crate::buffer::WriteState;
use crate::content::ContentKey;
use crate::errno::{Errno, Op, errno_for, is_not_found};

use super::{ChunkFailure, ChunkFetch, Handle, MountCore};

pub(crate) enum ReadSource {
    /// A small file, whole, from the content cache.
    Whole(Arc<std::fs::File>),
    /// A large file read by version-pinned ranges.
    Ranged(Arc<RangedFile>),
    /// A read-only handle on a file this mount is writing (Concurrency model rule 3).
    Buffer(Arc<tokio::sync::Mutex<WriteState>>),
}

pub(crate) struct RangedFile {
    pub node_id: Uuid,
    pub version: i64,
    pub etag: String,
    pub size: u64,
    /// Where the previous read ended: a read starting here is sequential.
    pub next_sequential: AtomicU64,
    /// Chunks below this index already had a read-ahead started: at most one per chunk, not
    /// one per kernel read (the kernel reads a chunk in several smaller pieces).
    pub read_ahead_below: AtomicU64,
}

impl MountCore {
    pub async fn open(&self, ino: Ino, mode: OpenMode) -> Result<Opened, Errno> {
        match ino {
            STATUS_DIR_INO => return Err(Errno::EISDIR),
            ERRORS_FILE_INO | STATUS_FILE_INO => return self.open_virtual(ino, mode),
            _ => {}
        }
        if mode.write || mode.truncate {
            return self.open_for_write(ino, mode).await;
        }
        // Read your own writes: a pending create or a file open for writing in this mount
        // is read from its buffer, never from the (older or absent) server copy.
        if let Some(state) = self.write_state(ino) {
            let fh = self.new_fh();
            self.inner.handles.lock().unwrap().insert(
                fh,
                Handle::Read {
                    ino,
                    source: ReadSource::Buffer(state),
                },
            );
            return Ok(Opened {
                fh,
                keep_cache: false,
                direct_io: false,
            });
        }
        let path = self.path_of(ino)?;
        let meta = self.meta_for_open(&path).await?;
        match Kind::of(&meta) {
            Kind::Dir => return Err(Errno::EISDIR),
            Kind::Symlink => return Err(Errno::ELOOP),
            Kind::File => {}
        }
        let size = meta.size_bytes.unwrap_or(0).max(0) as u64;
        if size > self.inner.config.whole_file_max_bytes {
            return self.open_ranged(ino, &meta, size);
        }
        self.open_whole(ino, &path, &meta).await
    }

    pub async fn read(&self, fh: u64, offset: u64, size: u32) -> Result<Bytes, Errno> {
        // Clone the handle's source out of the table: no std mutex is held across an await.
        enum Source {
            Whole(Arc<std::fs::File>),
            Ranged(Ino, Arc<RangedFile>),
            Buffer(Arc<tokio::sync::Mutex<WriteState>>, bool),
        }
        let source = {
            let handles = self.inner.handles.lock().unwrap();
            match handles.get(&fh).ok_or(Errno::EBADF)? {
                Handle::Virtual(bytes) => {
                    let start = (offset as usize).min(bytes.len());
                    let end = (start + size as usize).min(bytes.len());
                    return Ok(bytes.slice(start..end));
                }
                Handle::Read {
                    source: ReadSource::Whole(file),
                    ..
                } => Source::Whole(file.clone()),
                Handle::Read {
                    ino,
                    source: ReadSource::Ranged(file),
                } => Source::Ranged(*ino, file.clone()),
                Handle::Read {
                    source: ReadSource::Buffer(state),
                    ..
                } => Source::Buffer(state.clone(), true),
                Handle::Write {
                    state, readable, ..
                } => Source::Buffer(state.clone(), *readable),
            }
        };
        match source {
            Source::Whole(file) => read_at(&file, offset, size),
            Source::Ranged(ino, file) => self.read_ranged(ino, &file, offset, size).await,
            Source::Buffer(state, readable) => {
                self.read_from_buffer(state, readable, offset, size).await
            }
        }
    }

    pub async fn release(&self, fh: u64) {
        let handle = self.inner.handles.lock().unwrap().remove(&fh);
        if let Some(Handle::Write { ino, state, .. }) = handle {
            self.remember_released_write(fh, ino);
            self.release_write(ino, state).await;
        }
    }

    fn open_virtual(&self, ino: Ino, mode: OpenMode) -> Result<Opened, Errno> {
        if mode.write || mode.truncate {
            return Err(Errno::EROFS);
        }
        let text = if ino == ERRORS_FILE_INO {
            self.inner.errors.render()
        } else {
            self.render_status()
        };
        let fh = self.new_fh();
        self.inner
            .handles
            .lock()
            .unwrap()
            .insert(fh, Handle::Virtual(Bytes::from(text)));
        Ok(Opened {
            fh,
            keep_cache: false,
            direct_io: true,
        })
    }

    /// The record that decides small vs large and pins ranged reads: fresh, else `stat`.
    /// A stale record could pin a large file to a version that is already gone, making the
    /// first read fail with a false `ESTALE`. (The kernel's own lookup or getattr right
    /// before `open` usually leaves a fresh record, so this rarely costs a request.)
    async fn meta_for_open(&self, path: &FsPath) -> Result<EntryMeta, Errno> {
        self.fetch_meta(path).await?.ok_or(Errno::ENOENT)
    }

    /// Spec "Content": a fresh record whose version is cached opens with no request;
    /// otherwise `GET` with `If-None-Match`. `meta` is always fresh here (`meta_for_open`),
    /// so a file that grew past `whole_file_max_bytes` never reaches this whole-body `GET`.
    async fn open_whole(&self, ino: Ino, path: &FsPath, meta: &EntryMeta) -> Result<Opened, Errno> {
        let recorded = meta
            .node_id
            .zip(meta.version)
            .map(|(node, version)| ContentKey::whole(node, version));
        if let (Some(key), Some(etag)) = (recorded, meta.etag.clone())
            && let Some(file) = self.inner.content.get(&key)
        {
            return Ok(self.install_whole(ino, key, etag, file));
        }
        self.fetch_whole(ino, path, self.cached_whole(ino), recorded)
            .await
    }

    /// `GET`s the file, conditional on `cached` when given. `recorded` is the version the
    /// metadata record describes: content of another version invalidates the record.
    async fn fetch_whole(
        &self,
        ino: Ino,
        path: &FsPath,
        cached: Option<(ContentKey, String)>,
        recorded: Option<ContentKey>,
    ) -> Result<Opened, Errno> {
        let if_none_match = cached.as_ref().map(|(_, etag)| etag.as_str());
        let (key, etag, file) = match self.get_whole(path, if_none_match).await? {
            Fetched::Content { bytes, etag } => {
                self.store_whole(ino, path, recorded, &bytes, etag)?
            }
            Fetched::NotModified => {
                let still_cached = cached.and_then(|(key, etag)| {
                    self.inner.content.get(&key).map(|file| (key, etag, file))
                });
                match still_cached {
                    Some(found) => found,
                    // Evicted between the check and the answer: fetch it plainly.
                    None => match self.get_whole(path, None).await? {
                        Fetched::Content { bytes, etag } => {
                            self.store_whole(ino, path, recorded, &bytes, etag)?
                        }
                        Fetched::NotModified => {
                            return Err(self.log_failure(
                                "read",
                                path,
                                Errno::EIO,
                                "not modified answer to an unconditional GET",
                            ));
                        }
                    },
                }
            }
        };
        Ok(self.install_whole(ino, key, etag, file))
    }

    async fn get_whole(
        &self,
        path: &FsPath,
        if_none_match: Option<&str>,
    ) -> Result<Fetched, Errno> {
        self.inner
            .remote
            .get_if_changed(path, if_none_match)
            .await
            .map_err(|error| {
                if is_not_found(&error) {
                    self.inner.meta.lock().unwrap().invalidate(path);
                }
                self.log_failure(
                    "fetch",
                    path,
                    errno_for(&error, Op::Lookup),
                    &error.to_string(),
                )
            })
    }

    fn store_whole(
        &self,
        ino: Ino,
        path: &FsPath,
        recorded: Option<ContentKey>,
        bytes: &[u8],
        etag: String,
    ) -> Result<(ContentKey, String, std::fs::File), Errno> {
        let (node, version) = parse_etag(&etag).ok_or_else(|| {
            self.log_failure("read", path, Errno::EIO, &format!("unreadable ETag {etag}"))
        })?;
        let key = ContentKey::whole(node, version);
        if Some(key) != recorded {
            // The record, and the size the kernel got from it, describe another version:
            // re-stat on the next getattr, so the new bytes are never cut to the old size.
            self.inner.meta.lock().unwrap().invalidate(path);
            self.inner.notifier.inval_inode(ino);
        }
        let file = self
            .inner
            .content
            .insert(key, bytes)
            .map_err(|error| self.log_failure("read", path, Errno::EIO, &error.to_string()))?;
        Ok((key, etag, file))
    }

    fn cached_whole(&self, ino: Ino) -> Option<(ContentKey, String)> {
        let files = self.inner.files.lock().unwrap();
        files
            .get(&ino)?
            .cached
            .clone()
            .filter(|(key, _)| self.inner.content.contains(key))
    }

    fn install_whole(
        &self,
        ino: Ino,
        key: ContentKey,
        etag: String,
        file: std::fs::File,
    ) -> Opened {
        let keep_cache = self.note_served(ino, key, &etag);
        self.inner
            .files
            .lock()
            .unwrap()
            .entry(ino)
            .or_default()
            .cached = Some((key, etag));
        let fh = self.new_fh();
        self.inner.handles.lock().unwrap().insert(
            fh,
            Handle::Read {
                ino,
                source: ReadSource::Whole(Arc::new(file)),
            },
        );
        Opened {
            fh,
            keep_cache,
            direct_io: false,
        }
    }

    /// Records the version served to the program (the base of a later save) and decides
    /// whether the kernel's copy is still that version. A different version drops the
    /// kernel's attributes (so the size is re-read) and, by not keeping the cache, its pages.
    pub(crate) fn note_served(&self, ino: Ino, key: ContentKey, etag: &str) -> bool {
        let version = (key.node_id, key.version);
        let previous = {
            let mut files = self.inner.files.lock().unwrap();
            let state = files.entry(ino).or_default();
            state.served_etag = Some(etag.to_owned());
            state.kernel_version.replace(version)
        };
        match previous {
            Some(previous) if previous == version => true,
            Some(_) => {
                self.inner.notifier.inval_inode(ino);
                false
            }
            None => false,
        }
    }

    /// Spec "Large files": nothing is fetched on open; the handle is pinned to the version
    /// in the record, and every range sends `If-Match` with its ETag.
    fn open_ranged(&self, ino: Ino, meta: &EntryMeta, size: u64) -> Result<Opened, Errno> {
        let (Some(node_id), Some(version), Some(etag)) =
            (meta.node_id, meta.version, meta.etag.clone())
        else {
            return Err(Errno::EIO);
        };
        let keep_cache = self.note_served(ino, ContentKey::whole(node_id, version), &etag);
        let file = RangedFile {
            node_id,
            version,
            etag,
            size,
            next_sequential: AtomicU64::new(0),
            read_ahead_below: AtomicU64::new(0),
        };
        let fh = self.new_fh();
        self.inner.handles.lock().unwrap().insert(
            fh,
            Handle::Read {
                ino,
                source: ReadSource::Ranged(Arc::new(file)),
            },
        );
        Ok(Opened {
            fh,
            keep_cache,
            direct_io: false,
        })
    }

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
        let mut pieces = Vec::with_capacity((last - first + 1) as usize);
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
        let path = self
            .path_of(ino)
            .unwrap_or_else(|_| self.inner.config.root.clone());
        self.log_failure("read", &path, failure.errno, &failure.detail)
    }

    /// Bytes `from..to` of one chunk: only those bytes from a cached chunk, else a slice of
    /// the fetched chunk (no copy).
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
        Ok(chunk.slice((from as usize).min(len)..(to as usize).min(len)))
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
        let fetch = self
            .inner
            .chunk_fetches
            .lock()
            .unwrap()
            .entry(key)
            .or_default()
            .clone();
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
            let _ = core.inner.content.insert(key, &bytes);
            let mut fetches = core.inner.chunk_fetches.lock().unwrap();
            if fetches
                .get(&key)
                .is_some_and(|current| Arc::ptr_eq(current, &fetch))
            {
                fetches.remove(&key);
            }
        });
    }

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
                    self.inner.meta.lock().unwrap().invalidate(&path);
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
        let done = match self.fetch.get() {
            Some(Ok(_)) => self.core.inner.content.contains(&self.key),
            Some(Err(_)) => true,
            None => false,
        };
        let mut fetches = self.core.inner.chunk_fetches.lock().unwrap();
        let Some(current) = fetches.get(&self.key) else {
            return;
        };
        // Joiners clone the entry under this lock: the map's reference plus ours means
        // nobody else waits.
        let abandoned = !self.fetch.initialized() && Arc::strong_count(self.fetch) <= 2;
        if Arc::ptr_eq(current, self.fetch) && (done || abandoned) {
            fetches.remove(&self.key);
        }
    }
}

fn unreadable_cached_chunk(errno: Errno) -> ChunkFailure {
    ChunkFailure {
        errno,
        detail: "the cached chunk could not be read".to_owned(),
    }
}

pub(crate) fn read_at(file: &std::fs::File, offset: u64, size: u32) -> Result<Bytes, Errno> {
    let mut buffer = vec![0u8; size as usize];
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read_at(&mut buffer[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(Errno::EIO),
        }
    }
    buffer.truncate(filled);
    Ok(Bytes::from(buffer))
}
