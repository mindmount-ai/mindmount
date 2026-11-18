//! A file's manifest: the ids of its chunks in order (`chunk_ids`), with their block hashes
//! (`content_blocks`), as a node or a version row holds them. No node, stat, listing or feed
//! query carries it: each read that needs it loads it with its own primary-key probe.

use mindmount_proto::content_hash::{BLOCK_BYTES, BlockHashes, ContentHash};
use mindmount_proto::ids::{ChangeId, NodeId};
use mindmount_proto::types::{Manifest as WireManifest, ManifestChunk};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;

/// A chunk's length: one content-hash block. The last chunk of a file may be shorter.
pub const CHUNK_BYTES: u64 = BLOCK_BYTES;

/// A file's chunks: chunk `i` is `ids[i]`, holds bytes `i * CHUNK_BYTES` up to
/// `min((i + 1) * CHUNK_BYTES, size)`, and has the block hash `blocks[i]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub ids: Vec<Uuid>,
    pub blocks: BlockHashes,
    pub size: u64,
}

impl Manifest {
    /// The manifest of a row's `chunk_ids`, `content_blocks` and `size_bytes`, or `None` for
    /// a row with no chunks (inline content). The migration's checks pair the two columns and
    /// match them to the size; a row that breaks them is an internal error.
    pub fn from_columns(
        chunk_ids: Option<Vec<Uuid>>,
        content_blocks: Option<Vec<u8>>,
        size_bytes: Option<i64>,
    ) -> AppResult<Option<Self>> {
        let (ids, packed) = match (chunk_ids, content_blocks) {
            (None, None) => return Ok(None),
            (Some(ids), Some(packed)) => (ids, packed),
            _ => {
                return Err(AppError::internal(
                    "a row has chunk ids without block hashes",
                ));
            }
        };
        let blocks = BlockHashes::from_packed(&packed)
            .map_err(|error| AppError::internal(format!("a row's block hashes: {error}")))?;
        let size = size_bytes
            .and_then(|size| u64::try_from(size).ok())
            .ok_or_else(|| AppError::internal("a row with chunks has no size"))?;
        if blocks.len() != ids.len() || ids.len() as u64 != size.div_ceil(CHUNK_BYTES) {
            return Err(AppError::internal(
                "a row's chunk ids, block hashes and size disagree",
            ));
        }
        Ok(Some(Self { ids, blocks, size }))
    }

    /// The bytes chunk `index` holds.
    pub fn chunk_range(&self, index: usize) -> std::ops::Range<u64> {
        let start = index as u64 * CHUNK_BYTES;
        start..(start + CHUNK_BYTES).min(self.size)
    }

    /// The wire form (`GET ?manifest`, a write's `manifest`).
    pub fn to_wire(&self) -> WireManifest {
        let chunks = self
            .ids
            .iter()
            .enumerate()
            .map(|(index, id)| ManifestChunk {
                id: *id,
                hash: self
                    .blocks
                    .get(index)
                    .map(|hash| ContentHash::from(*hash).to_hex())
                    .unwrap_or_default(),
            })
            .collect();
        WireManifest {
            chunk_bytes: CHUNK_BYTES,
            size: self.size,
            chunks,
        }
    }
}

/// The wire form of a file's manifest (`GET ?manifest`, a write's `manifest`): its chunks, or
/// none for inline content, whose `size` is the file's.
pub fn wire_manifest(manifest: Option<&Manifest>, size: u64) -> WireManifest {
    match manifest {
        Some(manifest) => manifest.to_wire(),
        None => WireManifest {
            chunk_bytes: CHUNK_BYTES,
            size,
            chunks: Vec::new(),
        },
    }
}

/// The manifest of the file `node`, by primary key; `None` for inline content or no row.
pub async fn load_node_manifest(
    conn: &mut PgConnection,
    tenant: TenantId,
    node: NodeId,
) -> AppResult<Option<Manifest>> {
    let row: Option<ManifestRow> = sqlx::query_as(LOAD_NODE_MANIFEST_SQL)
        .bind(tenant)
        .bind(node)
        .fetch_optional(&mut *conn)
        .await
        .db("load_node_manifest")?;
    row.map_or(Ok(None), ManifestRow::into_manifest)
}

/// The manifest of the version that `change` started, by primary key; `None` for inline
/// content, a delete version or no row.
pub async fn load_version_manifest(
    conn: &mut PgConnection,
    tenant: TenantId,
    change: ChangeId,
) -> AppResult<Option<Manifest>> {
    let row: Option<ManifestRow> = sqlx::query_as(LOAD_VERSION_MANIFEST_SQL)
        .bind(tenant)
        .bind(change)
        .fetch_optional(&mut *conn)
        .await
        .db("load_version_manifest")?;
    row.map_or(Ok(None), ManifestRow::into_manifest)
}

pub const LOAD_NODE_MANIFEST_SQL: &str = "SELECT chunk_ids, content_blocks, size_bytes
     FROM nodes WHERE tenant_id = $1 AND id = $2";

pub const LOAD_VERSION_MANIFEST_SQL: &str = "SELECT chunk_ids, content_blocks, size_bytes
     FROM versions WHERE tenant_id = $1 AND change_id = $2";

#[derive(sqlx::FromRow)]
struct ManifestRow {
    chunk_ids: Option<Vec<Uuid>>,
    content_blocks: Option<Vec<u8>>,
    size_bytes: Option<i64>,
}

impl ManifestRow {
    fn into_manifest(self) -> AppResult<Option<Manifest>> {
        Manifest::from_columns(self.chunk_ids, self.content_blocks, self.size_bytes)
    }
}

#[cfg(test)]
mod tests {
    use mindmount_proto::content_hash::hash_block;

    use super::*;

    fn packed(blocks: usize) -> Vec<u8> {
        (0..blocks)
            .flat_map(|i| hash_block(&[u8::try_from(i).unwrap()]))
            .collect()
    }

    #[test]
    fn a_row_without_chunks_has_no_manifest() {
        assert_eq!(Manifest::from_columns(None, None, Some(3)).unwrap(), None);
    }

    #[test]
    fn chunk_ranges_cover_the_file_and_the_last_one_is_short() {
        let ids = vec![Uuid::new_v4(), Uuid::new_v4()];
        let size = CHUNK_BYTES + 5;
        let manifest = Manifest::from_columns(
            Some(ids),
            Some(packed(2)),
            Some(i64::try_from(size).unwrap()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(manifest.chunk_range(0), 0..CHUNK_BYTES);
        assert_eq!(manifest.chunk_range(1), CHUNK_BYTES..size);
    }

    #[test]
    fn ids_blocks_and_size_must_agree() {
        let ids = vec![Uuid::new_v4()];
        assert!(Manifest::from_columns(Some(ids.clone()), None, Some(1)).is_err());
        assert!(Manifest::from_columns(Some(ids.clone()), Some(packed(2)), Some(1)).is_err());
        let past_one_chunk = i64::try_from(CHUNK_BYTES + 1).unwrap();
        assert!(Manifest::from_columns(Some(ids), Some(packed(1)), Some(past_one_chunk)).is_err());
    }

    #[test]
    fn the_wire_form_names_each_chunk_with_its_block_hash() {
        let ids = vec![Uuid::new_v4(), Uuid::new_v4()];
        let manifest = Manifest::from_columns(Some(ids.clone()), Some(packed(2)), Some(5_000_000))
            .unwrap()
            .unwrap();
        let wire = manifest.to_wire();
        assert_eq!(wire.chunk_bytes, 4_194_304);
        assert_eq!(wire.size, 5_000_000);
        assert_eq!(wire.chunks[1].id, ids[1]);
        assert_eq!(
            wire.chunks[1].hash,
            ContentHash::from(hash_block(&[1])).to_hex()
        );
        assert_eq!(wire.chunks[1].hash.len(), 64);
    }
}
