//! Reading a file's bytes from its chunks: a range (or the whole file) maps to the chunks it
//! covers, each read with one ranged `GET`, in order, a few ahead of the one being sent.

use std::sync::Arc;

use futures::stream::BoxStream;
use futures::{StreamExt, TryStreamExt, stream};
use uuid::Uuid;

use super::key::ChunkKey;
use super::manifest::{CHUNK_BYTES, Manifest};
use crate::blobs::{BlobError, BlobStore, ByteRange, ByteStream};
use crate::error::{AppError, AppResult};
use crate::store::ids::TenantId;

/// Chunk `GET`s in flight per read: the response reads this far ahead.
pub const CHUNK_GETS_IN_FLIGHT: usize = 4;

/// One chunk's part of a read.
struct ChunkRead {
    id: Uuid,
    key: ChunkKey,
    range: ByteRange,
}

/// What a missing chunk means to the reader, which decides how it is logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingChunk {
    /// A read of a live file or a version: its manifest names the chunk, so the chunk being
    /// gone is a fault (an error line).
    Fault,
    /// A delta write's base, read with no lock: once its grace has passed, a base that was
    /// replaced may be gone, which the caller answers `412` (a debug line).
    Expected,
}

/// The bytes of `range` (the whole file for `None`) of the file `manifest` describes, in
/// order. The first chunk's `GET` is answered before this returns, so a missing first chunk
/// is an error before the response starts (`500`); a chunk missing later cuts the stream.
/// Either way an error line names the tenant and the chunk id, never the endpoint.
pub async fn stream_range(
    blobs: Arc<dyn BlobStore>,
    prefix: &str,
    tenant: TenantId,
    manifest: &Manifest,
    range: Option<ByteRange>,
) -> AppResult<ByteStream> {
    let mut gets = chunk_gets(blobs, prefix, tenant, manifest, range, MissingChunk::Fault)?;
    let first = match gets.next().await {
        Some(first) => first?,
        None => return Ok(stream::empty().boxed()),
    };
    Ok(first.chain(gets.try_flatten()).boxed())
}

/// `stream_range` without waiting for the first chunk: every error, the first chunk's too,
/// comes in the stream; `missing` says how a missing chunk is logged.
pub fn chunk_stream(
    blobs: Arc<dyn BlobStore>,
    prefix: &str,
    tenant: TenantId,
    manifest: &Manifest,
    range: Option<ByteRange>,
    missing: MissingChunk,
) -> AppResult<ByteStream> {
    Ok(chunk_gets(blobs, prefix, tenant, manifest, range, missing)?
        .try_flatten()
        .boxed())
}

/// Each chunk's `GET`, in order, `CHUNK_GETS_IN_FLIGHT` at once.
fn chunk_gets(
    blobs: Arc<dyn BlobStore>,
    prefix: &str,
    tenant: TenantId,
    manifest: &Manifest,
    range: Option<ByteRange>,
    missing: MissingChunk,
) -> AppResult<BoxStream<'static, Result<ByteStream, BlobError>>> {
    let range = range.unwrap_or(ByteRange {
        start: 0,
        end_exclusive: manifest.size,
    });
    let reads = chunk_reads(prefix, tenant, manifest, range)?;
    Ok(stream::iter(reads)
        .map(move |read| {
            let blobs = blobs.clone();
            async move {
                blobs
                    .get(&read.key, Some(read.range))
                    .await
                    .map_err(|error| log_missing(tenant, read.id, error, missing))
            }
        })
        .buffered(CHUNK_GETS_IN_FLIGHT)
        .boxed())
}

/// The chunks `range` covers, each with the part of it the range takes (relative to the
/// chunk). An empty range reads nothing.
fn chunk_reads(
    prefix: &str,
    tenant: TenantId,
    manifest: &Manifest,
    range: ByteRange,
) -> AppResult<Vec<ChunkRead>> {
    if range.end_exclusive > manifest.size || range.start > range.end_exclusive {
        return Err(AppError::internal("a read range lies outside its file"));
    }
    if range.start == range.end_exclusive {
        return Ok(Vec::new());
    }
    let first = usize::try_from(range.start / CHUNK_BYTES)
        .map_err(|_| AppError::internal("a chunk index does not fit usize"))?;
    let last = usize::try_from((range.end_exclusive - 1) / CHUNK_BYTES)
        .map_err(|_| AppError::internal("a chunk index does not fit usize"))?;
    (first..=last)
        .map(|index| {
            let id = *manifest
                .ids
                .get(index)
                .ok_or_else(|| AppError::internal("a manifest has fewer chunks than its size"))?;
            let chunk = manifest.chunk_range(index);
            Ok(ChunkRead {
                id,
                key: ChunkKey::new(prefix, tenant, id),
                range: ByteRange {
                    start: range.start.max(chunk.start) - chunk.start,
                    end_exclusive: range.end_exclusive.min(chunk.end) - chunk.start,
                },
            })
        })
        .collect()
}

/// A chunk whose `GET` failed. A missing one is logged here with the tenant and chunk id, at
/// the level `missing` gives: the error itself carries no detail a reader could use.
fn log_missing(tenant: TenantId, id: Uuid, error: BlobError, missing: MissingChunk) -> BlobError {
    if matches!(error, BlobError::NotFound) {
        match missing {
            MissingChunk::Fault => {
                tracing::error!(%tenant, chunk = %id, "a chunk a manifest names is missing from object storage");
            }
            MissingChunk::Expected => {
                tracing::debug!(%tenant, chunk = %id, "a delta's base chunk is gone");
            }
        }
    }
    error
}

#[cfg(test)]
mod tests {
    use mindmount_proto::content_hash::{BlockHashes, hash_block};

    use super::*;

    fn manifest(size: u64) -> Manifest {
        let count = usize::try_from(size.div_ceil(CHUNK_BYTES)).unwrap();
        let mut blocks = BlockHashes::default();
        (0..count).for_each(|i| blocks.push(hash_block(&[u8::try_from(i).unwrap()])));
        Manifest {
            ids: (0..count).map(|_| Uuid::new_v4()).collect(),
            blocks,
            size,
        }
    }

    fn ranges(manifest: &Manifest, start: u64, end_exclusive: u64) -> Vec<(Uuid, u64, u64)> {
        let range = ByteRange {
            start,
            end_exclusive,
        };
        chunk_reads("p", TenantId::new_v4(), manifest, range)
            .unwrap()
            .into_iter()
            .map(|read| (read.id, read.range.start, read.range.end_exclusive))
            .collect()
    }

    #[test]
    fn a_range_across_two_chunks_reads_the_end_of_one_and_the_start_of_the_next() {
        let file = manifest(3 * CHUNK_BYTES);
        assert_eq!(
            ranges(&file, CHUNK_BYTES - 10, 2 * CHUNK_BYTES + 10),
            vec![
                (file.ids[0], CHUNK_BYTES - 10, CHUNK_BYTES),
                (file.ids[1], 0, CHUNK_BYTES),
                (file.ids[2], 0, 10),
            ]
        );
    }

    #[test]
    fn the_whole_file_reads_every_chunk_whole_and_the_last_short() {
        let file = manifest(CHUNK_BYTES + 7);
        assert_eq!(
            ranges(&file, 0, CHUNK_BYTES + 7),
            vec![(file.ids[0], 0, CHUNK_BYTES), (file.ids[1], 0, 7)]
        );
    }

    #[test]
    fn a_range_within_one_chunk_reads_only_it() {
        let file = manifest(3 * CHUNK_BYTES);
        assert_eq!(
            ranges(&file, CHUNK_BYTES + 1, CHUNK_BYTES + 2),
            vec![(file.ids[1], 1, 2)]
        );
        assert!(ranges(&file, 5, 5).is_empty());
    }
}
