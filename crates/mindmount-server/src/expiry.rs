//! History expiry (spec 6): the maintenance pass removes, per tenant, the versions and folder
//! rows whose window passed, and sets the two history gauges.

use std::collections::HashSet;

use mindmount_proto::ids::{ChangeId, NodeId};
use sqlx::PgConnection;

use crate::app::AppState;
use crate::error::{AppResult, DbContext};
use crate::store::folder_versions::remove_expired;
use crate::store::ids::TenantId;
use crate::store::object_queue::delete_grace;
use crate::store::versions::{Released, release};

/// Versions, and folder rows, removed per transaction.
pub const EXPIRY_BATCH: usize = 1_000;

/// What one expiry pass removed for a tenant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExpiryPass {
    /// Versions removed.
    pub removed: u64,
    /// Folder rows removed.
    pub folder_rows: u64,
    /// The size of the objects queued for deletion because their last reference went.
    pub bytes_queued: u64,
}

/// The oldest `$2` versions whose window passed, on the database clock, each with whether
/// its file is still live. Read without locks: the locks follow, in the writers' order. The
/// liveness is a scalar probe per returned row: an `EXISTS` may be planned as a semi-join
/// over all of the tenant's nodes.
pub const EXPIRED_VERSIONS_SQL: &str = "SELECT v.change_id, v.node_id,
            (SELECT true FROM nodes n WHERE n.tenant_id = $1 AND n.id = v.node_id LIMIT 1)
                IS NOT NULL AS live
     FROM versions v
     WHERE v.tenant_id = $1 AND v.expires_at < now()
     ORDER BY v.expires_at LIMIT $2";

/// Locks the live files of a batch; a row a writer holds is skipped.
pub const LOCK_NODES_SQL: &str = "SELECT id FROM nodes
     WHERE tenant_id = $1 AND id = ANY($2::uuid[])
     FOR UPDATE SKIP LOCKED";

/// Locks the versions of a batch that are still expired; a row a writer or a restore holds
/// (`FOR SHARE`) is skipped. Re-checked under the lock: a window grown meanwhile keeps it.
/// A version is taken only under its file's node lock (its node is in `$3`, the nodes this
/// pass locked) or while its file is gone: a deleted file read as gone may have come back
/// since (a restore reinserts it with its old id), and then waits for the next pass, which
/// locks its node first.
pub const LOCK_VERSIONS_SQL: &str = "SELECT v.change_id FROM versions v
     WHERE v.tenant_id = $1 AND v.change_id = ANY($2::bigint[]) AND v.expires_at < now()
       AND (v.node_id = ANY($3::uuid[])
            OR NOT EXISTS (SELECT 1 FROM nodes n WHERE n.tenant_id = $1 AND n.id = v.node_id))
     FOR UPDATE OF v SKIP LOCKED";

/// The tenant's history size for the gauges, in one aggregate: off the request path, at the
/// maintenance interval.
const HISTORY_SIZE_SQL: &str = "SELECT count(*),
            coalesce(sum(octet_length(content)), 0)::bigint
              + coalesce(sum(size_bytes) FILTER (WHERE object_key IS NOT NULL), 0)::bigint
     FROM versions WHERE tenant_id = $1";

#[derive(sqlx::FromRow)]
struct Candidate {
    change_id: ChangeId,
    node_id: NodeId,
    live: bool,
}

/// Removes the tenant's expired versions, then its expired folder rows, oldest first, in
/// batches of `EXPIRY_BATCH`, each batch in its own transaction. Then sets the gauges. A row a
/// writer holds is skipped, never waited for: the next pass takes it.
pub async fn run_expiry_pass(state: &AppState, tenant: TenantId) -> AppResult<ExpiryPass> {
    let mut released = Released::default();
    loop {
        let (batch, candidates) = expire_versions_batch(state, tenant).await?;
        released.add(batch);
        // A full batch that removed nothing is all held by writers: the next pass retries it.
        if candidates < EXPIRY_BATCH || batch.count == 0 {
            break;
        }
    }
    let mut folder_rows = 0;
    loop {
        let mut tx = state.db.tenant_tx(tenant).await?;
        let removed = remove_expired(&mut tx, tenant, batch_limit()).await?;
        tx.commit().await?;
        folder_rows += removed;
        if removed < EXPIRY_BATCH as u64 {
            break;
        }
    }
    set_gauges(state, tenant).await?;
    Ok(ExpiryPass {
        removed: released.count,
        folder_rows,
        bytes_queued: released.bytes_queued,
    })
}

/// One batch: reads the oldest expired versions, locks their live files, then the versions
/// (both `SKIP LOCKED`), and releases the versions it holds (the key locks come last, in
/// `release`). A version of a deleted file needs no node lock. A file read as gone that has
/// come back (an undelete committed before the version lock) is left to the next pass, which
/// locks its node first (`LOCK_VERSIONS_SQL`). An undelete still uncommitted then is not seen,
/// and that is safe: it holds its source version `FOR SHARE` (skipped here), it adds a new
/// version rather than changing the old ones, its pointer names only that new version, and its
/// key references are under the key locks `release` takes. Returns what it removed and how
/// many candidates it read.
async fn expire_versions_batch(state: &AppState, tenant: TenantId) -> AppResult<(Released, usize)> {
    let mut tx = state.db.tenant_tx(tenant).await?;
    let candidates: Vec<Candidate> = sqlx::query_as(EXPIRED_VERSIONS_SQL)
        .bind(tenant)
        .bind(batch_limit())
        .fetch_all(&mut *tx)
        .await
        .db("expired_versions")?;
    if candidates.is_empty() {
        tx.commit().await?;
        return Ok((Released::default(), 0));
    }
    let locked_nodes = lock_live_nodes(&mut tx, tenant, &candidates).await?;
    let removable: Vec<ChangeId> = candidates
        .iter()
        .filter(|candidate| !candidate.live || locked_nodes.contains(&candidate.node_id))
        .map(|candidate| candidate.change_id)
        .collect();
    let locked_nodes: Vec<NodeId> = locked_nodes.into_iter().collect();
    let held = lock_versions(&mut tx, tenant, &removable, &locked_nodes).await?;
    let released = release(&mut tx, tenant, &held, delete_grace(&state.config)).await?;
    tx.commit().await?;
    Ok((released, candidates.len()))
}

/// The live files of `candidates` this transaction now holds.
async fn lock_live_nodes(
    conn: &mut PgConnection,
    tenant: TenantId,
    candidates: &[Candidate],
) -> AppResult<HashSet<NodeId>> {
    let live: HashSet<NodeId> = candidates
        .iter()
        .filter(|candidate| candidate.live)
        .map(|candidate| candidate.node_id)
        .collect();
    if live.is_empty() {
        return Ok(live);
    }
    let live: Vec<NodeId> = live.into_iter().collect();
    let locked: Vec<NodeId> = sqlx::query_scalar(LOCK_NODES_SQL)
        .bind(tenant)
        .bind(&live)
        .fetch_all(&mut *conn)
        .await
        .db("expiry_lock_nodes")?;
    Ok(locked.into_iter().collect())
}

/// The versions of `ids` this transaction now holds, still expired, each of a file in
/// `locked_nodes` or of one that is still gone.
async fn lock_versions(
    conn: &mut PgConnection,
    tenant: TenantId,
    ids: &[ChangeId],
    locked_nodes: &[NodeId],
) -> AppResult<Vec<ChangeId>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_scalar(LOCK_VERSIONS_SQL)
        .bind(tenant)
        .bind(ids)
        .bind(locked_nodes)
        .fetch_all(&mut *conn)
        .await
        .db("expiry_lock_versions")
}

/// Sets `mindmount_history_versions` and `mindmount_history_bytes` for the tenant, labelled
/// by tenant only (a per-folder label would make unbounded series).
async fn set_gauges(state: &AppState, tenant: TenantId) -> AppResult<()> {
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let (versions, bytes): (i64, i64) = sqlx::query_as(HISTORY_SIZE_SQL)
        .bind(tenant)
        .fetch_one(&mut *tx)
        .await
        .db("history_size")?;
    tx.commit().await?;
    crate::telemetry::set_history_size(tenant, versions, bytes);
    Ok(())
}

fn batch_limit() -> i64 {
    i64::try_from(EXPIRY_BATCH).unwrap_or(i64::MAX)
}
