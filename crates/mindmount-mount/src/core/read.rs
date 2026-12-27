use std::io;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use mindmount_client::{ClientError, Fetched};
use mindmount_proto::ids::{ETag, NodeId, Version};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, Manifest};

use crate::attr::{Fh, Ino, Kind, OpenMode, Opened, file_size};
use crate::buffer::{WriteState, off_runtime};
use crate::content::ContentKey;
use crate::errno::{Errno, Op, errno_for};

use super::file_table::{FileVersion, ServedVersion};
use super::{
    Binding, CachedWhole, FetchFailure, Handle, KernelCopy, Layout, MountCore, Piece, RangeFetch,
    RecordOnFailure, VirtualNode, manifests,
};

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
    /// A small file, whole, from the content cache, and the version it is.
    Whole {
        file: Arc<std::fs::File>,
        version: ServedVersion,
    },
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
    /// Pieces below this number already had a read-ahead started: at most one per piece, not
    /// one per kernel read (the kernel reads a range in several smaller reads).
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
        if self.is_local_only(ino) {
            return self.open_local_only(ino, mode);
        }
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
            Handle::Virtual(bytes) => Ok(slice_at(&bytes, offset, size)),
            Handle::Read {
                ino,
                source: ReadSource::Whole { file, .. },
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
            Handle::LocalOnly { ino, file } => self.read_local_only(ino, &file, offset, size),
        }
    }

    pub async fn release(&self, fh: Fh) {
        let handle = self.inner.handles.remove(fh);
        let ino = handle.as_ref().and_then(Handle::ino);
        if let Some(Handle::Write { ino, state, .. }) = handle {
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

    /// The server version a read handle serves, for a caller that keeps the handle across
    /// requests (the NFS backend's read sessions). `None` for a handle with no server version
    /// to compare: a write buffer, a local-only file or a virtual file.
    pub(crate) fn served_etag(&self, fh: Fh) -> Result<Option<ETag>, Errno> {
        Ok(match self.handle(fh)? {
            Handle::Read {
                source: ReadSource::Whole { version, .. },
                ..
            } => Some(version.etag),
            Handle::Read {
                source: ReadSource::Ranged(file),
                ..
            } => Some(file.etag.clone()),
            Handle::Read {
                source: ReadSource::Buffer(_),
                ..
            }
            | Handle::Write { .. }
            | Handle::LocalOnly { .. }
            | Handle::Virtual(_) => None,
        })
    }

    /// The ETag in the file's record, the one `getattr` answers from: a fresh record answers
    /// with no request. A file no longer at its path is `ENOENT`.
    pub(crate) async fn current_etag(&self, ino: Ino) -> Result<Option<ETag>, Errno> {
        let Binding::Live { path, .. } = self.binding(ino) else {
            return Err(Errno::ENOENT);
        };
        Ok(self.existing_meta(&path).await?.etag)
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
                let still_cached =
                    cached.and_then(|cached| self.cached_as_recorded(cached, recorded, if_match));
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

    /// The cached copy the server just answered `304` for. When the request was pinned to the
    /// recorded version too, both name the same bytes (the file took the content of a file
    /// renamed over it), so the copy moves to the recorded version, and the next open finds it
    /// without a request.
    fn cached_as_recorded(
        &self,
        cached: CachedWhole,
        recorded: Option<ContentKey>,
        if_match: Option<&ETag>,
    ) -> Option<(ContentKey, ETag, std::fs::File)> {
        let content = &self.inner.content;
        match (recorded, if_match) {
            (Some(key), Some(etag)) if key != cached.key => content
                .rename(&cached.key, key)
                .map(|file| (key, etag.clone(), file)),
            _ => content
                .get(&cached.key)
                .map(|file| (cached.key, cached.etag, file)),
        }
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
        let keep_cache = match key {
            ContentKey::Whole { node, version } => {
                self.keep_kernel_cache_for(ino, (node, version), served.clone())
            }
            // Never cached whole; nothing is known of the kernel's copy.
            ContentKey::Range { .. } => false,
        };
        self.inner.files.set_cached(ino, key, etag);
        let fh = self.insert_handle(Handle::Read {
            ino,
            source: ReadSource::Whole {
                file: Arc::new(file),
                version: served,
            },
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
        version: FileVersion,
        served: ServedVersion,
    ) -> bool {
        match self.inner.files.note_served(ino, version, served) {
            KernelCopy::Current => true,
            KernelCopy::Outdated => {
                self.inner.notifier.inval_inode(ino);
                false
            }
            KernelCopy::Unknown => false,
        }
    }

    /// Spec "Large files": nothing is fetched on open (not even the manifest); the handle is
    /// pinned to the version in the record, and every range sends `If-Match` with its ETag.
    fn open_ranged(&self, ino: Ino, meta: &EntryMeta, size: u64) -> Result<Opened, Errno> {
        let (Some(node_id), Some(version), Some(etag)) =
            (meta.node_id, meta.version, meta.etag.clone())
        else {
            return Err(self.server_breach(Op::Read, &meta.path));
        };
        let served = ServedVersion {
            etag: etag.clone(),
            size,
        };
        let keep_cache = self.keep_kernel_cache_for(ino, (node_id, version), served);
        let file = RangedFile::new(node_id, version, etag, size);
        let fh = self.insert_handle(Handle::Read {
            ino,
            source: ReadSource::Ranged(Arc::new(file)),
            opened_at: self.inner.files.next_epoch(),
        });
        Ok(Opened::new(fh, keep_cache))
    }

    /// Reads a large file's bytes range by range, each range pinned to the version opened
    /// and found through the version's manifest (fetched at the first read). A read that
    /// starts where the previous one ended is sequential and starts read-ahead past its last
    /// range.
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
        let layout = self
            .layout_of(ino, file)
            .await
            .map_err(|failure| self.log_read_failure(ino, failure))?;
        let (first, last) = (layout.number_at(offset), layout.number_at(end - 1));
        let mut pieces = Vec::with_capacity(usize::try_from(last - first + 1).unwrap_or(0));
        for number in first..=last {
            let piece = layout.piece(number);
            let from = offset.max(piece.start) - piece.start;
            let to = end.min(piece.end) - piece.start;
            let bytes = self.piece_bytes(ino, file, piece, from, to).await;
            pieces.push(bytes.map_err(|failure| self.log_read_failure(ino, failure))?);
        }
        let out = match <[Bytes; 1]>::try_from(pieces) {
            // The usual kernel read lies inside one range: no copy.
            Ok([piece]) => piece,
            Err(pieces) => pieces.concat().into(),
        };
        let sequential = offset > 0 && file.next_sequential.load(Ordering::Relaxed) == offset;
        file.next_sequential.store(end, Ordering::Relaxed);
        if sequential {
            self.start_read_ahead(ino, file, &layout, last + 1);
        }
        Ok(out)
    }

    /// The layout of the version `file` is pinned to, from its manifest (see `manifest_for`).
    pub(crate) async fn layout_of(
        &self,
        ino: Ino,
        file: &RangedFile,
    ) -> Result<Layout, FetchFailure> {
        let manifest = self
            .manifest_for(ino, file.node_id, file.version, &file.etag)
            .await?;
        Layout::new(manifest, file.node_id, file.version, file.size).map_err(|detail| {
            FetchFailure {
                errno: Errno::EIO,
                detail,
            }
        })
    }

    /// The version's manifest: kept in the bounded map, else one `GET ?manifest` pinned to
    /// `etag`, which concurrent reads of the version join. A `412` means another writer saved
    /// a new version since open: `ESTALE`, as for a range. A manifest of another chunk size is
    /// `EIO` (`manifests::check`), and is not kept. Not logged here: only the foreground read
    /// that fails logs it.
    pub(crate) async fn manifest_for(
        &self,
        ino: Ino,
        node_id: NodeId,
        version: Version,
        etag: &ETag,
    ) -> Result<Arc<Manifest>, FetchFailure> {
        let slot = self.inner.manifests.slot(node_id, version);
        slot.get_or_try_init(|| self.fetch_manifest(ino, etag))
            .await
            .cloned()
    }

    async fn fetch_manifest(&self, ino: Ino, etag: &ETag) -> Result<Arc<Manifest>, FetchFailure> {
        let path = self.path_of(ino).map_err(file_gone)?;
        match self.inner.remote.manifest(&path, etag).await {
            Ok(manifest) => {
                manifests::check(&manifest, manifest.size).map_err(|detail| FetchFailure {
                    errno: Errno::EIO,
                    detail,
                })?;
                Ok(Arc::new(manifest))
            }
            Err(error) => Err(self.ranged_fetch_failure(&path, etag, &error)),
        }
    }

    /// Only reads the program made are logged; joined readers of one failed fetch repeat
    /// the same line, which the error log drops.
    fn log_read_failure(&self, ino: Ino, failure: FetchFailure) -> Errno {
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

    /// Bytes `from..to` of one piece: only those bytes from a cached piece, else a slice of
    /// the fetched piece (no copy).
    async fn piece_bytes(
        &self,
        ino: Ino,
        file: &RangedFile,
        piece: Piece,
        from: u64,
        to: u64,
    ) -> Result<Bytes, FetchFailure> {
        if let Some(cached) = self.inner.content.get(&piece.key) {
            return read_piece(&cached, from, to - from);
        }
        let bytes = self.fetch_piece(ino, file, piece).await?;
        let len = bytes.len();
        let clamp = |at: u64| usize::try_from(at).map_or(len, |at| at.min(len));
        Ok(bytes.slice(clamp(from)..clamp(to)))
    }

    /// Keeps `read_ahead_ranges` pieces from `next` on fetched or being fetched, starting
    /// only those that never had a read-ahead (at most one per piece).
    fn start_read_ahead(&self, ino: Ino, file: &Arc<RangedFile>, layout: &Layout, next: u64) {
        let window = self.inner.config.read_ahead_ranges as u64;
        let window_end = (next + window).min(layout.count());
        let started_below = file
            .read_ahead_below
            .fetch_max(window_end, Ordering::Relaxed);
        for number in started_below.max(next)..window_end {
            let (core, file, piece) = (self.clone(), file.clone(), layout.piece(number));
            tokio::spawn(async move {
                if !core.inner.content.contains(&piece.key) {
                    let _ = core.fetch_piece(ino, &file, piece).await;
                }
            });
        }
    }

    /// One piece of the pinned version: from the cache, else a ranged `GET` with `If-Match`.
    /// Concurrent reads of the same piece (the kernel's reads in flight, a read-ahead, a hole
    /// read) join one request: the first caller sends it, the rest wait for its result. A
    /// foreground read joined to a read-ahead that fails fails too.
    ///
    /// The fetch is joined by key, and a range key names a chunk, not a version: a reader of
    /// one version can join a fetch pinned to another version's ETag when both share the
    /// chunk. If that other handle is stale (its version replaced), the joined reader gets
    /// its `ESTALE` too. Rare (two open versions sharing a chunk, one already replaced, read
    /// at the same moment) and accepted: the reader's next read fetches the range itself.
    pub(crate) async fn fetch_piece(
        &self,
        ino: Ino,
        file: &RangedFile,
        piece: Piece,
    ) -> Result<Bytes, FetchFailure> {
        let fetch = self.inner.range_fetches.join(piece.key);
        let _forget = ForgetRangeFetch {
            core: self,
            key: piece.key,
            fetch: &fetch,
        };
        fetch
            .get_or_init(|| async {
                // A fetch that settled between the caller's cache check and joining left
                // the piece cached.
                match self.inner.content.get(&piece.key) {
                    Some(cached) => read_piece(&cached, 0, piece.len()),
                    None => self.download_piece(ino, file, piece, &fetch).await,
                }
            })
            .await
            .clone()
    }

    /// Stores a downloaded piece off the reader's path (a temp file, a 1 MiB write and a
    /// rename). Its fetch stays joinable until the piece is cached, so a read in between
    /// joins it instead of downloading the piece again.
    fn cache_piece_in_background(&self, key: ContentKey, bytes: Bytes, fetch: Arc<RangeFetch>) {
        let core = self.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(error) = core.inner.content.insert(key, &bytes) {
                // Only the next read of this piece pays: it fetches the piece again.
                tracing::debug!(%error, ?key, "caching a range failed");
            }
            core.inner.range_fetches.finish(&key, &fetch);
        });
    }

    /// A ranged `GET` with `If-Match`, inside one chunk. An answer of another length is not
    /// the piece its key names: it is never cached. Not logged here: only the foreground read
    /// that fails logs it.
    async fn download_piece(
        &self,
        ino: Ino,
        file: &RangedFile,
        piece: Piece,
        fetch: &Arc<RangeFetch>,
    ) -> Result<Bytes, FetchFailure> {
        let path = self.path_of(ino).map_err(file_gone)?;
        let bytes = self
            .inner
            .remote
            .read_range(&path, piece.start..piece.end, &file.etag)
            .await
            .map_err(|error| self.ranged_fetch_failure(&path, &file.etag, &error))?;
        if bytes.len() as u64 != piece.len() {
            self.inner.meta.lock().invalidate(&path);
            return Err(FetchFailure {
                errno: Errno::ESTALE,
                detail: format!(
                    "range {}..{} answered {} bytes, expected {}",
                    piece.start,
                    piece.end,
                    bytes.len(),
                    piece.len()
                ),
            });
        }
        self.cache_piece_in_background(piece.key, bytes.clone(), fetch.clone());
        Ok(bytes)
    }

    /// A failed request pinned to `etag`. A `412` means another writer saved a new version
    /// since open: `ESTALE`, and the record is dropped so the next open sees the new version.
    fn ranged_fetch_failure(
        &self,
        path: &FsPath,
        etag: &ETag,
        error: &ClientError,
    ) -> FetchFailure {
        let errno = errno_for(error, Op::Read);
        let detail = if errno == Errno::ESTALE {
            self.inner.meta.lock().invalidate(path);
            format!("changed since open (opened at {etag})")
        } else {
            error.to_string()
        };
        FetchFailure { errno, detail }
    }
}

impl RangedFile {
    pub(crate) fn new(node_id: NodeId, version: Version, etag: ETag, size: u64) -> Self {
        Self {
            node_id,
            version,
            etag,
            size,
            next_sequential: AtomicU64::new(0),
            read_ahead_below: AtomicU64::new(0),
        }
    }
}

/// Removes a piece's fetch from `range_fetches` once it failed or its piece is cached (a
/// downloaded piece is removed by its background insert), or once no reader waits for it
/// any more (every reader cancelled), so the entry never outlives its readers.
struct ForgetRangeFetch<'a> {
    core: &'a MountCore,
    key: ContentKey,
    fetch: &'a Arc<RangeFetch>,
}

impl Drop for ForgetRangeFetch<'_> {
    fn drop(&mut self) {
        let settled = match self.fetch.get() {
            Some(Ok(_)) => self.core.inner.content.contains(&self.key),
            Some(Err(_)) => true,
            None => false,
        };
        self.core
            .inner
            .range_fetches
            .leave(&self.key, self.fetch, settled);
    }
}

fn file_gone(errno: Errno) -> FetchFailure {
    FetchFailure {
        errno,
        detail: "the file is gone".to_owned(),
    }
}

/// `len` bytes at `from` of a cached piece.
pub(crate) fn read_piece(file: &std::fs::File, from: u64, len: u64) -> Result<Bytes, FetchFailure> {
    let unreadable = |detail: String| FetchFailure {
        errno: Errno::EIO,
        detail: format!("the cached range could not be read: {detail}"),
    };
    let len = u32::try_from(len).map_err(|_| unreadable(format!("{len} bytes in one read")))?;
    read_at(file, from, len).map_err(|error| unreadable(error.to_string()))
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

/// Up to `size` bytes of `bytes` at `offset`, fewer at its end: a read of a virtual file.
pub(crate) fn slice_at(bytes: &Bytes, offset: u64, size: u32) -> Bytes {
    let start = usize::try_from(offset).map_or(bytes.len(), |start| start.min(bytes.len()));
    let end = start
        .saturating_add(usize::try_from(size).unwrap_or(usize::MAX))
        .min(bytes.len());
    bytes.slice(start..end)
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
