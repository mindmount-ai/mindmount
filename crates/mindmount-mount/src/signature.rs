//! A librsync signature built from chunks of any size.
//!
//! `fast_rsync` signs one slice, but the mount reads a cached base chunk by chunk. A signature
//! is a fixed header followed by one entry per block, so the entries of consecutive whole-block
//! batches join into the bytes one call over the whole base would give. Only a partial block is
//! kept between pushes, which bounds the memory to one block.

use fast_rsync::{Signature, SignatureOptions};

/// The strong hash bytes kept per block; 8 of MD4's 16 keep the signature small and still make
/// a false block match negligible, as the delta is verified by the content hash at commit.
pub(crate) const SIGNATURE_CRYPTO_HASH_BYTES: u32 = 8;

const MIN_BLOCK_SIZE: u64 = 4096;
/// A base is signed into about this many blocks at most, so the signature stays small.
const TARGET_MAX_BLOCKS: u64 = 1_000_000;
/// Magic, block size and strong hash size, each 4 bytes.
const HEADER_BYTES: usize = 12;

/// The block size for a base of `len` bytes: `max(4096, ceil(len / 1_000_000))` rounded up to a
/// power of two.
pub(crate) fn block_size_for(len: u64) -> u32 {
    let wanted = len.div_ceil(TARGET_MAX_BLOCKS).max(MIN_BLOCK_SIZE);
    u32::try_from(wanted.next_power_of_two()).expect("a file limit keeps the block size in u32")
}

pub(crate) struct SignatureBuilder {
    block_size: usize,
    options: SignatureOptions,
    /// The header and the entries so far; empty until the first batch.
    bytes: Vec<u8>,
    /// Fewer than `block_size` bytes waiting for the rest of their block.
    partial: Vec<u8>,
}

impl SignatureBuilder {
    pub(crate) fn new(block_size: u32) -> Self {
        Self {
            block_size: block_size as usize,
            options: SignatureOptions {
                block_size,
                crypto_hash_size: SIGNATURE_CRYPTO_HASH_BYTES,
            },
            bytes: Vec::new(),
            partial: Vec::new(),
        }
    }

    /// Adds the next bytes of the base; any chunking gives the same signature.
    pub(crate) fn push(&mut self, mut bytes: &[u8]) {
        if !self.partial.is_empty() {
            let missing = self.block_size - self.partial.len();
            let take = missing.min(bytes.len());
            self.partial.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            if self.partial.len() < self.block_size {
                return;
            }
            let block = std::mem::take(&mut self.partial);
            self.append(&block);
        }
        let whole = bytes.len() - bytes.len() % self.block_size;
        if whole > 0 {
            self.append(&bytes[..whole]);
        }
        self.partial.extend_from_slice(&bytes[whole..]);
    }

    pub(crate) fn finish(mut self) -> Signature {
        let last = std::mem::take(&mut self.partial);
        if !last.is_empty() || self.bytes.is_empty() {
            self.append(&last);
        }
        Signature::deserialize(self.bytes).expect("joined batch signatures are well formed")
    }

    fn append(&mut self, batch: &[u8]) {
        let signature = Signature::calculate(batch, self.options);
        let serialized = signature.serialized();
        if self.bytes.is_empty() {
            self.bytes.extend_from_slice(serialized);
        } else {
            self.bytes.extend_from_slice(&serialized[HEADER_BYTES..]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_random(len: usize) -> Vec<u8> {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            })
            .collect()
    }

    fn build(data: &[u8], piece: usize, block_size: u32) -> Signature {
        let mut builder = SignatureBuilder::new(block_size);
        for part in data.chunks(piece) {
            builder.push(part);
        }
        builder.finish()
    }

    #[test]
    fn block_sizes() {
        assert_eq!(block_size_for(0), 4096);
        assert_eq!(block_size_for(200_000_000), 4096);
        assert_eq!(block_size_for(4_096_000_001), 8192);
        assert_eq!(block_size_for(4_096_000_000), 4096);
        assert_eq!(block_size_for(5 * 1024 * 1024 * 1024), 8192);
        assert_eq!(block_size_for(8_192_000_001), 16384);
    }

    #[test]
    fn builder_matches_one_slice() {
        let data = pseudo_random(9 * 1024 * 1024 + 123);
        for block_size in [4096, 8192] {
            let whole = Signature::calculate(
                &data,
                SignatureOptions {
                    block_size,
                    crypto_hash_size: SIGNATURE_CRYPTO_HASH_BYTES,
                },
            );
            for piece in [1024 * 1024, 3 * 1024 * 1024 + 7, 1] {
                let built = build(&data, piece, block_size);
                assert!(
                    built.serialized() == whole.serialized(),
                    "block size {block_size}, piece size {piece}"
                );
            }
        }
    }

    #[test]
    fn empty_base_matches_one_slice() {
        let whole = Signature::calculate(
            &[],
            SignatureOptions {
                block_size: 4096,
                crypto_hash_size: SIGNATURE_CRYPTO_HASH_BYTES,
            },
        );
        let built = SignatureBuilder::new(4096).finish();
        assert_eq!(built.serialized(), whole.serialized());
    }

    #[test]
    fn diff_against_built_signature_applies() {
        let old = pseudo_random(300_000);
        let mut new = old.clone();
        new[150_000..150_010].copy_from_slice(b"0123456789");
        new.extend_from_slice(b"tail");
        let signature = build(&old, 70_001, 4096);
        let mut delta = Vec::new();
        fast_rsync::diff(&signature.index(), &new, &mut delta).unwrap();
        let mut applied = Vec::new();
        fast_rsync::apply(&old, &delta, &mut applied).unwrap();
        assert_eq!(applied, new);
        assert!(
            delta.len() < 2 * 4096 + 1024,
            "delta of {} bytes",
            delta.len()
        );
    }
}
