//! Releasing chunks: which of a set of chunk ids no row of the tenant holds any more, and the
//! delete worker's check of the rows it claimed (the queue itself is `store::object_queue`).
//!
//! Under row-level security Postgres uses an index only for leakproof operators, and `@>` is
//! not one, so the check runs in the definer function `mindmount_unused_chunks`
//! (`0011_chunked_storage.sql`), which reads the GIN indexes on `chunk_ids` as the table owner,
//! for the tenant the transaction is scoped to only.

use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::db::Db;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::store::object_queue::Claimed;

/// The ids of `$1` (deduplicated) that no node and no version of tenant `$2` holds, as
/// `mindmount_unused_chunks` runs it: dynamic SQL with the tenant's partition of `nodes` for
/// `%1$s` and of `versions` for `%2$s`. Each `EXISTS` probes that partition's GIN index on
/// `chunk_ids` and stops at the first holder. The tenant is a recheck (`IS NOT DISTINCT FROM`),
/// which no index can use: with `tenant_id = $2`, a generic plan estimating a tenant small
/// among thousands picked a tenant btree and read all of the tenant's rows once per id. The
/// partition is named because without `tenant_id = $2` nothing prunes, and probing every
/// partition took seconds a check (the migration has the numbers).
pub const UNUSED_CHUNKS_QUERY: &str =
    "SELECT c.id FROM (SELECT DISTINCT u.id FROM pg_catalog.unnest($1::uuid[]) AS u(id)) c
WHERE NOT EXISTS (SELECT 1 FROM %1$s n
                  WHERE n.chunk_ids @> ARRAY[c.id] AND n.tenant_id IS NOT DISTINCT FROM $2)
  AND NOT EXISTS (SELECT 1 FROM %2$s v
                  WHERE v.chunk_ids @> ARRAY[c.id] AND v.tenant_id IS NOT DISTINCT FROM $2)";

/// Of `ids`, the ones no node and no version of the transaction's tenant holds, each once.
/// With no tenant set it answers nothing.
pub async fn unused_chunks(conn: &mut PgConnection, ids: &[Uuid]) -> AppResult<Vec<Uuid>> {
    sqlx::query_scalar("SELECT id FROM mindmount_unused_chunks($1::uuid[]) AS id")
        .bind(ids)
        .fetch_all(conn)
        .await
        .db("unused chunks")
}

/// The claimed ids `$1` (claimed at `$2`) that no row of tenant `$3` holds and whose queue row
/// is still at its claimed time, in one statement, so both are read in one snapshot: the
/// function is `STABLE`, and runs in the statement's snapshot. A remover queues the ids it
/// drops in the transaction that drops them, so a snapshot that sees the drop that made an id
/// unused also sees the re-queue that moved its row, and the id waits for the full grace
/// again.
///
/// Each queue row is one primary-key probe (the lateral subquery, kept apart by `OFFSET 0`):
/// as a join, the planner hashed all of the tenant's queue rows, which may be many in their
/// grace.
pub const CHECK_CLAIMED_SQL: &str = "SELECT c.id
     FROM unnest($1::uuid[], $2::timestamptz[]) AS c(id, claimed_at)
     CROSS JOIN LATERAL (
         SELECT d.next_attempt_at FROM object_deletes d
         WHERE d.tenant_id = $3 AND d.chunk_id = c.id
         OFFSET 0
     ) d
     WHERE d.next_attempt_at = c.claimed_at
       AND c.id IN (SELECT u.id FROM mindmount_unused_chunks($1::uuid[]) AS u(id))";

/// The tenant the transaction is scoped to (`mindmount.tenant`), if any.
const SCOPED_TENANT_SQL: &str =
    "SELECT nullif(current_setting('mindmount.tenant', true), '')::uuid";

/// Of the claimed rows, the ids the worker may delete the objects of now: no row of the
/// transaction's tenant holds them and no remover re-queued them since the claim
/// (`CHECK_CLAIMED_SQL`). With no tenant set (`mindmount.tenant` unset or empty) the function
/// would answer nothing, which `settle_claimed` would read as "all in use" and drop every row
/// unchecked (a leak). So it logs an error and returns an error, deleting nothing: as any
/// failed check, the batch counts as failed and stays claimed until its lease ends, then it
/// is tried again (spec, "Error handling").
pub async fn check_claimed_on(
    conn: &mut PgConnection,
    claimed: &[Claimed],
) -> AppResult<Vec<Uuid>> {
    let tenant: Option<TenantId> = sqlx::query_scalar(SCOPED_TENANT_SQL)
        .fetch_one(&mut *conn)
        .await
        .db("scoped_tenant")?;
    let Some(tenant) = tenant else {
        tracing::error!(
            claimed = claimed.len(),
            "the unused-chunk check ran with no tenant set; nothing is deleted"
        );
        return Err(AppError::internal(
            "the unused-chunk check ran with no tenant set",
        ));
    };
    let ids: Vec<Uuid> = claimed.iter().map(|row| row.id).collect();
    let claimed_at: Vec<DateTime<Utc>> = claimed.iter().map(|row| row.next_attempt_at).collect();
    sqlx::query_scalar(CHECK_CLAIMED_SQL)
        .bind(&ids)
        .bind(&claimed_at)
        .bind(tenant)
        .fetch_all(&mut *conn)
        .await
        .db("check_claimed")
}

/// `check_claimed_on` in its own tenant transaction (`tenant_tx` sets `mindmount.tenant`).
pub async fn check_claimed(db: &Db, tenant: TenantId, claimed: &[Claimed]) -> AppResult<Vec<Uuid>> {
    let mut tx = db.tenant_tx(tenant).await?;
    let unused = check_claimed_on(&mut tx, claimed).await?;
    tx.commit().await?;
    Ok(unused)
}
