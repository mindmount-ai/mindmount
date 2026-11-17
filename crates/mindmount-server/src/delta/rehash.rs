//! The block hashes of a delta's result (large-file writes spec, "Rehash"). A result block
//! that is exactly a base block keeps the base block's stored hash; every other block is
//! hashed from its bytes: the bytes the server holds, and ranged reads of the base for the
//! copies it must hash.

use std::ops::Range;

use futures::StreamExt;
use mindmount_proto::content_hash::{BLOCK_BYTES, BlockHashes, ContentHash, combine};
use sha2::Digest;

use super::apply::BaseSource;
use crate::chunks::manifest::Manifest;
use crate::error::{AppError, AppResult};

/// A stretch of the result, as the delta makes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Segment {
    /// Bytes of the base at `offset`.
    Copy { offset: u64, len: u64 },
    /// Literal bytes from the delta body, `len` of them.
    Literal(u64),
}

impl Segment {
    pub fn len(&self) -> u64 {
        match *self {
            Self::Copy { len, .. } | Self::Literal(len) => len,
        }
    }
}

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
    pub(super) fn new(base: BaseSource, manifest: &Manifest) -> Self {
        Self {
            base,
            base_blocks: manifest.blocks.clone(),
            base_len: manifest.size,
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
    use bytes::Bytes;
    use mindmount_proto::content_hash::ContentHasher;
    use rand::rngs::StdRng;
    use rand::{RngExt, SeedableRng};

    use super::*;

    const BLOCK: u64 = BLOCK_BYTES;
    /// Seeds of the random rehash test: each builds about 20 MiB of result.
    const RANDOM_SEEDS: u64 = 16;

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

    /// Bytes that differ from block to block, so a moved block is not equal to the one it
    /// replaces.
    fn pseudo_random_bytes(len: u64, seed: u64) -> Vec<u8> {
        let mut state = seed | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            })
            .collect()
    }

    /// An offset or length near a block boundary: on it, just before or just after it.
    fn near_a_boundary(rng: &mut StdRng, blocks: u64) -> u64 {
        let boundary = rng.random_range(0..=blocks) * BLOCK;
        let shift = [0, 1, 4095, 4096, BLOCK / 2][rng.random_range(0..5)];
        if rng.random_bool(0.5) {
            boundary + shift
        } else {
            boundary.saturating_sub(shift)
        }
    }

    /// One part of a random result: a copy of the base, or bytes the server holds.
    enum Step {
        Copy { offset: u64, len: u64 },
        Bytes(Vec<u8>),
    }

    /// With probability `chance`, literal bytes up to the next block boundary of the result
    /// (`total` long so far), where a copy's hash can be reused; their length.
    fn align(rng: &mut StdRng, steps: &mut Vec<Step>, total: u64, chance: f64) -> u64 {
        let pad = (BLOCK - total % BLOCK) % BLOCK;
        if pad == 0 || !rng.random_bool(chance) {
            return 0;
        }
        steps.push(Step::Bytes(pseudo_random_bytes(pad, rng.random())));
        pad
    }

    /// A random result: whole base blocks moved, copies around block boundaries (the base's
    /// short last block included), literals of every size, copied bytes the server holds (an
    /// upload part's base piece), and sometimes a cut inside an aligned copy at the end.
    fn random_steps(rng: &mut StdRng, base: &[u8]) -> Vec<Step> {
        let base_len = base.len() as u64;
        let blocks = base_len / BLOCK;
        let mut steps = Vec::new();
        let mut total = 0;
        while total < 4 * BLOCK {
            let step = match rng.random_range(0..4) {
                0 => {
                    total += align(rng, &mut steps, total, 0.75);
                    // The base's short last block half of the time.
                    let block = if rng.random_bool(0.5) {
                        blocks
                    } else {
                        rng.random_range(0..blocks)
                    };
                    let offset = block * BLOCK;
                    Step::Copy {
                        offset,
                        len: BLOCK.min(base_len - offset),
                    }
                }
                1 => {
                    total += align(rng, &mut steps, total, 0.5);
                    let offset = near_a_boundary(rng, blocks).min(base_len - 1);
                    let len = near_a_boundary(rng, 2).clamp(1, base_len - offset);
                    Step::Copy { offset, len }
                }
                2 => {
                    let len = [1, 10, 4096, BLOCK - 1, BLOCK + 3][rng.random_range(0..5)];
                    Step::Bytes(pseudo_random_bytes(len, rng.random()))
                }
                _ => {
                    let offset = rng.random_range(0..base_len);
                    let len = rng.random_range(1..=BLOCK).min(base_len - offset);
                    let range = usize_of(offset).unwrap()..usize_of(offset + len).unwrap();
                    Step::Bytes(base[range].to_vec())
                }
            };
            total += match &step {
                Step::Copy { len, .. } => *len,
                Step::Bytes(bytes) => bytes.len() as u64,
            };
            steps.push(step);
        }
        if rng.random_bool(0.5) {
            // A cut: the result ends inside a copy of a base block, both aligned.
            align(rng, &mut steps, total, 1.0);
            let offset = rng.random_range(0..=blocks) * BLOCK;
            let len = rng.random_range(1..=BLOCK.min(base_len - offset));
            steps.push(Step::Copy { offset, len });
        }
        steps
    }

    /// The rehash of a random delta result equals the content hash and block hashes of
    /// its bytes hashed from scratch.
    #[tokio::test]
    async fn rehash_equals_hashing_the_result() {
        for seed in 0..RANDOM_SEEDS {
            let mut rng = StdRng::seed_from_u64(seed);
            let base_len = 3 * BLOCK + rng.random_range(1..BLOCK);
            let base = pseudo_random_bytes(base_len, rng.random());
            let mut base_hasher = ContentHasher::new();
            base_hasher.update(&base);
            let (_, base_blocks) = base_hasher.finish();
            let manifest = Manifest {
                ids: Vec::new(),
                blocks: base_blocks,
                size: base_len,
            };
            let mut rehasher =
                Rehasher::new(BaseSource::Inline(Bytes::from(base.clone())), &manifest);
            let mut result = Vec::new();
            for step in random_steps(&mut rng, &base) {
                match step {
                    Step::Copy { offset, len } => {
                        let range = usize_of(offset).unwrap()..usize_of(offset + len).unwrap();
                        result.extend_from_slice(&base[range]);
                        rehasher.copy(offset, len).await.unwrap();
                    }
                    Step::Bytes(bytes) => {
                        result.extend_from_slice(&bytes);
                        let mut rest = &bytes[..];
                        while !rest.is_empty() {
                            let take = rng.random_range(1..=rest.len());
                            let (now, later) = rest.split_at(take);
                            rehasher.bytes(now).await.unwrap();
                            rest = later;
                        }
                    }
                }
            }
            let mut expected = ContentHasher::new();
            expected.update(&result);
            let (expected_hash, expected_blocks) = expected.finish();
            let (hash, blocks) = rehasher.finish().await.unwrap();
            assert_eq!(blocks, expected_blocks, "seed {seed}: block hashes");
            assert_eq!(hash, expected_hash, "seed {seed}: content hash");
        }
    }
}
