//! The Dropbox content hash: SHA-256 of each 4 MiB block, then SHA-256 of the concatenated
//! raw digests. It is the file's identity everywhere (server, mount, CLI). It is built from
//! per-block hashes so a change confined to some blocks needs only those blocks rehashed;
//! the block hashes are stored packed next to every object.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

/// The size of one hashed block, fixed by the Dropbox algorithm.
pub const BLOCK_BYTES: u64 = 4_194_304;
/// `BLOCK_BYTES` as an in-memory length.
const BLOCK_LEN: usize = 4_194_304;

const DIGEST_BYTES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseHashError {
    #[error("a content hash is 64 lowercase hex characters")]
    BadHex,
    #[error("packed block hashes must be a multiple of 32 bytes, got {0}")]
    BadPackedLength(usize),
}

/// The content hash of a whole file. It differs from `sha256sum` of the file for any content
/// longer than one block (and for any non-empty content, since the block digests are hashed again).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(transparent))]
pub struct ContentHash([u8; DIGEST_BYTES]);

impl ContentHash {
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    /// Lowercase hex only, so one hash has one spelling on the wire and in headers.
    pub fn from_hex(text: &str) -> Result<Self, ParseHashError> {
        let is_lowercase = !text.bytes().any(|byte| byte.is_ascii_uppercase());
        let mut digest = [0u8; DIGEST_BYTES];
        if !is_lowercase || hex::decode_to_slice(text, &mut digest).is_err() {
            return Err(ParseHashError::BadHex);
        }
        Ok(Self(digest))
    }

    pub fn as_bytes(&self) -> &[u8; DIGEST_BYTES] {
        &self.0
    }
}

impl From<[u8; DIGEST_BYTES]> for ContentHash {
    fn from(digest: [u8; DIGEST_BYTES]) -> Self {
        Self(digest)
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ContentHash({})", self.to_hex())
    }
}

impl Serialize for ContentHash {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for ContentHash {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::from_hex(&text).map_err(serde::de::Error::custom)
    }
}

/// The SHA-256 of each block of a file, in order. Stored packed (32 bytes per block).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockHashes(Vec<[u8; DIGEST_BYTES]>);

impl BlockHashes {
    pub fn from_packed(packed: &[u8]) -> Result<Self, ParseHashError> {
        let (blocks, rest) = packed.as_chunks::<DIGEST_BYTES>();
        if !rest.is_empty() {
            return Err(ParseHashError::BadPackedLength(packed.len()));
        }
        Ok(Self(blocks.to_vec()))
    }

    pub fn to_packed(&self) -> Vec<u8> {
        self.0.concat()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<&[u8; DIGEST_BYTES]> {
        self.0.get(index)
    }

    /// Replaces one block's hash; the block must exist (a longer file grows with `push`).
    pub fn set(&mut self, index: usize, hash: [u8; DIGEST_BYTES]) {
        self.0[index] = hash;
    }

    pub fn truncate(&mut self, len: usize) {
        self.0.truncate(len);
    }

    pub fn push(&mut self, hash: [u8; DIGEST_BYTES]) {
        self.0.push(hash);
    }
}

/// The hash of one whole block's bytes. A streaming caller that cannot hold a block in memory
/// rehashes it with a `ContentHasher` instead and takes its single block hash.
pub fn hash_block(bytes: &[u8]) -> [u8; DIGEST_BYTES] {
    Sha256::digest(bytes).into()
}

/// Empty content has no blocks, so its hash is SHA-256 of nothing, as Dropbox defines it.
pub fn combine(blocks: &BlockHashes) -> ContentHash {
    let mut outer = Sha256::new();
    blocks.0.iter().for_each(|hash| outer.update(hash));
    ContentHash(outer.finalize().into())
}

/// Hashes a stream of any chunking, one block at a time, so memory stays one digest state.
pub struct ContentHasher {
    blocks: BlockHashes,
    current: Sha256,
    current_len: usize,
}

impl ContentHasher {
    pub fn new() -> Self {
        Self {
            blocks: BlockHashes::default(),
            current: Sha256::new(),
            current_len: 0,
        }
    }

    pub fn update(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let room = BLOCK_LEN - self.current_len;
            let (now, later) = bytes.split_at(room.min(bytes.len()));
            self.current.update(now);
            self.current_len += now.len();
            bytes = later;
            if self.current_len == BLOCK_LEN {
                self.close_block();
            }
        }
    }

    pub fn finish(mut self) -> (ContentHash, BlockHashes) {
        if self.current_len > 0 {
            self.close_block();
        }
        (combine(&self.blocks), self.blocks)
    }

    fn close_block(&mut self) {
        let digest = std::mem::take(&mut self.current).finalize();
        self.blocks.push(digest.into());
        self.current_len = 0;
    }
}

impl Default for ContentHasher {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use rand::rngs::StdRng;
    use rand::{RngExt, SeedableRng};

    use super::*;

    #[test]
    fn block_len_is_block_bytes() {
        assert_eq!(u64::try_from(BLOCK_LEN).unwrap(), BLOCK_BYTES);
    }

    fn hash_of(bytes: &[u8]) -> ContentHash {
        let mut hasher = ContentHasher::new();
        hasher.update(bytes);
        hasher.finish().0
    }

    fn repeated_a(count: usize) -> Vec<u8> {
        vec![b'A'; count]
    }

    #[test]
    fn empty_is_sha256_of_nothing() {
        assert_eq!(
            hash_of(b"").to_hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn rclone_vectors() {
        let vectors = [
            (
                1,
                "1cd6ef71e6e0ff46ad2609d403dc3fee244417089aa4461245a4e4fe23a55e42",
            ),
            (
                4_194_304,
                "d4d63bac5b866c71620185392a8a6218ac1092454a2d16f820363b69852befa3",
            ),
            (
                4_194_305,
                "8f553da8d00d0bf509d8470e242888be33019c20c0544811f5b2b89e98360b92",
            ),
            (
                8_388_608,
                "e08b3ba1f538804075c5f939accdeaa9efc7b5c01865c94a41e78ca6550a88e7",
            ),
        ];
        for (count, expected) in vectors {
            assert_eq!(
                hash_of(&repeated_a(count)).to_hex(),
                expected,
                "{count} bytes"
            );
        }
    }

    #[test]
    fn chunking_does_not_change_the_hash() {
        let mut rng = StdRng::seed_from_u64(7);
        let data: Vec<u8> = (0..9_000_000).map(|_| rng.random()).collect();
        let mut whole = ContentHasher::new();
        whole.update(&data);
        let expected = whole.finish();

        for chunk_size in [1usize << 20, 4_194_303, 4_194_304, 4_194_305] {
            let mut hasher = ContentHasher::new();
            data.chunks(chunk_size)
                .for_each(|piece| hasher.update(piece));
            assert_eq!(hasher.finish(), expected, "chunk size {chunk_size}");
        }

        let mut hasher = ContentHasher::new();
        let mut rest = &data[..];
        while !rest.is_empty() {
            let take = rng.random_range(1..=2_000_000).min(rest.len());
            hasher.update(&rest[..take]);
            rest = &rest[take..];
        }
        assert_eq!(hasher.finish(), expected, "random chunks");

        let mut hasher = ContentHasher::new();
        data[..3000].iter().for_each(|byte| hasher.update(&[*byte]));
        hasher.update(&data[3000..]);
        assert_eq!(hasher.finish(), expected, "one-byte head");
    }

    #[test]
    fn combine_of_finished_blocks_equals_finish() {
        let mut rng = StdRng::seed_from_u64(11);
        let data: Vec<u8> = (0..9_000_000).map(|_| rng.random()).collect();
        let mut hasher = ContentHasher::new();
        hasher.update(&data);
        let (hash, blocks) = hasher.finish();
        assert_eq!(blocks.len(), 3);
        assert_eq!(combine(&blocks), hash);
        assert_eq!(blocks.get(0), Some(&hash_block(&data[..BLOCK_LEN])));
        assert_eq!(blocks.get(3), None);
    }

    #[test]
    fn replacing_one_block_hash_matches_rehashing_everything() {
        let mut data = vec![1u8; 10_000_000];
        let mut hasher = ContentHasher::new();
        hasher.update(&data);
        let (_, mut blocks) = hasher.finish();
        data[5_000_000] = 9;
        blocks.set(1, hash_block(&data[BLOCK_LEN..2 * BLOCK_LEN]));
        assert_eq!(combine(&blocks), hash_of(&data));
        blocks.truncate(2);
        blocks.push(hash_block(&data[2 * BLOCK_LEN..]));
        assert_eq!(combine(&blocks), hash_of(&data));
    }

    #[test]
    fn packed_round_trip_and_bad_length_refused() {
        let mut blocks = BlockHashes::default();
        blocks.push([1; 32]);
        blocks.push([2; 32]);
        let packed = blocks.to_packed();
        assert_eq!(packed.len(), 64);
        assert_eq!(BlockHashes::from_packed(&packed).unwrap(), blocks);
        assert!(BlockHashes::from_packed(&packed[..63]).is_err());
        assert_eq!(BlockHashes::from_packed(&[]).unwrap().len(), 0);
    }

    #[test]
    fn hex_round_trip_serde_and_refusals() {
        let hash = hash_of(b"hello");
        assert_eq!(ContentHash::from_hex(&hash.to_hex()).unwrap(), hash);
        assert_eq!(hash.to_string(), hash.to_hex());
        let json = serde_json::to_string(&hash).unwrap();
        assert_eq!(json, format!("\"{}\"", hash.to_hex()));
        assert_eq!(serde_json::from_str::<ContentHash>(&json).unwrap(), hash);
        assert!(ContentHash::from_hex("abcd").is_err());
        assert!(ContentHash::from_hex(&"zz".repeat(32)).is_err());
        assert!(
            ContentHash::from_hex(&"AB".repeat(32)).is_err(),
            "uppercase refused"
        );
    }
}
