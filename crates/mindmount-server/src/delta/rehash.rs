//! The block hashes of a part-copy result (large-file writes spec, "Rehash"). A result block
//! that is exactly a base block keeps the base block's stored hash; every other block is
//! hashed from its bytes: the bytes the server holds for upload parts, and ranged reads of
//! the base for the copy parts it must hash.

use std::ops::Range;

use futures::StreamExt;
use mindmount_proto::content_hash::{BLOCK_BYTES, BlockHashes, ContentHash, combine};
use sha2::Digest;

use super::apply::BaseSource;
use super::plan::Segment;
use crate::error::{AppError, AppResult};
use crate::ingest::StoredObject;

/// The base block whose stored hash result block `out_block` may take: the block is one copy
/// whose source is that whole base block, at the same length. `segments` are the result's
/// segments with their output offsets, in order, up to at least the block's end; the result
/// ends where the last one ends, so a caller that does not know yet what follows a block's
/// last copy must not ask.
pub fn reusable_base_block(
    out_block: u64,
    segments: &[(u64, Segment)],
    base_len: u64,
) -> Option<u64> {
    let start = out_block * BLOCK_BYTES;
    let (last_at, last) = segments.last()?;
    let end = (start + BLOCK_BYTES).min(last_at + last.len());
    let (at, segment) = segments
        .iter()
        .find(|(at, segment)| *at <= start && start < at + segment.len())?;
    let Segment::Copy { offset, len } = *segment else {
        return None;
    };
    if at + len < end {
        return None;
    }
    let source = offset + (start - at);
    let base_block_len = BLOCK_BYTES.min(base_len.saturating_sub(source));
    (source.is_multiple_of(BLOCK_BYTES) && end - start == base_block_len)
        .then_some(source / BLOCK_BYTES)
}

/// Hashes the result in output order as its parts are sent. Copied stretches wait until what
/// follows them is known (a block's last bytes may be reused only if the result ends there),
/// then each of their blocks is reused or read from the base, once.
pub(super) struct Rehasher {
    base: BaseSource,
    base_blocks: BlockHashes,
    base_len: u64,
    blocks: BlockHashes,
    current: sha2::Sha256,
    current_len: u64,
    /// Result bytes hashed or reused.
    done: u64,
    /// The copies from `done` on, not hashed yet, with their output offsets.
    backlog: Vec<(u64, Segment)>,
    backlog_end: u64,
}

impl Rehasher {
    pub(super) fn new(base: BaseSource, object: &StoredObject) -> Self {
        Self {
            base,
            base_blocks: object.blocks.clone(),
            base_len: object.size,
            blocks: BlockHashes::default(),
            current: sha2::Sha256::new(),
            current_len: 0,
            done: 0,
            backlog: Vec::new(),
            backlog_end: 0,
        }
    }

    /// Bytes the server holds, next in the result.
    pub(super) async fn bytes(&mut self, data: &[u8]) -> AppResult<()> {
        let len = data.len() as u64;
        self.settle(Some(len)).await?;
        self.feed(data);
        self.done += len;
        self.backlog_end = self.done;
        Ok(())
    }

    /// A copy part, next in the result.
    pub(super) async fn copy(&mut self, offset: u64, len: u64) -> AppResult<()> {
        self.backlog
            .push((self.backlog_end, Segment::Copy { offset, len }));
        self.backlog_end += len;
        self.settle(None).await
    }

    /// The result ended: its content hash and block hashes.
    pub(super) async fn finish(mut self) -> AppResult<(ContentHash, BlockHashes)> {
        self.settle(Some(0)).await?;
        if self.current_len > 0 {
            self.close_block();
        }
        Ok((combine(&self.blocks), self.blocks))
    }

    /// Hashes or reuses the backlog's blocks. `following` is the length of the bytes the
    /// server holds that come next (0: the result ends); `None` means more copies may come,
    /// so a block that runs past the backlog waits. A run of blocks to hash is read together,
    /// so a run within one copy is one ranged read of the base.
    async fn settle(&mut self, following: Option<u64>) -> AppResult<()> {
        let mut window = self.backlog.clone();
        if let Some(len @ 1..) = following {
            window.push((self.backlog_end, Segment::Literal(len)));
        }
        let mut unread: Option<Range<u64>> = None;
        while self.done < self.backlog_end {
            let block = self.done / BLOCK_BYTES;
            let block_end = (block + 1) * BLOCK_BYTES;
            if following.is_none() && block_end > self.backlog_end {
                break;
            }
            let stop = block_end.min(self.backlog_end);
            let reused = self
                .done
                .is_multiple_of(BLOCK_BYTES)
                .then(|| reusable_base_block(block, &window, self.base_len))
                .flatten();
            match reused {
                Some(base_block) => {
                    if let Some(run) = unread.take() {
                        self.read(run).await?;
                    }
                    let hash = self.base_blocks.get(usize_of(base_block)?).ok_or_else(|| {
                        AppError::internal("a base object has fewer block hashes than blocks")
                    })?;
                    self.blocks.push(*hash);
                }
                None => {
                    let start = unread.map_or(self.done, |run| run.start);
                    unread = Some(start..stop);
                }
            }
            self.done = stop;
        }
        if let Some(run) = unread {
            self.read(run).await?;
        }
        let done = self.done;
        self.backlog
            .retain(|(at, segment)| at + segment.len() > done);
        Ok(())
    }

    /// Reads the copied result bytes of `range` from the base and hashes them: one ranged
    /// read per stretch of the base, copies that continue each other joined.
    async fn read(&mut self, range: Range<u64>) -> AppResult<()> {
        let mut sources: Vec<Range<u64>> = Vec::new();
        for (at, segment) in &self.backlog {
            let Segment::Copy { offset, len } = *segment else {
                continue;
            };
            let (from, to) = (range.start.max(*at), range.end.min(at + len));
            if from >= to {
                continue;
            }
            let source = offset + (from - at)..offset + (to - at);
            match sources.last_mut() {
                Some(last) if last.end == source.start => last.end = source.end,
                _ => sources.push(source),
            }
        }
        for source in sources {
            let mut bytes = self.base.read(source);
            while let Some(chunk) = bytes.next().await {
                self.feed(&chunk?);
            }
        }
        Ok(())
    }

    fn feed(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let room = usize_of(BLOCK_BYTES - self.current_len).unwrap_or(usize::MAX);
            let (now, later) = data.split_at(room.min(data.len()));
            self.current.update(now);
            self.current_len += now.len() as u64;
            if self.current_len == BLOCK_BYTES {
                self.close_block();
            }
            data = later;
        }
    }

    fn close_block(&mut self) {
        let digest = std::mem::take(&mut self.current).finalize();
        self.blocks.push(digest.into());
        self.current_len = 0;
    }
}

fn usize_of(value: u64) -> AppResult<usize> {
    usize::try_from(value).map_err(|_| AppError::internal("a block index does not fit usize"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: u64 = BLOCK_BYTES;

    fn copy(offset: u64, len: u64) -> Segment {
        Segment::Copy { offset, len }
    }

    #[test]
    fn aligned_unshifted_block_reuses_the_base_hash() {
        let segments = [(0, copy(0, 3 * BLOCK))];
        assert_eq!(reusable_base_block(1, &segments, 3 * BLOCK), Some(1));
        // A whole base block copied elsewhere in the result is still that block.
        let moved = [(0, copy(2 * BLOCK, BLOCK)), (BLOCK, copy(0, BLOCK))];
        assert_eq!(reusable_base_block(0, &moved, 3 * BLOCK), Some(2));
        assert_eq!(reusable_base_block(1, &moved, 3 * BLOCK), Some(0));
    }

    #[test]
    fn shifted_block_is_rehashed() {
        let inserted = [(0, Segment::Literal(10)), (10, copy(0, 3 * BLOCK))];
        assert_eq!(reusable_base_block(1, &inserted, 3 * BLOCK), None);
        let unaligned_source = [(0, copy(5, 2 * BLOCK))];
        assert_eq!(reusable_base_block(0, &unaligned_source, 3 * BLOCK), None);
        let two_copies = [(0, copy(0, BLOCK / 2)), (BLOCK / 2, copy(BLOCK / 2, BLOCK))];
        assert_eq!(reusable_base_block(0, &two_copies, 3 * BLOCK), None);
        let literal = [(0, Segment::Literal(2 * BLOCK))];
        assert_eq!(reusable_base_block(0, &literal, 3 * BLOCK), None);
    }

    #[test]
    fn last_block_reused_only_at_equal_length() {
        let base_len = 2 * BLOCK + BLOCK / 2;
        let unchanged = [(0, copy(0, base_len))];
        assert_eq!(reusable_base_block(2, &unchanged, base_len), Some(2));
        let appended = [(0, copy(0, base_len)), (base_len, Segment::Literal(1))];
        assert_eq!(reusable_base_block(2, &appended, base_len), None);
        assert_eq!(reusable_base_block(1, &appended, base_len), Some(1));
        let cut = [(0, copy(0, base_len - 1))];
        assert_eq!(reusable_base_block(2, &cut, base_len), None);
        // A whole base block ending the result where the base's last block is short.
        let full_block_last = [(0, copy(BLOCK, BLOCK))];
        assert_eq!(reusable_base_block(0, &full_block_last, base_len), Some(1));
        let short_block_as_full = [(0, copy(2 * BLOCK, BLOCK / 2)), (BLOCK / 2, copy(0, 1))];
        assert_eq!(reusable_base_block(0, &short_block_as_full, base_len), None);
    }
}
