//! Which blocks of a delta's result keep their base chunk (chunked storage spec §3, "A delta
//! write"). Output block i keeps base chunk i, with its id and block hash, only when the
//! delta's copies cover exactly base block i at the same position. That is decided from the
//! copy commands alone, by reference to the base the delta names, never by comparing
//! hashes; a base block copied to another position is built like any other block. Kept to
//! the commands, so it is pure: the builder (`chunks::build`) reads and writes.

use std::ops::Range;

use bytes::Bytes;
use mindmount_proto::content_hash::BLOCK_BYTES;

use super::apply::Span;

/// What the builder does next for the result, in output order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockStep {
    /// The next block is base block `.0`, at the same position: it keeps that chunk.
    Keep(u64),
    /// Bytes of the base, next in the block being built.
    Copy(Range<u64>),
    /// Bytes from the delta body, next in the block being built.
    Literal(Bytes),
    /// The block being built is whole: the result ends here or the next block starts.
    Close,
}

/// Cuts the result's spans at block boundaries and gives each block's steps. A block's first
/// copy, when it starts at the block's own position in the base, is held back (as a range,
/// no bytes) until the block is decided: whole and that one copy (`Keep`), or more follows.
pub struct BlockPlanner {
    base_size: u64,
    /// Result bytes planned so far.
    at: u64,
    /// The block's only copy so far, at the block's own position in the base.
    candidate: Option<Range<u64>>,
}

impl BlockPlanner {
    pub fn new(base_size: u64) -> Self {
        Self {
            base_size,
            at: 0,
            candidate: None,
        }
    }

    /// The steps of `span`, next in the result, appended to `steps`.
    pub fn span(&mut self, mut span: Span, steps: &mut Vec<BlockStep>) {
        loop {
            let len = span_len(&span);
            if len == 0 {
                return;
            }
            let block_end = (self.at / BLOCK_BYTES + 1) * BLOCK_BYTES;
            let (piece, rest) = split(span, len.min(block_end - self.at));
            self.place(piece, steps);
            if self.at == block_end {
                self.close(steps);
            }
            span = rest;
        }
    }

    /// The result ended: the steps that close its last block.
    pub fn finish(mut self, steps: &mut Vec<BlockStep>) {
        if !self.at.is_multiple_of(BLOCK_BYTES) {
            self.close(steps);
        }
    }

    /// `piece` lies within the current block.
    fn place(&mut self, piece: Span, steps: &mut Vec<BlockStep>) {
        let block_start = self.at.is_multiple_of(BLOCK_BYTES);
        let len = span_len(&piece);
        match piece {
            Span::Copy(range) if block_start && range.start == self.at => {
                self.candidate = Some(range);
            }
            piece => {
                if let Some(candidate) = self.candidate.take() {
                    steps.push(BlockStep::Copy(candidate));
                }
                steps.push(match piece {
                    Span::Copy(range) => BlockStep::Copy(range),
                    Span::Literal(bytes) => BlockStep::Literal(bytes),
                });
            }
        }
        self.at += len;
    }

    /// The block that ends at `at` is whole.
    fn close(&mut self, steps: &mut Vec<BlockStep>) {
        let block = (self.at - 1) / BLOCK_BYTES;
        match self.candidate.take() {
            Some(range) if range == self.base_block(block) => {
                steps.push(BlockStep::Keep(block));
                return;
            }
            Some(range) => steps.push(BlockStep::Copy(range)),
            None => {}
        }
        steps.push(BlockStep::Close);
    }

    /// The bytes base block `block` holds.
    fn base_block(&self, block: u64) -> Range<u64> {
        let start = block * BLOCK_BYTES;
        start..(start + BLOCK_BYTES).min(self.base_size)
    }
}

fn span_len(span: &Span) -> u64 {
    match span {
        Span::Copy(range) => range.end - range.start,
        Span::Literal(bytes) => bytes.len() as u64,
    }
}

/// `span` cut after `len` bytes.
fn split(span: Span, len: u64) -> (Span, Span) {
    match span {
        Span::Copy(range) => {
            let cut = range.start + len;
            (Span::Copy(range.start..cut), Span::Copy(cut..range.end))
        }
        Span::Literal(mut bytes) => {
            let head = bytes.split_to(usize::try_from(len).unwrap_or(usize::MAX));
            (Span::Literal(head), Span::Literal(bytes))
        }
    }
}

#[cfg(test)]
mod tests {
    use mindmount_proto::content_hash::{BlockHashes, ContentHasher, hash_block};
    use rand::rngs::StdRng;
    use rand::{RngExt, SeedableRng};

    use super::*;
    use BlockStep::{Close, Copy, Keep, Literal};

    const BLOCK: u64 = BLOCK_BYTES;
    /// Seeds of the random test: each builds about 20 MiB of result.
    const RANDOM_SEEDS: u64 = 16;

    fn copy(range: Range<u64>) -> Span {
        Span::Copy(range)
    }

    fn literal(len: usize) -> Span {
        Span::Literal(Bytes::from(vec![7u8; len]))
    }

    fn plan(base_size: u64, spans: Vec<Span>) -> Vec<BlockStep> {
        let mut planner = BlockPlanner::new(base_size);
        let mut steps = Vec::new();
        for span in spans {
            planner.span(span, &mut steps);
        }
        planner.finish(&mut steps);
        steps
    }

    fn kept(steps: &[BlockStep]) -> Vec<u64> {
        steps
            .iter()
            .filter_map(|step| match step {
                Keep(block) => Some(*block),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn an_unchanged_base_keeps_every_block() {
        let size = 2 * BLOCK + BLOCK / 2;
        assert_eq!(plan(size, vec![copy(0..size)]), [Keep(0), Keep(1), Keep(2)]);
    }

    #[test]
    fn an_append_builds_the_last_block_and_the_new_ones() {
        let size = 2 * BLOCK + BLOCK / 2;
        let steps = plan(size, vec![copy(0..size), literal(10)]);
        assert_eq!(steps[..3], [Keep(0), Keep(1), Copy(2 * BLOCK..size)]);
        assert!(matches!(&steps[3], Literal(bytes) if bytes.len() == 10));
        assert_eq!(steps[4], Close);
        assert_eq!(steps.len(), 5);
    }

    #[test]
    fn a_block_at_another_position_is_built() {
        let size = 3 * BLOCK;
        let moved = vec![copy(2 * BLOCK..3 * BLOCK), copy(0..BLOCK)];
        assert_eq!(
            plan(size, moved),
            [Copy(2 * BLOCK..3 * BLOCK), Close, Copy(0..BLOCK), Close]
        );
        let shifted = plan(size, vec![literal(10), copy(0..size)]);
        assert_eq!(kept(&shifted), Vec::<u64>::new());
        // The base's whole block 1 as the result's only block.
        assert_eq!(
            plan(size + 5, vec![copy(BLOCK..2 * BLOCK)]),
            [Copy(BLOCK..2 * BLOCK), Close]
        );
    }

    #[test]
    fn a_block_partly_copied_is_built() {
        let size = 2 * BLOCK + BLOCK / 2;
        // The result ends inside base block 2, and inside base block 1.
        let cut = plan(size, vec![copy(0..size - 1)]);
        assert_eq!(cut, [Keep(0), Keep(1), Copy(2 * BLOCK..size - 1), Close]);
        let cut = plan(size, vec![copy(0..BLOCK + 9)]);
        assert_eq!(cut, [Keep(0), Copy(BLOCK..BLOCK + 9), Close]);
        // Two copies that make up block 0 are not one copy of it: the delta reader joins
        // copies that continue each other, so a delta that sends them apart is built.
        let split = plan(size, vec![copy(0..100), copy(100..BLOCK)]);
        assert_eq!(split, [Copy(0..100), Copy(100..BLOCK), Close]);
        // A literal at the end of an otherwise copied block.
        let steps = plan(size, vec![copy(0..BLOCK - 1), literal(1)]);
        assert_eq!(steps[0], Copy(0..BLOCK - 1));
        assert_eq!(kept(&steps), Vec::<u64>::new());
    }

    #[test]
    fn an_empty_result_has_no_steps() {
        assert_eq!(plan(BLOCK, Vec::new()), []);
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

    /// With probability `chance`, a literal up to the result's next block boundary (`total`
    /// long so far); its length.
    fn align(rng: &mut StdRng, spans: &mut Vec<Span>, total: u64, chance: f64) -> u64 {
        let pad = (BLOCK - total % BLOCK) % BLOCK;
        if pad == 0 || !rng.random_bool(chance) {
            return 0;
        }
        let bytes = pseudo_random_bytes(pad, rng.random());
        spans.push(Span::Literal(Bytes::from(bytes)));
        pad
    }

    /// A random result: whole base blocks at their own position or another, copies around
    /// block boundaries (the base's short last block included), literals of every size, and
    /// sometimes a cut inside a copy at the end. Copies that continue each other are joined,
    /// as the delta reader joins them.
    fn random_spans(rng: &mut StdRng, base_len: u64) -> Vec<Span> {
        let blocks = base_len / BLOCK;
        let mut spans = Vec::new();
        let mut total = 0;
        while total < 4 * BLOCK {
            let span = match rng.random_range(0..4) {
                0 => {
                    total += align(rng, &mut spans, total, 0.75);
                    let block = if rng.random_bool(0.5) {
                        total / BLOCK
                    } else {
                        rng.random_range(0..=blocks)
                    }
                    .min(blocks);
                    let offset = block * BLOCK;
                    copy(offset..offset + BLOCK.min(base_len - offset))
                }
                1 => {
                    total += align(rng, &mut spans, total, 0.5);
                    let offset = near_a_boundary(rng, blocks).min(base_len - 1);
                    let len = near_a_boundary(rng, 2).clamp(1, base_len - offset);
                    copy(offset..offset + len)
                }
                _ => {
                    let len = [1, 10, 4096, BLOCK - 1, BLOCK + 3][rng.random_range(0..5)];
                    Span::Literal(Bytes::from(pseudo_random_bytes(len, rng.random())))
                }
            };
            total += span_len(&span);
            spans.push(span);
        }
        if rng.random_bool(0.5) {
            align(rng, &mut spans, total, 1.0);
            let offset = rng.random_range(0..=blocks) * BLOCK;
            let len = rng.random_range(1..=BLOCK.min(base_len - offset));
            spans.push(copy(offset..offset + len));
        }
        join_copies(spans)
    }

    fn join_copies(spans: Vec<Span>) -> Vec<Span> {
        let mut joined: Vec<Span> = Vec::new();
        for span in spans {
            if let (Some(Span::Copy(last)), Span::Copy(next)) = (joined.last_mut(), &span)
                && last.end == next.start
            {
                last.end = next.end;
                continue;
            }
            joined.push(span);
        }
        joined
    }

    fn slice(bytes: &[u8], range: Range<u64>) -> &[u8] {
        &bytes[usize::try_from(range.start).unwrap()..usize::try_from(range.end).unwrap()]
    }

    /// Replays the steps as the builder does: the result and its block hashes, a kept block
    /// taking the base block's stored hash. Checks that every block but the last is whole and
    /// that a kept block is the base block at the same position.
    fn replay(
        base: &[u8],
        base_blocks: &BlockHashes,
        steps: &[BlockStep],
    ) -> (Vec<u8>, BlockHashes) {
        let base_len = base.len() as u64;
        let mut result = Vec::new();
        let mut block = Vec::new();
        let mut blocks = BlockHashes::default();
        for (at, step) in steps.iter().enumerate() {
            match step {
                Keep(index) => {
                    assert!(block.is_empty(), "a kept block amid a built one");
                    assert_eq!(
                        result.len() as u64,
                        index * BLOCK,
                        "kept at another position"
                    );
                    let start = index * BLOCK;
                    result.extend_from_slice(slice(base, start..(start + BLOCK).min(base_len)));
                    blocks.push(*base_blocks.get(usize::try_from(*index).unwrap()).unwrap());
                }
                Copy(range) => block.extend_from_slice(slice(base, range.clone())),
                Literal(bytes) => block.extend_from_slice(bytes),
                Close => {
                    assert!(!block.is_empty() && block.len() as u64 <= BLOCK);
                    result.extend_from_slice(&block);
                    blocks.push(hash_block(&block));
                    block.clear();
                }
            }
            if matches!(step, Keep(_) | Close) && at + 1 < steps.len() {
                assert!(
                    (result.len() as u64).is_multiple_of(BLOCK),
                    "a short block amid the result"
                );
            }
        }
        assert!(block.is_empty(), "a block left open");
        (result, blocks)
    }

    /// The planned result of a random delta is the delta applied, its block hashes are the
    /// content hash's, and every kept block is the base block at its own position.
    #[test]
    fn a_planned_result_equals_the_delta_applied() {
        let mut kept_any = false;
        for seed in 0..RANDOM_SEEDS {
            let mut rng = StdRng::seed_from_u64(seed);
            let base_len = 3 * BLOCK + rng.random_range(1..BLOCK);
            let base = pseudo_random_bytes(base_len, rng.random());
            let mut base_hasher = ContentHasher::new();
            base_hasher.update(&base);
            let (_, base_blocks) = base_hasher.finish();
            let spans = random_spans(&mut rng, base_len);
            let mut expected = Vec::new();
            for span in &spans {
                match span {
                    Span::Copy(range) => expected.extend_from_slice(slice(&base, range.clone())),
                    Span::Literal(bytes) => expected.extend_from_slice(bytes),
                }
            }

            let steps = plan(base_len, spans);
            kept_any |= !kept(&steps).is_empty();
            let (result, blocks) = replay(&base, &base_blocks, &steps);
            assert!(result == expected, "seed {seed}: the result differs");
            let mut hasher = ContentHasher::new();
            hasher.update(&expected);
            let (_, expected_blocks) = hasher.finish();
            assert_eq!(blocks, expected_blocks, "seed {seed}: block hashes");
        }
        assert!(kept_any, "no seed kept a block");
    }
}
