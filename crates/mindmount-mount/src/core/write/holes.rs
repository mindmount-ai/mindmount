//! Hole reads of the partial buffer (large-file writes spec, "Reading and writing"): the
//! ranges of the base a write handle has not fetched yet are fetched when a read or a save
//! needs them, pinned to the base version.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use mindmount_proto::path::FsPath;

use crate::buffer::{WriteState, off_runtime};
use crate::content::ContentKey;
use crate::core::read::{RangedFile, read_at};
use crate::core::{ChunkFailure, MountCore};
use crate::errno::{Errno, Op};
use crate::locks::InodeGuard;

const BASE_WITHOUT_VERSION: &str = "the write state's base names no version to read holes from";

/// Where a fill reads the base from.
enum BaseSource {
    /// The whole version, in the content cache.
    Cached(Arc<std::fs::File>),
    /// Version-pinned range chunks: from the content cache, or fetched.
    Chunks(RangedFile),
}

impl MountCore {
    /// Fetches the holes of `range` into the buffer, before a read or a save needs them. A
    /// save whose answer was lost is settled first when the caller holds the InodeLock
    /// (`inode`): that save may have made a new version, so a read pinned to the old one
    /// would fail with a false `ESTALE`; once it is settled, the holes are read from the
    /// version the server answered. A caller without the InodeLock settles a pending save
    /// itself first (`read_from_buffer`).
    pub(crate) async fn fill_holes(
        &self,
        inode: Option<&InodeGuard>,
        state: &mut WriteState,
        range: Range<u64>,
    ) -> Result<(), Errno> {
        if state.holes_in(range.clone()).is_empty() {
            return Ok(());
        }
        if let Some(inode) = inode
            && state.pending().is_some()
        {
            self.commit(inode, state).await?;
        }
        debug_assert!(
            state.pending().is_none(),
            "a hole read with a pending save needs the InodeLock to settle it"
        );
        self.fill_from_base(state, range).await
    }

    /// Fetches the holes of `range`, pinned to the base version: from the content cache when
    /// it holds that version whole, else chunk by chunk (`range_chunk_bytes`, aligned), each
    /// chunk shared with any read of it in flight and kept in the content cache. A fetched
    /// chunk is written only into holes. A base another writer replaced answers `412`:
    /// `ESTALE`, and the state is lost (spec decision 3), as a rejected save's is.
    pub(super) async fn fill_from_base(
        &self,
        state: &mut WriteState,
        range: Range<u64>,
    ) -> Result<(), Errno> {
        let holes = state.holes_in(range);
        if holes.is_empty() {
            return Ok(());
        }
        let path = self.path_for_log(state.ino());
        let source = self.base_source(state, &path)?;
        let chunk_bytes = self.inner.config.range_chunk_bytes;
        let mut filled_below = 0;
        for hole in holes {
            let first = (hole.start / chunk_bytes).max(filled_below);
            let last = (hole.end - 1) / chunk_bytes;
            for index in first..=last {
                self.fill_chunk(state, &path, &source, index).await?;
            }
            filled_below = last + 1;
        }
        Ok(())
    }

    /// The base version to read holes from. Holes exist only below bytes kept from a base on
    /// the server, so that base has a version and a size.
    fn base_source(&self, state: &WriteState, path: &FsPath) -> Result<BaseSource, Errno> {
        let base = state.base_etag().zip(state.base_size());
        let Some((etag, size)) = base else {
            return Err(self.log_failure(Op::Load, path, Errno::EIO, BASE_WITHOUT_VERSION));
        };
        let Some((node_id, version)) = etag.current_version() else {
            return Err(self.log_failure(Op::Load, path, Errno::EIO, BASE_WITHOUT_VERSION));
        };
        if let Some(file) = self.inner.content.get(&ContentKey::whole(node_id, version)) {
            return Ok(BaseSource::Cached(Arc::new(file)));
        }
        Ok(BaseSource::Chunks(RangedFile {
            node_id,
            version,
            etag: etag.clone(),
            size,
            next_sequential: AtomicU64::new(0),
            read_ahead_below: AtomicU64::new(0),
        }))
    }

    /// Fetches chunk `index` of the base and writes it into the holes it covers. A chunk of
    /// another length than the base's size gives is another version: `ESTALE`.
    async fn fill_chunk(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        source: &BaseSource,
        index: u64,
    ) -> Result<(), Errno> {
        let chunk_bytes = self.inner.config.range_chunk_bytes;
        let start = index * chunk_bytes;
        let end = state
            .base_size()
            .map_or(start, |size| size.min(start + chunk_bytes));
        let fetched = match source {
            BaseSource::Cached(file) => {
                let file = file.clone();
                let len = u32::try_from(end.saturating_sub(start)).map_err(|_| {
                    self.log_failure(Op::Load, path, Errno::EIO, "range chunk over 4 GiB")
                })?;
                off_runtime(move || read_at(&file, start, len))
                    .await
                    .map_err(|error| ChunkFailure {
                        errno: Errno::EIO,
                        detail: format!("the cached copy could not be read: {error}"),
                    })
            }
            BaseSource::Chunks(file) => self.fetch_chunk(state.ino(), file, index).await,
        };
        let bytes = match fetched {
            Ok(bytes) => bytes,
            Err(failure) => return Err(self.hole_read_failed(state, path, failure)),
        };
        if bytes.len() as u64 != end.saturating_sub(start) {
            self.inner.meta.lock().invalidate(path);
            let failure = ChunkFailure {
                errno: Errno::ESTALE,
                detail: format!(
                    "range {start}..{end} answered {} bytes, expected {}",
                    bytes.len(),
                    end.saturating_sub(start)
                ),
            };
            return Err(self.hole_read_failed(state, path, failure));
        }
        state
            .fill(start, &bytes)
            .map_err(|error| self.buffer_failure(path, &error))
    }

    /// A failed hole read, logged. `ESTALE` (the base was replaced) loses the state.
    fn hole_read_failed(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        failure: ChunkFailure,
    ) -> Errno {
        if failure.errno == Errno::ESTALE {
            state.mark_lost();
        }
        self.log_failure(Op::Load, path, failure.errno, &failure.detail)
    }
}
