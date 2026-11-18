//! The feed's reads of `changes` (spec Design §1). A check reads, in one read-only
//! `REPEATABLE READ` transaction, the rows of every tenant that became visible since the
//! instance's last snapshot; a catch-up reads one tenant's rows between a mount's cursor and
//! that snapshot, under row-level security. Both read by `changes.xid`, as PgQ does: a
//! transaction still in progress at a snapshot is read once, by the first read whose snapshot
//! sees it committed, however late it commits.

use std::collections::HashMap;
use std::time::Duration;

use mindmount_proto::ids::{CarrierId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::ChangeOp;
use sqlx::{AssertSqlSafe, PgExecutor, PgPool, Postgres, Transaction};

use crate::db::scope_to_tenant;
use crate::error::{AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::telemetry;

/// The savepoint a check opens right after its statement timeout, before its snapshot's first
/// read. A statement that fails aborts only what came after it: rolling back to it keeps the
/// transaction and its snapshot (the repeatable-read snapshot belongs to the transaction, not
/// the savepoint, so a rollback to it keeps the same snapshot), and the check can read again
/// on it (`feed::groups::read_groups`). It costs no round trip: it goes with the opening.
pub const CHECK_SAVEPOINT: &str = "feed_check";

/// SQLSTATE class 22, data exception: Postgres's `pg_snapshot` input refused the text.
const DATA_EXCEPTION_CLASS: &str = "22";

/// Longest cursor text a mount may send. A real snapshot is `xmin:xmax:xip,...` with a short
/// list of in-flight transactions; the limit keeps a hostile mount from making Postgres parse
/// a message-sized string for each subscribe. A longer cursor is answered like one Postgres
/// refuses: `start_over`, and nothing reaches the database.
const MAX_CURSOR_BYTES: usize = 8 * 1024;

fn within_cursor_limit(text: &str) -> bool {
    text.len() <= MAX_CURSOR_BYTES
}

/// A Postgres snapshot (`pg_snapshot`, `xmin:xmax:xip,...`) as text: the feed cursor. It
/// comes only from Postgres, as a check's snapshot or through `parse`'s cast, so every value
/// is one the `pg_snapshot` input accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedSnapshot(String);

impl FeedSnapshot {
    /// `text` as Postgres reads it with a `::pg_snapshot` cast, or `None` when the cast
    /// refuses it: a cursor the mount sent that is not a snapshot is answered `start_over`,
    /// and never reaches a read.
    pub async fn parse(conn: impl PgExecutor<'_>, text: &str) -> AppResult<Option<Self>> {
        if !within_cursor_limit(text) {
            return Ok(None);
        }
        telemetry::count_feed_statements(1);
        let parsed = sqlx::query_scalar("SELECT $1::pg_snapshot::text")
            .bind(text)
            .fetch_one(conn)
            .await;
        match parsed {
            Ok(snapshot) => Ok(Some(Self(snapshot))),
            Err(error) if is_data_exception(&error) => Ok(None),
            Err(error) => Err(error).db("parse feed cursor"),
        }
    }

    /// The database's snapshot now, outside any check: the starting snapshot of an instance
    /// that has none (spec decision 12).
    pub async fn current(conn: impl PgExecutor<'_>) -> AppResult<Self> {
        telemetry::count_feed_statements(1);
        sqlx::query_scalar("SELECT pg_current_snapshot()::text")
            .fetch_one(conn)
            .await
            .map(Self)
            .db("take feed snapshot")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The first transaction id not yet started at the snapshot. The text always comes from
    /// Postgres, so it parses; were it not to, the largest value makes the snapshot look
    /// ahead of every other, which answers `start_over`, never a skipped row.
    pub fn xmax(&self) -> u64 {
        self.0
            .split(':')
            .nth(1)
            .and_then(|xmax| xmax.parse().ok())
            .unwrap_or(u64::MAX)
    }
}

fn is_data_exception(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|db| db.code())
        .is_some_and(|code| code.starts_with(DATA_EXCEPTION_CLASS))
}

/// A row of `changes` with what routing it needs: where it happened, under which carrier, and
/// what its node is now. A check's rows get their node facts under each tenant's row-level
/// security (`with_node_facts`); a catch-up reads them in its own statement.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct FeedRow {
    #[sqlx(rename = "tenant_id")]
    pub tenant: TenantId,
    pub op: ChangeOp,
    pub path: FsPath,
    pub old_path: Option<FsPath>,
    pub node_id: NodeId,
    /// The carrier the row was written under.
    #[sqlx(rename = "acl_node_id")]
    pub carrier: CarrierId,
    #[sqlx(rename = "old_acl_node_id")]
    pub old_carrier: Option<CarrierId>,
    /// The node's carrier now, `None` when the node is gone.
    #[sqlx(rename = "node_acl_node_id")]
    pub current_carrier: Option<CarrierId>,
    /// Whether the node is a link now, `None` when the node is gone.
    pub is_link: Option<bool>,
}

impl FeedRow {
    /// A link row: a link made or removed, or a change to a node that is still a link. A
    /// deleted node's `is_link` is `None`; its `unlink` row is known by its `op`.
    pub fn is_link_row(&self) -> bool {
        matches!(self.op, ChangeOp::Link | ChangeOp::Unlink) || self.is_link == Some(true)
    }
}

/// The opening statement of a check: one snapshot for every statement, read-only, the
/// statement timeout (`feed.check_statement_timeout_ms`) and `CHECK_SAVEPOINT`, in one round
/// trip.
fn open_check_sql(statement_timeout: Duration) -> AssertSqlSafe<String> {
    AssertSqlSafe(format!(
        "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY; \
         SET LOCAL statement_timeout = '{}ms'; SAVEPOINT {CHECK_SAVEPOINT}",
        statement_timeout.as_millis()
    ))
}

/// Opens a check's transaction and takes its snapshot, `S2`: two round trips. The
/// `Transaction` rolls back when it is dropped, so an error or a cancelled check never
/// returns a connection to the pool inside the check's snapshot or with a tenant set.
pub async fn open_check(
    pool: &PgPool,
    statement_timeout: Duration,
) -> AppResult<(Transaction<'static, Postgres>, FeedSnapshot)> {
    telemetry::count_feed_statements(1);
    let mut tx = pool
        .begin_with(open_check_sql(statement_timeout))
        .await
        .db("open feed check")?;
    let snapshot = FeedSnapshot::current(&mut *tx).await?;
    Ok((tx, snapshot))
}

/// The statements `mindmount_feed_rows` (migration `0010_change_feed.sql`) runs, `$1` being
/// `since` and `$2` the most rows each may read. Kept here because a SECURITY DEFINER function
/// is not inlined: planning `SELECT * FROM mindmount_feed_rows($1, $2)` shows only a function
/// scan, so query_plans plans these texts. The migration holds the same texts, which a test
/// checks.
///
/// The rows that started at or after `since`'s xmax: one range probe of `changes_xid` per
/// partition.
pub const FEED_NEW_RANGE_QUERY: &str = "\
SELECT c.tenant_id, c.op, c.path, c.old_path, c.node_id, c.acl_node_id, c.old_acl_node_id
FROM public.changes c
WHERE c.xid >= pg_catalog.pg_snapshot_xmax($1)
  AND c.xid < pg_catalog.pg_snapshot_xmax(pg_catalog.pg_current_snapshot())
LIMIT $2";

/// The rows of the transactions in progress at `since`: one lookup of `changes_xid` per
/// partition and transaction. Run only when there were any.
pub const FEED_IN_PROGRESS_QUERY: &str = "\
SELECT c.tenant_id, c.op, c.path, c.old_path, c.node_id, c.acl_node_id, c.old_acl_node_id
FROM public.changes c
WHERE c.xid = ANY(ARRAY(SELECT pg_catalog.pg_snapshot_xip($1)))
LIMIT $2";

/// The facts of one tenant's nodes (`$2`) the check routes by: the carrier now and whether the
/// node is a link. `mindmount_feed_nodes` runs it per tenant under row-level security, with
/// `g_tenant` and `g_nodes` for `$1` and `$2`.
pub const NODE_FACTS_SQL: &str = "SELECT n.id, n.acl_node_id, n.kind = 'link' FROM nodes n WHERE n.tenant_id = $1 AND n.id = ANY($2)";

/// The function's variables for `NODE_FACTS_SQL`'s parameters.
pub const NODE_FACTS_VARIABLES: [&str; 2] = ["g_tenant", "g_nodes"];

/// A row of `changes` as the check reads it across tenants: routing columns only.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ChangeRow {
    #[sqlx(rename = "tenant_id")]
    pub tenant: TenantId,
    pub op: ChangeOp,
    pub path: FsPath,
    pub old_path: Option<FsPath>,
    pub node_id: NodeId,
    #[sqlx(rename = "acl_node_id")]
    pub carrier: CarrierId,
    #[sqlx(rename = "old_acl_node_id")]
    pub old_carrier: Option<CarrierId>,
}

/// The rows of every tenant committed after `since` and visible in the check's snapshot, at
/// most `limit` from each of the read's two statements: a caller that asks one more than its
/// limit knows when it is over.
pub async fn new_rows(
    tx: &mut Transaction<'static, Postgres>,
    since: &FeedSnapshot,
    limit: usize,
) -> AppResult<Vec<ChangeRow>> {
    telemetry::count_feed_statements(1);
    sqlx::query_as("SELECT * FROM mindmount_feed_rows($1::pg_snapshot, $2)")
        .bind(since.as_str())
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&mut **tx)
        .await
        .db("read new feed rows")
}

/// The check's rows of the tenants `wanted` keeps, with their nodes' facts read under each
/// tenant's row-level security: one call for all of them, none when no row is kept. The other
/// tenants' rows are dropped unread.
pub async fn with_node_facts(
    tx: &mut Transaction<'static, Postgres>,
    rows: Vec<ChangeRow>,
    wanted: impl Fn(TenantId) -> bool,
) -> AppResult<Vec<FeedRow>> {
    let kept: Vec<ChangeRow> = rows.into_iter().filter(|row| wanted(row.tenant)).collect();
    if kept.is_empty() {
        return Ok(Vec::new());
    }
    let mut nodes: HashMap<TenantId, Vec<NodeId>> = HashMap::new();
    for row in &kept {
        nodes.entry(row.tenant).or_default().push(row.node_id);
    }
    let tenants: Vec<TenantId> = nodes.keys().copied().collect();
    let documents: Vec<String> = tenants
        .iter()
        .map(|tenant| {
            serde_json::json!({ "tenant": tenant.to_string(), "nodes": nodes[tenant] }).to_string()
        })
        .collect();
    telemetry::count_feed_statements(1);
    let facts: Vec<(i32, NodeId, CarrierId, bool)> =
        sqlx::query_as("SELECT * FROM mindmount_feed_nodes($1)")
            .bind(&documents)
            .fetch_all(&mut **tx)
            .await
            .db("read feed node facts")?;
    let mut known: HashMap<(TenantId, NodeId), (CarrierId, bool)> = HashMap::new();
    for (group, node, carrier, is_link) in facts {
        let tenant = usize::try_from(group)
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|n| tenants.get(n));
        if let Some(tenant) = tenant {
            known.insert((*tenant, node), (carrier, is_link));
        }
    }
    Ok(kept
        .into_iter()
        .map(|row| {
            let fact = known.get(&(row.tenant, row.node_id));
            FeedRow {
                tenant: row.tenant,
                op: row.op,
                path: row.path,
                old_path: row.old_path,
                node_id: row.node_id,
                carrier: row.carrier,
                old_carrier: row.old_carrier,
                current_carrier: fact.map(|(carrier, _)| *carrier),
                is_link: fact.map(|(_, is_link)| *is_link),
            }
        })
        .collect())
}

/// A catch-up's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatchUp {
    Rows(Vec<FeedRow>),
    /// More rows than the limit: the mount lists its folders again instead.
    StartOver,
}

/// The rows of one tenant not visible in `$2` (`from`) and visible in `$3` (`until`), at most
/// `$4`, under row-level security. The arms are the check's, each narrowed to the tenant so
/// that it reads `changes_tenant_xid`:
/// - Under row-level security only a leakproof condition goes into an index lookup, so
///   `from`'s xmax is a scalar sub-select, never a function of the parameter inline.
/// - `OFFSET 0` keeps a lateral subquery a probe per outer row, which the planner would
///   otherwise turn into a join that reads all of the tenant's rows:
///   - the in-progress arm is one probe of `(tenant_id, xid)` per transaction in progress at
///     `from`; as `xid = ANY(…)` the planner estimates a typical transaction's rows per value
///     and reads the whole tenant instead;
///   - each row's node is one primary-key probe, never a hash of the tenant's nodes; its
///     tenant is `$1`, not the row's, so the plan keeps only the tenant's partition.
/// - The new-range arm ends at `until`'s xmax, also a scalar sub-select, so a row started
///   after `until` is never read: every row read is one `until` may see, and the rows-read
///   limit counts exactly the rows read. A row in progress at `until` is in the range and
///   fails the visibility filter: the next check reads it.
pub const CATCH_UP_SQL: &str = "\
SELECT c.tenant_id, c.op, c.path, c.old_path, c.node_id, c.acl_node_id, c.old_acl_node_id,
       n.acl_node_id AS node_acl_node_id, n.kind = 'link' AS is_link
FROM changes c
LEFT JOIN LATERAL (
    SELECT n.acl_node_id, n.kind FROM nodes n
    WHERE n.tenant_id = $1 AND n.id = c.node_id
    OFFSET 0) n ON true
WHERE c.tenant_id = $1
  AND c.xid >= (SELECT pg_snapshot_xmax($2::pg_snapshot))
  AND c.xid < (SELECT pg_snapshot_xmax($3::pg_snapshot))
  AND pg_visible_in_snapshot(c.xid, $3::pg_snapshot)
UNION ALL
SELECT c.tenant_id, c.op, c.path, c.old_path, c.node_id, c.acl_node_id, c.old_acl_node_id,
       n.acl_node_id, n.kind = 'link'
FROM unnest(ARRAY(SELECT pg_snapshot_xip($2::pg_snapshot))) AS p(xid)
CROSS JOIN LATERAL (
    SELECT c.* FROM changes c
    WHERE c.tenant_id = $1 AND c.xid = p.xid
      AND pg_visible_in_snapshot(c.xid, $3::pg_snapshot)
    OFFSET 0) c
LEFT JOIN LATERAL (
    SELECT n.acl_node_id, n.kind FROM nodes n
    WHERE n.tenant_id = $1 AND n.id = c.node_id
    OFFSET 0) n ON true
LIMIT $4";

/// A catch-up: the rows of `tenant` committed after `from` and visible in `until`, read
/// under that tenant's row-level security, which this sets on `tx` and leaves set. More than
/// `limit` rows read, matched to a folder or not, is `StartOver`: the limit bounds the work
/// inside the shared check, and listing the folders again is cheaper. So is a `from` ahead of
/// `until` (a cursor from a database restored to an older state): nothing between them is
/// known, and an empty answer would trust the mount's cache across the restore.
pub async fn tenant_rows_between(
    tx: &mut Transaction<'static, Postgres>,
    tenant: TenantId,
    from: &FeedSnapshot,
    until: &FeedSnapshot,
    limit: usize,
) -> AppResult<CatchUp> {
    if from.xmax() > until.xmax() {
        return Ok(CatchUp::StartOver);
    }
    telemetry::count_feed_statements(2);
    telemetry::count_feed_catch_up();
    scope_to_tenant(tx, tenant).await?;
    let one_over_limit = i64::try_from(limit).unwrap_or(i64::MAX).saturating_add(1);
    let rows: Vec<FeedRow> = sqlx::query_as(CATCH_UP_SQL)
        .bind(tenant)
        .bind(from.as_str())
        .bind(until.as_str())
        .bind(one_over_limit)
        .fetch_all(&mut **tx)
        .await
        .db("read feed catch-up")?;
    if rows.len() > limit {
        return Ok(CatchUp::StartOver);
    }
    Ok(CatchUp::Rows(rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_of_exactly_the_limit_is_accepted_and_one_byte_more_is_not() {
        assert!(within_cursor_limit(&"1".repeat(MAX_CURSOR_BYTES)));
        assert!(!within_cursor_limit(&"1".repeat(MAX_CURSOR_BYTES + 1)));
    }

    #[tokio::test]
    async fn a_cursor_over_the_limit_is_not_a_snapshot_and_never_reaches_the_database() {
        // A pool that cannot connect: the call must answer before using it.
        let pool = PgPool::connect_lazy("postgres://unreachable.invalid/none").unwrap();
        let over = "1:".repeat(MAX_CURSOR_BYTES);
        assert!(FeedSnapshot::parse(&pool, &over).await.unwrap().is_none());
    }

    fn row(op: ChangeOp, is_link: Option<bool>) -> FeedRow {
        let node = NodeId::new_v4();
        FeedRow {
            tenant: TenantId::new_v4(),
            op,
            path: FsPath::parse("/a").unwrap(),
            old_path: None,
            node_id: node,
            carrier: node.as_carrier(),
            old_carrier: None,
            current_carrier: is_link.map(|_| node.as_carrier()),
            is_link,
        }
    }

    #[test]
    fn link_and_unlink_rows_and_rows_of_a_link_are_link_rows() {
        assert!(row(ChangeOp::Link, Some(true)).is_link_row());
        assert!(row(ChangeOp::Unlink, None).is_link_row());
        assert!(row(ChangeOp::Move, Some(true)).is_link_row());
        assert!(!row(ChangeOp::Write, Some(false)).is_link_row());
        assert!(!row(ChangeOp::Delete, None).is_link_row());
    }

    #[test]
    fn xmax_is_the_second_field_and_an_unreadable_one_is_ahead_of_all() {
        assert_eq!(FeedSnapshot("10:12:10,11".to_owned()).xmax(), 12);
        assert_eq!(FeedSnapshot("5:5:".to_owned()).xmax(), 5);
        assert_eq!(FeedSnapshot("junk".to_owned()).xmax(), u64::MAX);
    }

    #[test]
    fn a_check_opens_read_only_on_one_snapshot_with_the_statement_timeout_and_a_savepoint() {
        assert_eq!(
            open_check_sql(Duration::from_millis(1_000)).0,
            "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY; \
             SET LOCAL statement_timeout = '1000ms'; SAVEPOINT feed_check"
        );
    }
}
