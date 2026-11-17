//! Releasing chunks: which of a set of chunk ids no row of the tenant holds any more.
//!
//! Under row-level security Postgres uses an index only for leakproof operators, and `@>` is
//! not one, so the check runs in the definer function `mindmount_unused_chunks`
//! (`0011_chunked_storage.sql`), which reads the GIN indexes on `chunk_ids` as the table owner,
//! for the tenant the transaction is scoped to only.

use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::{AppResult, DbContext};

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
