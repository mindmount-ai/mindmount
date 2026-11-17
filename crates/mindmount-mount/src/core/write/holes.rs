//! Hole reads of the partial buffer (large-file writes spec, "Reading and writing"): the
//! ranges of the base a write handle has not fetched yet are fetched when a read or a save
//! needs them, pinned to the base version, through the chunk cache.

use std::ops::Range;
use std::sync::Arc;

use mindmount_proto::path::FsPath;

use crate::buffer::{WriteState, off_runtime};
use crate::content::{ContentKey, RANGE_BYTES};
use crate::core::read::{RangedFile, read_piece};
use crate::core::{FetchFailure, Layout, MountCore};
use crate::errno::{Errno, Op};
use crate::locks::InodeGuard;

const BASE_WITHOUT_VERSION: &str = "the write state's base names no version to read holes from";

/// Where a fill reads the base from.
enum BaseSource {
    /// The whole version, in the content cache, `size` long.
    Cached { file: Arc<std::fs::File>, size: u64 },
    /// The version's pieces, by its manifest: from the content cache, or fetched.
    Pieces { file: RangedFile, layout: Layout },
}

impl BaseSource {
    /// The number of the piece that holds byte `offset`. A whole cached copy is read in
    /// `RANGE_BYTES` pieces.
    fn number_at(&self, offset: u64) -> u64 {
        match self {
            BaseSource::Cached { .. } => offset / RANGE_BYTES,
            BaseSource::Pieces { layout, .. } => layout.number_at(offset),
        }
    }

    /// The bytes of the base piece `number` holds.
    fn bounds(&self, number: u64) -> Range<u64> {
        match self {
            BaseSource::Cached { size, .. } => {
                let start = number * RANGE_BYTES;
                start..(start + RANGE_BYTES).min(*size)
            }
            BaseSource::Pieces { layout, .. } => {
                let piece = layout.piece(number);
                piece.start..piece.end
            }
        }
    }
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
    /// it holds that version whole, else piece by piece through the base's manifest (fetched
    /// at the first hole read; chunked-storage spec, "6. The mount"), each piece shared with
    /// any read of it in flight and kept in the content cache. A fetched piece is written
    /// only into holes. A base another writer replaced answers `412`: `ESTALE`, and the state
    /// is lost (spec decision 3), as a rejected save's is.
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
        let source = self.base_source(state, &path).await?;
        let mut filled_below = 0;
        for hole in holes {
            let first = source.number_at(hole.start).max(filled_below);
            let last = source.number_at(hole.end - 1);
            for number in first..=last {
                self.fill_piece(state, &path, &source, number).await?;
            }
            filled_below = last + 1;
        }
        Ok(())
    }

    /// The base version to read holes from. Holes exist only below bytes kept from a base on
    /// the server, so that base has a version and a size.
    async fn base_source(
        &self,
        state: &mut WriteState,
        path: &FsPath,
    ) -> Result<BaseSource, Errno> {
        let base = state.base_etag().zip(state.base_size());
        let Some((etag, size)) = base else {
            return Err(self.log_failure(Op::Load, path, Errno::EIO, BASE_WITHOUT_VERSION));
        };
        let Some((node_id, version)) = etag.current_version() else {
            return Err(self.log_failure(Op::Load, path, Errno::EIO, BASE_WITHOUT_VERSION));
        };
        if let Some(file) = self.inner.content.get(&ContentKey::whole(node_id, version)) {
            return Ok(BaseSource::Cached {
                file: Arc::new(file),
                size,
            });
        }
        let file = RangedFile::new(node_id, version, etag.clone(), size);
        match self.layout_of(state.ino(), &file).await {
            Ok(layout) => Ok(BaseSource::Pieces { file, layout }),
            Err(failure) => Err(self.hole_read_failed(state, path, failure)),
        }
    }

    /// Fetches piece `number` of the base and writes it into the holes it covers. A piece of
    /// another length than the base's size gives is another version: `ESTALE`.
    async fn fill_piece(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        source: &BaseSource,
        number: u64,
    ) -> Result<(), Errno> {
        let Range { start, end } = source.bounds(number);
        let fetched = match source {
            BaseSource::Cached { file, .. } => {
                let file = file.clone();
                off_runtime(move || Ok(read_piece(&file, start, end.saturating_sub(start))))
                    .await
                    .map_err(|error| self.buffer_failure(path, &error))?
            }
            BaseSource::Pieces { file, layout } => {
                self.fetch_piece(state.ino(), file, layout.piece(number))
                    .await
            }
        };
        let bytes = match fetched {
            Ok(bytes) => bytes,
            Err(failure) => return Err(self.hole_read_failed(state, path, failure)),
        };
        if bytes.len() as u64 != end.saturating_sub(start) {
            self.inner.meta.lock().invalidate(path);
            let failure = FetchFailure {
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
        failure: FetchFailure,
    ) -> Errno {
        if failure.errno == Errno::ESTALE {
            state.mark_lost();
        }
        self.log_failure(Op::Load, path, failure.errno, &failure.detail)
    }
}
