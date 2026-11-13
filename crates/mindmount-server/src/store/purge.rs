//! Purge (spec 10): an admin removes the past under a path. The versions whose path is at or
//! below it, or whose file is now there (a file's own past follows it), and the ended folder
//! rows at or below it, each started before `before` when given. Never the version a file's
//! pointer names (its present) and never an open folder row. Every version holds its own
//! content, so removing some from the middle of a file's history leaves the others whole.

use mindmount_proto::api::{PurgeRequest, PurgeResponse};
use mindmount_proto::ids::{ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::wire::At;
use serde::Serialize;
use sqlx::PgConnection;

use super::at;
use super::audit::{AuditFields, ChangeRecord, record_change};
use super::locking::{LockPath, Locked, with_locked_retry};
use super::object_queue::delete_grace;
use super::operation::Operation;
use super::resolver::{FollowFinal, Resolved, resolve};
use super::versions::release;
use crate::app::AppState;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;

/// The versions a purge would remove, read without locks: those whose path is at or below
/// `$2` (`$3` and `$4` bound the descendants), and those of the files now there (their ids
/// gathered first, so each is one probe of `versions_node`, never a join over all of the
/// tenant's versions), started before `$5` when given, except each file's present version
/// (its pointer, a scalar probe per row). At most `$6` rows: the cap plus one, so an oversized purge is seen at once.
pub const PURGE_CANDIDATES_SQL: &str = "WITH candidates AS (
         SELECT v.change_id FROM versions v
         WHERE v.tenant_id = $1 AND (v.path = $2 OR (v.path > $3 AND v.path < $4))
           AND ($5::bigint IS NULL OR v.change_id < $5)
         UNION
         SELECT v.change_id FROM versions v
         WHERE v.tenant_id = $1
           AND v.node_id = ANY(ARRAY(
               SELECT n.id FROM nodes n
               WHERE n.tenant_id = $1 AND (n.path = $2 OR (n.path > $3 AND n.path < $4))))
           AND ($5::bigint IS NULL OR v.change_id < $5)
     )
     SELECT v.change_id, v.node_id,
            CASE WHEN v.object_key IS NULL THEN coalesce(octet_length(v.content), 0)::bigint
                 ELSE coalesce(v.size_bytes, 0) END AS bytes
     FROM candidates c
     JOIN versions v ON v.tenant_id = $1 AND v.change_id = c.change_id
     WHERE (SELECT n.history_change_id FROM nodes n
            WHERE n.tenant_id = $1 AND n.id = v.node_id) IS DISTINCT FROM v.change_id
     LIMIT $6";

/// Locks the live files of the candidates, in id order, waiting for any writer that holds
/// one: a purge is an admin request and does not skip.
pub const LOCK_NODES_SQL: &str = "SELECT id FROM nodes
     WHERE tenant_id = $1 AND id = ANY($2::uuid[])
     ORDER BY id FOR UPDATE";

/// Locks the candidates, waiting for a restore that holds one `FOR SHARE`, re-checked under
/// the node locks: a version is taken only under its file's node lock (its node is in `$3`)
/// or while its file is gone, and never while its file's pointer names it. A version a
/// restore removed meanwhile is simply not returned.
pub const LOCK_VERSIONS_SQL: &str = "SELECT v.change_id FROM versions v
     WHERE v.tenant_id = $1 AND v.change_id = ANY($2::bigint[])
       AND (v.node_id = ANY($3::uuid[])
            OR NOT EXISTS (SELECT 1 FROM nodes n WHERE n.tenant_id = $1 AND n.id = v.node_id))
       AND NOT EXISTS (SELECT 1 FROM nodes n
                       WHERE n.tenant_id = $1 AND n.id = v.node_id
                         AND n.history_change_id = v.change_id)
     ORDER BY v.change_id
     FOR UPDATE OF v";

/// Removes the ended folder rows at or below `$2`, started before `$5` when given. Read
/// through `folder_versions_parent`: a row below the path has its parent at or below it
/// (`$3`, `$4`), and the path's own row has the path's parent (`$6`). No content, no keys.
pub const PURGE_FOLDER_ROWS_SQL: &str = "DELETE FROM folder_versions
     WHERE tenant_id = $1 AND superseded_by IS NOT NULL
       AND (parent_path = $2 OR (parent_path > $3 AND parent_path < $4)
            OR (parent_path = $6 AND path = $2))
       AND ($5::bigint IS NULL OR change_id < $5)";

/// The deepest node on the path's chain: the node at the path, or the nearest anchor above
/// it. Every path is under the root anchor, so there is always one.
const NEAREST_NODE_SQL: &str = "SELECT id FROM nodes
     WHERE tenant_id = $1 AND path = ANY($2::text[])
     ORDER BY path DESC LIMIT 1";

/// What a purge's audit row records, beside the caller's own context.
#[derive(Serialize)]
struct PurgeAuditFields {
    versions: u64,
    bytes: u64,
}

impl AuditFields for PurgeAuditFields {}

#[derive(sqlx::FromRow)]
struct Candidate {
    change_id: ChangeId,
    node_id: NodeId,
    bytes: i64,
}

/// The versions and folder rows a purge selects: at or below `path`, started before
/// `before` (exclusive) when set.
struct Selection<'a> {
    path: &'a FsPath,
    before: Option<ChangeId>,
}

impl Selection<'_> {
    /// The candidates, at most `cap` of them; more is `too_large`, with a hint.
    async fn candidates(
        &self,
        conn: &mut PgConnection,
        tenant: TenantId,
        cap: usize,
    ) -> AppResult<Vec<Candidate>> {
        let (lower, upper) = self.path.descendant_bounds();
        let limit = i64::try_from(cap).unwrap_or(i64::MAX).saturating_add(1);
        let candidates: Vec<Candidate> = sqlx::query_as(PURGE_CANDIDATES_SQL)
            .bind(tenant)
            .bind(self.path.as_str())
            .bind(&lower)
            .bind(&upper)
            .bind(self.before)
            .bind(limit)
            .fetch_all(&mut *conn)
            .await
            .db("purge_candidates")?;
        if candidates.len() > cap {
            return Err(AppError::too_large(format!(
                "purging {} would remove more than {cap} versions; purge a subfolder, or \
                 give `before` to remove only the older ones",
                self.path
            )));
        }
        Ok(candidates)
    }

    async fn remove_folder_rows(&self, conn: &mut PgConnection, tenant: TenantId) -> AppResult<()> {
        let (lower, upper) = self.path.descendant_bounds();
        let parent = self.path.parent().map(|parent| parent.as_str().to_owned());
        sqlx::query(PURGE_FOLDER_ROWS_SQL)
            .bind(tenant)
            .bind(self.path.as_str())
            .bind(&lower)
            .bind(&upper)
            .bind(self.before)
            .bind(parent)
            .execute(&mut *conn)
            .await
            .db("purge_folder_rows")?;
        Ok(())
    }
}

/// Purges the past under `req.path` (spec 10). The caller holds `fs:admin` and passed
/// `check_requested_path`. Over `limits.max_subtree_nodes` versions it is `too_large`.
/// `dry_run` answers what would go in a read transaction and removes nothing.
pub async fn purge(
    state: &AppState,
    op: &Operation,
    req: &PurgeRequest,
) -> AppResult<PurgeResponse> {
    if req.dry_run {
        return count(state, op, req).await;
    }
    let cap = state.config.limits.listing.max_subtree_nodes;
    let grace = delete_grace(&state.config);
    let target = LockPath {
        path: &req.path,
        follow: FollowFinal::Yes,
    };
    with_locked_retry(
        state,
        op.tenant,
        target,
        "the purge",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                op.access().check_route(tx, resolved).await?;
                let selection = Selection {
                    path: &resolved.physical,
                    before: before_bound(tx, op.tenant, req.before).await?,
                };
                let candidates = selection.candidates(tx, op.tenant, cap).await?;
                let held = lock_candidates(tx, op.tenant, &candidates).await?;
                selection.remove_folder_rows(tx, op.tenant).await?;
                let released = release(tx, op.tenant, &held, grace).await?;
                let purged = PurgeResponse {
                    versions: released.count,
                    bytes: released.bytes,
                };
                audit(tx, op, resolved, purged).await?;
                Ok(purged)
            })
        },
    )
    .await
}

/// A dry run: the versions a purge would remove now, and their bytes, read under no lock.
async fn count(state: &AppState, op: &Operation, req: &PurgeRequest) -> AppResult<PurgeResponse> {
    let tenant = op.tenant;
    let max_hops = state.config.limits.links.max_link_hops;
    let cap = state.config.limits.listing.max_subtree_nodes;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(&mut tx, tenant, &req.path, FollowFinal::Yes, max_hops).await?;
    op.access().check_route(&mut tx, &resolved).await?;
    let selection = Selection {
        path: &resolved.physical,
        before: before_bound(&mut tx, tenant, req.before).await?,
    };
    let candidates = selection.candidates(&mut tx, tenant, cap).await?;
    tx.rollback().await?;
    Ok(PurgeResponse {
        versions: candidates.len() as u64,
        bytes: candidates
            .iter()
            .map(|candidate| u64::try_from(candidate.bytes).unwrap_or_default())
            .sum(),
    })
}

/// The first change id a purge keeps: a change id as given; a time keeps what started at or
/// after it, so the bound is one past the last change made strictly before it (a time names
/// the last change at or before it, so one microsecond earlier, the database's precision).
async fn before_bound(
    conn: &mut PgConnection,
    tenant: TenantId,
    before: Option<At>,
) -> AppResult<Option<ChangeId>> {
    let Some(before) = before else {
        return Ok(None);
    };
    let bound = match before {
        At::Change(id) => id,
        At::Time(time) => {
            let earlier = time - chrono::TimeDelta::microseconds(1);
            let last = at::resolve(conn, tenant, At::Time(earlier)).await?;
            ChangeId::new(last.get().saturating_add(1))
        }
    };
    Ok(Some(bound))
}

/// Locks the candidates in the writers' order: their live files' node rows, then the version
/// rows, both waiting. Returns the versions held, re-checked under the locks.
async fn lock_candidates(
    conn: &mut PgConnection,
    tenant: TenantId,
    candidates: &[Candidate],
) -> AppResult<Vec<ChangeId>> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut nodes: Vec<NodeId> = candidates
        .iter()
        .map(|candidate| candidate.node_id)
        .collect();
    nodes.sort();
    nodes.dedup();
    let locked: Vec<NodeId> = sqlx::query_scalar(LOCK_NODES_SQL)
        .bind(tenant)
        .bind(&nodes)
        .fetch_all(&mut *conn)
        .await
        .db("purge_lock_nodes")?;
    let ids: Vec<ChangeId> = candidates
        .iter()
        .map(|candidate| candidate.change_id)
        .collect();
    sqlx::query_scalar(LOCK_VERSIONS_SQL)
        .bind(tenant)
        .bind(&ids)
        .bind(&locked)
        .fetch_all(&mut *conn)
        .await
        .db("purge_lock_versions")
}

/// The purge's one audit row, on the path: its node is the node at the path, else the
/// nearest anchor above it; its carrier is the path's current carrier. Admin-only in the
/// change log; its context holds the count and the bytes.
async fn audit(
    conn: &mut PgConnection,
    op: &Operation,
    resolved: &Resolved,
    purged: PurgeResponse,
) -> AppResult<()> {
    let node_id = match &resolved.node {
        Some(node) => node.id,
        None => nearest_node(conn, op.tenant, &resolved.physical).await?,
    };
    let fields = PurgeAuditFields {
        versions: purged.versions,
        bytes: purged.bytes,
    };
    let ctx = op.ctx.with_audit_fields(&fields)?;
    let record = ChangeRecord::purge(node_id, &resolved.physical, resolved.carrier_id);
    record_change(conn, op.tenant, &ctx, &record).await?;
    Ok(())
}

async fn nearest_node(
    conn: &mut PgConnection,
    tenant: TenantId,
    path: &FsPath,
) -> AppResult<NodeId> {
    let chain: Vec<String> = path
        .ancestors_and_self()
        .into_iter()
        .map(|step| step.as_str().to_owned())
        .collect();
    sqlx::query_scalar(NEAREST_NODE_SQL)
        .bind(tenant)
        .bind(&chain)
        .fetch_one(&mut *conn)
        .await
        .db("purge_nearest_node")
}
