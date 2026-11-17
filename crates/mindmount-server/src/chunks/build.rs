//! A delta write over a chunked base (spec §3, "A delta write"): the result is made block by
//! block. A block that is base block i at the same position keeps chunk i's id and block
//! hash; any other block is built from its literals and ranged reads of the base chunks its
//! copies name (only those bytes), hashed, and written as a new chunk. Memory is one block
//! being built plus the chunk `PUT`s in flight, and the result's first `inline_max` bytes
//! while it may still be inline.

use std::ops::Range;

use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use mindmount_proto::content_hash::{BlockHashes, ContentHash, combine, hash_block};
use tokio::sync::SemaphorePermit;

use super::manifest::{CHUNK_BYTES, Manifest};
use super::read::{MissingChunk, chunk_stream};
use super::upload::ChunkWriter;
use crate::app::AppState;
use crate::blobs::{BlobError, ByteRange};
use crate::delta::{BlockPlanner, BlockStep, DeltaReader};
use crate::error::{AppError, AppResult};
use crate::ingest::{
    ExpectedContent, IngestLimits, Ingested, Stored, content_hash_of, upload_slot,
};
use crate::store::ids::TenantId;

/// Builds the result of the delta `body` over the chunked `base` and stores it under the same
/// rules as a `PUT` of that result: inline when it ends within `limits.inline_max`, else a
/// manifest of kept and new chunks, the new ones registered as pending uploads before their
/// first byte. The delta's `Content-Digest` is checked by `body`; `expected.hash` is checked
/// over the result. Holds no lock and no transaction: the base was read with its version, and
/// the write transaction refuses (`412`) if the version moved. A base chunk that is gone
/// answers `412` too: the base was replaced and its grace has passed.
pub async fn build_from_delta(
    state: &AppState,
    tenant: TenantId,
    base: &Manifest,
    mut body: DeltaReader,
    limits: &IngestLimits,
    expected: ExpectedContent,
) -> AppResult<Ingested> {
    let mut builder = Builder::new(state, tenant, base, limits);
    let mut planner = BlockPlanner::new(base.size);
    let mut steps = Vec::new();
    while let Some(span) = body.next_span().await? {
        planner.span(span, &mut steps);
        builder.apply(steps.drain(..)).await?;
    }
    planner.finish(&mut steps);
    builder.last = true;
    builder.apply(steps.drain(..)).await?;
    builder.finish(expected.hash).await
}

/// A whole block of the result, before it is known whether the result is inline.
enum Held {
    Kept(u64),
    Built(Bytes),
}

struct Builder<'a> {
    state: &'a AppState,
    tenant: TenantId,
    base: &'a Manifest,
    limits: &'a IngestLimits,
    /// The block being built.
    block: BytesMut,
    /// Result bytes in whole blocks so far.
    size: u64,
    /// The whole blocks while the result is within the inline limit.
    held: Vec<Held>,
    /// The chunk writer, once the result is past the inline limit, with its upload slot.
    writer: Option<(ChunkWriter, SemaphorePermit<'a>)>,
    blocks: BlockHashes,
    /// The steps being applied are the result's last.
    last: bool,
}

impl<'a> Builder<'a> {
    fn new(
        state: &'a AppState,
        tenant: TenantId,
        base: &'a Manifest,
        limits: &'a IngestLimits,
    ) -> Self {
        Self {
            state,
            tenant,
            base,
            limits,
            block: BytesMut::new(),
            size: 0,
            held: Vec::new(),
            writer: None,
            blocks: BlockHashes::default(),
            last: false,
        }
    }

    async fn apply(&mut self, steps: impl Iterator<Item = BlockStep>) -> AppResult<()> {
        for step in steps {
            match step {
                BlockStep::Copy(range) => {
                    let mut block = std::mem::take(&mut self.block);
                    self.read_base(range, &mut block).await?;
                    self.block = block;
                }
                BlockStep::Literal(bytes) => self.block.extend_from_slice(&bytes),
                BlockStep::Close => {
                    let built = self.block.split().freeze();
                    // The next block gets its whole length at once, not by doubling.
                    self.block.reserve(usize_of(CHUNK_BYTES)?);
                    self.size += built.len() as u64;
                    self.whole(Held::Built(built)).await?;
                }
                BlockStep::Keep(index) => {
                    let chunk = self.base.chunk_range(usize_of(index)?);
                    self.size += chunk.end - chunk.start;
                    self.whole(Held::Kept(index)).await?;
                }
            }
        }
        Ok(())
    }

    /// A whole block: held while the result may still be inline, else stored.
    async fn whole(&mut self, block: Held) -> AppResult<()> {
        if self.writer.is_none() {
            if self.size <= self.limits.inline_max as u64 {
                self.held.push(block);
                return Ok(());
            }
            self.start_writing().await?;
        }
        self.store(block).await
    }

    /// The result is past the inline limit: takes an upload slot and stores the blocks held.
    async fn start_writing(&mut self) -> AppResult<()> {
        let permit = upload_slot(&self.state.upload_slots, self.limits.slot_wait).await?;
        let writer = ChunkWriter::new(
            &self.state.db,
            self.state.blobs.clone(),
            &self.limits.key_prefix,
            self.tenant,
            self.limits.chunks_in_flight,
            self.limits.upload_heartbeat,
        );
        self.writer = Some((writer, permit));
        for block in std::mem::take(&mut self.held) {
            self.store(block).await?;
        }
        Ok(())
    }

    async fn store(&mut self, block: Held) -> AppResult<()> {
        let (writer, _) = self
            .writer
            .as_mut()
            .ok_or_else(|| AppError::internal("a delta stored a block before its writer"))?;
        match block {
            Held::Kept(index) => {
                let index = usize_of(index)?;
                let (id, hash) = self
                    .base
                    .ids
                    .get(index)
                    .zip(self.base.blocks.get(index))
                    .ok_or_else(|| AppError::internal("a kept block is past its base"))?;
                writer.keep(*id);
                self.blocks.push(*hash);
            }
            Held::Built(bytes) => {
                self.blocks.push(hash_block(&bytes));
                writer.write(bytes, self.last).await?;
            }
        }
        Ok(())
    }

    /// The result has ended: its content, checked against `expected`.
    async fn finish(self, expected: Option<ContentHash>) -> AppResult<Ingested> {
        let Some((writer, _permit)) = self.writer else {
            return self.inline(expected).await;
        };
        let (ids, upload) = writer.finish().await?;
        let hash = combine(&self.blocks);
        check(expected, hash)?;
        Ok(Ingested {
            stored: Stored::Chunks(Manifest {
                ids,
                blocks: self.blocks,
                size: self.size,
            }),
            hash,
            size: self.size,
            upload: Some(upload),
        })
    }

    /// The result ended within the inline limit: the blocks held, read whole.
    async fn inline(mut self, expected: Option<ContentHash>) -> AppResult<Ingested> {
        let mut content = BytesMut::new();
        for block in std::mem::take(&mut self.held) {
            match block {
                Held::Kept(index) => {
                    let chunk = self.base.chunk_range(usize_of(index)?);
                    self.read_base(chunk, &mut content).await?;
                }
                Held::Built(bytes) => content.extend_from_slice(&bytes),
            }
        }
        let hash = content_hash_of(&content);
        check(expected, hash)?;
        Ok(Ingested {
            stored: Stored::inline(content.to_vec()),
            hash,
            size: self.size,
            upload: None,
        })
    }

    /// Appends the base's bytes of `range` to `into`: one ranged `GET` of each base chunk the
    /// range covers, of only the bytes it takes.
    async fn read_base(&self, range: Range<u64>, into: &mut BytesMut) -> AppResult<()> {
        let range = ByteRange {
            start: range.start,
            end_exclusive: range.end,
        };
        let mut bytes = chunk_stream(
            self.state.blobs.clone(),
            &self.limits.key_prefix,
            self.tenant,
            self.base,
            Some(range),
            MissingChunk::Expected,
        )?;
        while let Some(piece) = bytes.next().await {
            into.extend_from_slice(&piece.map_err(base_read_error)?);
        }
        Ok(())
    }
}

fn check(expected: Option<ContentHash>, hash: ContentHash) -> AppResult<()> {
    match expected {
        Some(expected) if expected != hash => Err(AppError::content_mismatch()),
        _ => Ok(()),
    }
}

/// A base chunk that is gone (`NoSuchKey`) was dropped and its delete grace has passed: the
/// delta's base is no longer the file's version, which is `412`, not a server error.
fn base_read_error(error: BlobError) -> AppError {
    match error {
        BlobError::NotFound => AppError::changed_since_read(),
        other => other.into(),
    }
}

fn usize_of(value: u64) -> AppResult<usize> {
    usize::try_from(value)
        .map_err(|_| AppError::internal("a block length or index does not fit usize"))
}
