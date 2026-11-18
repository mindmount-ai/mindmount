//! The check of a tenant's chunks against its rows (spec §7, `mindmount-server chunks check`):
//! **orphans**, objects that no manifest holds and that are neither pending nor queued, and
//! **missing** chunks, ids a manifest holds whose object is gone. Only `queue_orphans` changes
//! anything, and it only queues: the delete worker's own check guards every delete.
//!
//! No grace is needed. At any moment a chunk object is in a manifest, a pending upload or the
//! delete queue, or already deleted, and each move between them is one transaction. One
//! short exception: a pending upload the worker found stale and queued, whose slow `PUT` lands
//! after the worker deleted its object, is an orphan until its upload guard queues it again.

use std::collections::{BTreeSet, HashSet};

use futures::{StreamExt, TryStreamExt, stream};
use mindmount_proto::ids::{ChangeId, NodeId};
use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::blobs::{BlobError, BlobStore};
use crate::chunks::key::ChunkKey;
use crate::chunks::manifest::{load_node_manifest, load_version_manifest};
use crate::db::Db;
use crate::error::{AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::store::object_queue::queue_dropped;

/// Every file's manifest of tenant `$1`, read in one pass.
pub const NODE_MANIFESTS_SQL: &str =
    "SELECT id, chunk_ids FROM nodes WHERE tenant_id = $1 AND chunk_ids IS NOT NULL";
/// Every version's manifest of tenant `$1`, read in one pass.
pub const VERSION_MANIFESTS_SQL: &str =
    "SELECT change_id, chunk_ids FROM versions WHERE tenant_id = $1 AND chunk_ids IS NOT NULL";
/// The ids of tenant `$1`'s pending uploads.
pub const PENDING_UPLOADS_SQL: &str = "SELECT chunk_id FROM object_uploads WHERE tenant_id = $1";
/// The ids in tenant `$1`'s delete queue.
pub const QUEUED_DELETES_SQL: &str = "SELECT chunk_id FROM object_deletes WHERE tenant_id = $1";

/// `HEAD` requests in flight while the findings are confirmed.
const HEADS_IN_FLIGHT: usize = 16;

/// What `check_tenant` found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckReport {
    /// Objects in no manifest, not pending and not queued, still there when checked again.
    pub orphans: Vec<Uuid>,
    /// Ids a row holds whose object is gone, one finding per holder: an id two rows hold is
    /// reported twice.
    pub missing: Vec<Missing>,
    /// Chunk objects the listing found.
    pub listed: usize,
}

impl CheckReport {
    pub fn is_clean(&self) -> bool {
        self.orphans.is_empty() && self.missing.is_empty()
    }
}

/// A chunk id a row holds whose object is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Missing {
    pub chunk: Uuid,
    pub holder: Holder,
}

/// The row that holds a chunk id. It serializes as `{"node": id}` or `{"version": change_id}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Holder {
    Node(NodeId),
    Version(ChangeId),
}

/// The listed chunk ids, sorted, with one mark bit each for "accounted for". This is all the
/// check keeps per object: 16 bytes and a bit (about 40 MB for 2.5 million chunks, a 10 TB
/// tenant); the rows stream past it.
struct Listed {
    ids: Vec<Uuid>,
    accounted: Vec<u64>,
}

impl Listed {
    fn new(mut ids: Vec<Uuid>) -> Self {
        ids.sort_unstable();
        ids.dedup();
        ids.shrink_to_fit();
        let accounted = vec![0; ids.len().div_ceil(64)];
        Self { ids, accounted }
    }

    /// Marks `id` accounted for; `false` when the listing did not find it.
    fn account(&mut self, id: Uuid) -> bool {
        let Ok(index) = self.ids.binary_search(&id) else {
            return false;
        };
        self.accounted[index / 64] |= 1 << (index % 64);
        true
    }

    fn unaccounted(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.ids
            .iter()
            .enumerate()
            .filter(|(index, _)| self.accounted[index / 64] & (1 << (index % 64)) == 0)
            .map(|(_, id)| *id)
    }
}

/// A row's ids that the listing did not find: missing unless a second look clears them.
struct Unlisted {
    holder: Holder,
    ids: Vec<Uuid>,
}

/// Checks tenant `tenant`'s chunk objects under `prefix` against its rows. First the listing
/// (S3 `ListObjectsV2`, paged); then, in one `REPEATABLE READ` snapshot taken after it, the
/// manifests, the pending uploads and the delete queue stream past the listed ids, each row
/// once (`fetch`, never `fetch_all`). A listing older than the snapshot can only err one way
/// for each report, and each finding is confirmed before it is reported:
/// - an orphan, with a `HEAD`: the worker may have deleted its object after the listing;
/// - a missing id, with a fresh manifest read and a `HEAD`: a write may have uploaded it after
///   the listing, or released it since the snapshot.
///
/// With `queue_orphans`, the orphans are queued for deletion after the usual grace
/// (`queue_orphan_ids`); nothing else changes anything.
pub async fn check_tenant(
    db: &Db,
    blobs: &dyn BlobStore,
    prefix: &str,
    tenant: TenantId,
    queue_orphans: bool,
) -> AppResult<CheckReport> {
    let mut listed = list_chunk_ids(blobs, prefix, tenant).await?;
    let unlisted = {
        let mut tx = db.tenant_read_tx(tenant).await?;
        let unlisted = account_for_rows(&mut tx, tenant, &mut listed).await?;
        tx.commit().await?;
        unlisted
    };
    let candidates: Vec<Uuid> = listed.unaccounted().collect();
    let present = present_ids(blobs, prefix, tenant, candidates.iter().copied()).await?;
    let orphans: Vec<Uuid> = candidates
        .into_iter()
        .filter(|id| present.contains(id))
        .collect();
    let missing = confirm_missing(db, blobs, prefix, tenant, unlisted).await?;
    if queue_orphans {
        queue_orphan_ids(db, tenant, &orphans).await?;
    }
    Ok(CheckReport {
        orphans,
        missing,
        listed: listed.ids.len(),
    })
}

/// Queues `orphans` (the orphans a check found) for deletion after the usual grace
/// (`queue_dropped`), in one transaction. Nothing is deleted now: the delete worker's own check
/// guards every delete. The command calls it after printing the findings, so a failure here
/// loses none of them.
pub async fn queue_orphan_ids(db: &Db, tenant: TenantId, orphans: &[Uuid]) -> AppResult<()> {
    if orphans.is_empty() {
        return Ok(());
    }
    let mut tx = db.tenant_tx(tenant).await?;
    queue_dropped(&mut tx, tenant, orphans).await?;
    tx.commit().await?;
    Ok(())
}

/// The ids of the tenant's chunk objects. A key under the folder that names no chunk is
/// logged and left out: the server writes none.
async fn list_chunk_ids(
    blobs: &dyn BlobStore,
    prefix: &str,
    tenant: TenantId,
) -> AppResult<Listed> {
    let mut keys = blobs.list(&ChunkKey::folder(prefix, tenant));
    let mut ids = Vec::new();
    while let Some(key) = keys.try_next().await? {
        match key.chunk_id() {
            Some(id) => ids.push(id),
            None => tracing::warn!(
                key = key.as_str(),
                "a key in the chunks folder names no chunk"
            ),
        }
    }
    Ok(Listed::new(ids))
}

/// Streams the tenant's manifests, pending uploads and queued deletes, marking each listed id
/// they name; returns, per row, the manifest ids the listing did not find.
async fn account_for_rows(
    conn: &mut PgConnection,
    tenant: TenantId,
    listed: &mut Listed,
) -> AppResult<Vec<Unlisted>> {
    let mut unlisted = Vec::new();
    {
        let mut rows = sqlx::query_as::<_, (NodeId, Vec<Uuid>)>(NODE_MANIFESTS_SQL)
            .bind(tenant)
            .fetch(&mut *conn);
        while let Some((node, ids)) = rows.try_next().await.db("check node manifests")? {
            note_manifest(listed, Holder::Node(node), ids, &mut unlisted);
        }
    }
    {
        let mut rows = sqlx::query_as::<_, (ChangeId, Vec<Uuid>)>(VERSION_MANIFESTS_SQL)
            .bind(tenant)
            .fetch(&mut *conn);
        while let Some((change, ids)) = rows.try_next().await.db("check version manifests")? {
            note_manifest(listed, Holder::Version(change), ids, &mut unlisted);
        }
    }
    for (sql, operation) in [
        (PENDING_UPLOADS_SQL, "check pending uploads"),
        (QUEUED_DELETES_SQL, "check queued deletes"),
    ] {
        let mut rows = sqlx::query_scalar::<_, Uuid>(sql)
            .bind(tenant)
            .fetch(&mut *conn);
        while let Some(id) = rows.try_next().await.db(operation)? {
            listed.account(id);
        }
    }
    Ok(unlisted)
}

fn note_manifest(
    listed: &mut Listed,
    holder: Holder,
    ids: Vec<Uuid>,
    unlisted: &mut Vec<Unlisted>,
) {
    let absent: Vec<Uuid> = ids.into_iter().filter(|id| !listed.account(*id)).collect();
    if !absent.is_empty() {
        unlisted.push(Unlisted {
            holder,
            ids: absent,
        });
    }
}

/// The ids of `unlisted` that their row still holds on a fresh read and whose object a `HEAD`
/// does not find. The rows are read first, in their own snapshot, so no transaction is open
/// across a `HEAD`.
async fn confirm_missing(
    db: &Db,
    blobs: &dyn BlobStore,
    prefix: &str,
    tenant: TenantId,
    unlisted: Vec<Unlisted>,
) -> AppResult<Vec<Missing>> {
    if unlisted.is_empty() {
        return Ok(Vec::new());
    }
    let mut still_held = Vec::new();
    {
        let mut tx = db.tenant_read_tx(tenant).await?;
        for row in unlisted {
            let manifest = match row.holder {
                Holder::Node(node) => load_node_manifest(&mut tx, tenant, node).await?,
                Holder::Version(change) => load_version_manifest(&mut tx, tenant, change).await?,
            };
            let Some(manifest) = manifest else {
                continue;
            };
            still_held.extend(
                row.ids
                    .into_iter()
                    .filter(|id| manifest.ids.contains(id))
                    .map(|chunk| Missing {
                        chunk,
                        holder: row.holder,
                    }),
            );
        }
        tx.commit().await?;
    }
    let ids: BTreeSet<Uuid> = still_held.iter().map(|missing| missing.chunk).collect();
    let present = present_ids(blobs, prefix, tenant, ids).await?;
    Ok(still_held
        .into_iter()
        .filter(|missing| !present.contains(&missing.chunk))
        .collect())
}

/// The ids of `ids` whose object a `HEAD` finds.
async fn present_ids(
    blobs: &dyn BlobStore,
    prefix: &str,
    tenant: TenantId,
    ids: impl IntoIterator<Item = Uuid>,
) -> AppResult<HashSet<Uuid>> {
    let found: Vec<Option<Uuid>> = stream::iter(ids)
        .map(|id| async move {
            let head = blobs.head(&ChunkKey::new(prefix, tenant, id)).await?;
            Ok::<_, BlobError>(head.map(|_| id))
        })
        .buffer_unordered(HEADS_IN_FLIGHT)
        .try_collect()
        .await?;
    Ok(found.into_iter().flatten().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_ids_are_accounted_for_once_marked() {
        let ids: Vec<Uuid> = (0..130).map(|_| Uuid::new_v4()).collect();
        let mut listed = Listed::new(ids.iter().chain(&ids[..3]).copied().collect());
        assert_eq!(listed.ids.len(), 130, "duplicates are listed once");
        for id in &ids[1..] {
            assert!(listed.account(*id));
        }
        assert!(!listed.account(Uuid::new_v4()), "an unlisted id");
        assert_eq!(listed.unaccounted().collect::<Vec<_>>(), vec![ids[0]]);
    }

    #[test]
    fn a_holder_serializes_as_its_kind_and_id() {
        let change = serde_json::to_value(Holder::Version(ChangeId::new(7))).unwrap();
        assert_eq!(change, serde_json::json!({ "version": 7 }));
    }
}
