//! Manifests of large files (chunked-storage spec, "6. The mount"): which chunk holds each
//! byte of a version, so its ranges are cached by (chunk id, range index). A version's
//! manifest is fetched once, at its first range or hole read, and kept in a bounded map with
//! those of this mount's last saves.

use std::sync::{Arc, Mutex};

use mindmount_proto::content_hash::BLOCK_BYTES;
use mindmount_proto::ids::{NodeId, Version};
use mindmount_proto::types::Manifest;

use crate::content::{ContentKey, RANGE_BYTES, RANGES_PER_CHUNK};
use crate::lru::Lru;

/// Manifests kept, the least recently used dropped first (about 28 KB for a 1 GiB file).
pub(crate) const MANIFESTS_KEPT: usize = 256;

/// A version of a file.
type VersionId = (NodeId, Version);

/// A version's manifest, or the fetch of it that every reader joins.
pub(crate) type ManifestSlot = tokio::sync::OnceCell<Arc<Manifest>>;

/// The kept manifests by version, behind one lock that is never held while another is taken.
#[derive(Default)]
pub(crate) struct Manifests {
    kept: Mutex<Lru<VersionId, Arc<ManifestSlot>>>,
}

impl Manifests {
    /// The version's slot: its manifest once fetched, else the fetch to join or start. A
    /// fetch that failed leaves the slot empty, so the next read tries again.
    pub fn slot(&self, node_id: NodeId, version: Version) -> Arc<ManifestSlot> {
        let key = (node_id, version);
        let mut kept = self.kept.lock().unwrap();
        if let Some(slot) = kept.touch(&key) {
            return Arc::clone(slot);
        }
        let slot = Arc::new(ManifestSlot::new());
        kept.insert(key, Arc::clone(&slot));
        trim(&mut kept, &key);
        slot
    }

    /// The version's manifest if it is kept, with no request.
    pub fn kept(&self, node_id: NodeId, version: Version) -> Option<Arc<Manifest>> {
        self.kept
            .lock()
            .unwrap()
            .touch(&(node_id, version))?
            .get()
            .cloned()
    }

    /// Keeps `manifest` as the version's (a save's answer carried it).
    pub fn insert(&self, node_id: NodeId, version: Version, manifest: Arc<Manifest>) {
        let key = (node_id, version);
        let slot = Arc::new(ManifestSlot::new_with(Some(manifest)));
        let mut kept = self.kept.lock().unwrap();
        kept.insert(key, slot);
        trim(&mut kept, &key);
    }
}

fn trim(kept: &mut Lru<VersionId, Arc<ManifestSlot>>, keep: &VersionId) {
    while kept.len() > MANIFESTS_KEPT {
        let Some(oldest) = kept.oldest_except(keep) else {
            return;
        };
        kept.remove(&oldest);
    }
}

/// Why a manifest cannot describe the version it was asked for. The mount and the server
/// ship together: a manifest of another chunk size is an error, never a second read path.
pub(crate) fn check(manifest: &Manifest, size: u64) -> Result<(), String> {
    if manifest.chunk_bytes != BLOCK_BYTES {
        return Err(format!(
            "the manifest's chunk_bytes is {}, expected {BLOCK_BYTES}",
            manifest.chunk_bytes
        ));
    }
    if manifest.size != size {
        return Err(format!(
            "the manifest's size is {}, expected {size}",
            manifest.size
        ));
    }
    let chunks = manifest.chunks.len() as u64;
    if chunks != 0 && chunks != size.div_ceil(BLOCK_BYTES) {
        return Err(format!(
            "the manifest lists {chunks} chunks for {size} bytes"
        ));
    }
    Ok(())
}

/// One cache unit of a version: its key, and the bytes `start..end` of the file it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Piece {
    pub key: ContentKey,
    pub start: u64,
    pub end: u64,
}

impl Piece {
    pub fn len(&self) -> u64 {
        self.end - self.start
    }
}

/// Where a version's bytes are cached, from its checked manifest: range `r` of chunk `i`
/// holds bytes `i × BLOCK_BYTES + r × RANGE_BYTES` up to `RANGE_BYTES` more, and the last
/// range of the file may be short. Pieces are numbered from the start of the file. A file
/// stored inline (a manifest with no chunks) is one piece, cached whole by version.
#[derive(Clone)]
pub(crate) struct Layout {
    manifest: Arc<Manifest>,
    node_id: NodeId,
    version: Version,
}

impl Layout {
    /// The layout of a version `size` long, if `manifest` describes it (see `check`).
    pub fn new(
        manifest: Arc<Manifest>,
        node_id: NodeId,
        version: Version,
        size: u64,
    ) -> Result<Self, String> {
        check(&manifest, size)?;
        Ok(Self {
            manifest,
            node_id,
            version,
        })
    }

    fn is_inline(&self) -> bool {
        self.manifest.chunks.is_empty()
    }

    /// The version's size.
    pub fn size(&self) -> u64 {
        self.manifest.size
    }

    /// How many pieces the file has.
    pub fn count(&self) -> u64 {
        if self.is_inline() {
            return u64::from(self.manifest.size > 0);
        }
        self.manifest.size.div_ceil(RANGE_BYTES)
    }

    /// The number of the piece that holds byte `offset`.
    pub fn number_at(&self, offset: u64) -> u64 {
        if self.is_inline() {
            return 0;
        }
        offset / RANGE_BYTES
    }

    /// Piece `number`, below `count()`.
    pub fn piece(&self, number: u64) -> Piece {
        let size = self.manifest.size;
        if self.is_inline() {
            return Piece {
                key: ContentKey::whole(self.node_id, self.version),
                start: 0,
                end: size,
            };
        }
        let start = number * RANGE_BYTES;
        let chunk = usize::try_from(number / RANGES_PER_CHUNK)
            .ok()
            .and_then(|index| self.manifest.chunks.get(index))
            .expect("a checked manifest lists a chunk for every piece below `count`");
        let index = u8::try_from(number % RANGES_PER_CHUNK).expect("below RANGES_PER_CHUNK");
        Piece {
            key: ContentKey::range(chunk.id, index),
            start,
            end: (start + RANGE_BYTES).min(size),
        }
    }
}

#[cfg(test)]
mod tests {
    use mindmount_proto::types::ManifestChunk;
    use uuid::Uuid;

    use super::*;

    const MIB: u64 = 1 << 20;

    fn manifest(size: u64, chunks: usize) -> Arc<Manifest> {
        Arc::new(Manifest {
            chunk_bytes: BLOCK_BYTES,
            size,
            chunks: (0..chunks)
                .map(|_| ManifestChunk {
                    id: Uuid::new_v4(),
                    hash: String::new(),
                })
                .collect(),
        })
    }

    fn layout(manifest: &Arc<Manifest>) -> Layout {
        Layout::new(
            Arc::clone(manifest),
            NodeId::new(Uuid::nil()),
            Version::new(1),
            manifest.size,
        )
        .unwrap()
    }

    #[test]
    fn ranges_are_keyed_by_chunk_id_and_never_cross_a_chunk() {
        let manifest = manifest(9 * MIB + 10, 3);
        let layout = layout(&manifest);
        assert_eq!(layout.count(), 10);
        let fifth = layout.piece(layout.number_at(5 * MIB + 7));
        assert_eq!(
            fifth,
            Piece {
                key: ContentKey::range(manifest.chunks[1].id, 1),
                start: 5 * MIB,
                end: 6 * MIB,
            }
        );
        let last = layout.piece(9);
        assert_eq!(last.key, ContentKey::range(manifest.chunks[2].id, 1));
        assert_eq!((last.start, last.len()), (9 * MIB, 10), "the last is short");
    }

    #[test]
    fn an_inline_file_is_one_piece_cached_by_version() {
        let manifest = manifest(300, 0);
        let layout = layout(&manifest);
        assert_eq!(layout.count(), 1);
        assert_eq!(layout.number_at(299), 0);
        assert_eq!(
            layout.piece(0).key,
            ContentKey::whole(NodeId::new(Uuid::nil()), Version::new(1))
        );
        assert_eq!(layout.piece(0).len(), 300);
    }

    #[test]
    fn a_manifest_of_another_chunk_size_or_shape_is_refused() {
        let mut other = (*manifest(8 * MIB, 2)).clone();
        other.chunk_bytes = MIB;
        assert!(check(&other, 8 * MIB).unwrap_err().contains("chunk_bytes"));
        assert!(
            check(&manifest(8 * MIB, 3), 8 * MIB).is_err(),
            "chunk count"
        );
        assert!(check(&manifest(8 * MIB, 2), 9 * MIB).is_err(), "size");
        assert!(check(&manifest(8 * MIB, 2), 8 * MIB).is_ok());
    }

    #[test]
    fn the_map_keeps_the_most_recently_used_manifests() {
        let manifests = Manifests::default();
        let node = NodeId::new(Uuid::nil());
        manifests.insert(node, Version::new(0), manifest(1, 0));
        for version in 1..=i64::try_from(MANIFESTS_KEPT).unwrap() {
            manifests.insert(node, Version::new(version), manifest(1, 0));
            if version == 1 {
                assert!(manifests.kept(node, Version::new(0)).is_some(), "touched");
            }
        }
        assert!(manifests.kept(node, Version::new(0)).is_some());
        assert!(
            manifests.kept(node, Version::new(1)).is_none(),
            "the least recently used went"
        );
    }
}
