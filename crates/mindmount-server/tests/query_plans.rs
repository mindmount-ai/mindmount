//! Guards the index rule under row-level security: as the app role, no hot query may plan a
//! `Seq Scan` on the tenant's partition of `nodes`, `changes`, `snapshots` or
//! `idempotency_keys`. Each query is
//! planned twice: with its values bound (a custom plan) and as a generic plan, which is what
//! a prepared statement settles on after a few executions. A statement of `POST /v1/batch`
//! that a batch without deletes runs is also planned as that batch runs it: a generic plan
//! from the first call, pruned at start.

#[allow(dead_code)] // this binary uses a few of the shared helpers
mod common;

use std::time::Duration;

use chrono::{DateTime, Utc};
use common::{TestApp, neighbour_roots_sql};
use mindmount_proto::path::FsPath;
use mindmount_server::jobs::{
    DELETE_LOCKED_SQL, LOCK_UNREFERENCED_SQL, PRUNE_IDEMPOTENCY_SQL, PRUNE_SNAPSHOTS_SQL,
};
use mindmount_server::store::advisory_locks::LOCK_PATHS_READING_SETTINGS_SQL;
use mindmount_server::store::audit::CHANGES_AND_KEYS_SQL;
use mindmount_server::store::batch::{
    BATCH_PREFETCH_SQL, DELETE_NODES_SQL, KEY_HOLDERS_SQL, insert_files_returning_sql,
    update_files_returning_sql,
};
use mindmount_server::store::files::READ_CONTENT_SQL;
use mindmount_server::store::folders::LINKS_INTO_SUBTREE_SQL;
use mindmount_server::store::history::{CHANGES_SQL, SNAPSHOT_SQL, VERSIONS_SQL};
use mindmount_server::store::idempotency::{RECALL_SQL, REMEMBER_KEYS_SQL};
use mindmount_server::store::ids::TenantId;
use mindmount_server::store::listing::{
    EXISTING_FOLDERS_SQL, LIST_CHILDREN_SQL, READABLE_DESCENDANTS_SQL,
};
use mindmount_server::store::moves::LINKS_IN_SUBTREE_SQL;
use mindmount_server::store::node::{HAS_DESCENDANTS_SQL, nodes_at_paths_sql};
use mindmount_server::store::search::SCOPES_SQL;
use mindmount_server::store::search::glob::{BASENAME_PAGE_SQL, RANGE_PAGE_SQL};
use mindmount_server::store::search::grep::GREP_PAGE_SQL;
use mindmount_server::store::stat::STAT_SQL;
use serde_json::Value;
use sqlx::postgres::PgArguments;
use sqlx::query::QueryScalar;
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

const SEEDED_FILES: i64 = 20_000;
const FOLDERS: i64 = 100;
/// Hash partitions are shared by many tenants, so the tenant under test gets neighbours in
/// its partitions: a query that reads all of a tenant's rows must still reach them by index,
/// and a generic plan estimates `tenant_id = $1` as in a shared partition.
const NEIGHBOURS: i64 = 20;
const FILES_PER_NEIGHBOUR: i64 = 5_000;
const BLOB_FILE_EVERY: i64 = 10;
const UNREFERENCED_BLOBS: i64 = 50;
const GUARDED_TABLES: [&str; 4] = ["nodes", "changes", "snapshots", "idempotency_keys"];
const PAGE: i64 = 101;
/// Partition indexes are named after their columns: `changes_pN_tenant_id_old_path_id_idx`.
const OLD_PATH_INDEX_COLUMN: &str = "old_path";
/// The carrier index on a partition is named after its columns: `nodes_p2_acl_node_id_tenant_id_idx`.
const CARRIER_INDEX: &str = "acl_node_id_tenant_id_idx";
/// What the foreign key on `(tenant_id, acl_node_id)` runs when a node is deleted.
const CARRIER_REFERENCES_SQL: &str =
    "SELECT 1 FROM nodes x WHERE acl_node_id = $1 AND tenant_id = $2 FOR KEY SHARE OF x";

/// The path index of `nodes` on a partition: `nodes_p2_tenant_id_path_acl_node_id_kind_...`.
const NODES_PATH_INDEX: &str = "tenant_id_path";
/// Every index of `acl_entries` on a partition starts with the partition's name.
const ACL_ENTRIES_INDEX: &str = "acl_entries_p";
/// The `target_id` index on a partition: `nodes_p2_tenant_id_target_id_idx`.
const TARGET_INDEX_COLUMN: &str = "target_id";
/// The idempotency retention the batch statements are planned with.
const RETENTION: Duration = Duration::from_secs(86_400);
/// The name of the statement a batch query is prepared under to plan it as the batch runs it.
const BATCH_STATEMENT: &str = "batch_generic";
/// The caller of the planned stats: no ACL bypass, so the ACL part is planned.
const STAT_PRINCIPAL: &str = "alice";

/// The tenant under test, as a seeding set.
const TENANT: &str = "(SELECT $1::uuid AS t)";
/// The neighbour tenants, as a seeding set.
const NEIGHBOUR_TENANTS: &str =
    "(SELECT tenant_id AS t FROM nodes WHERE tenant_id <> $1 AND path = '/')";

/// For each tenant in `tenants` (a subquery with column `t`): folders `/kb` and
/// `/kb/f0`..`/kb/f99` (anchors) holding `files` files (every tenth one blob-stored), a
/// `traverse` link in each folder to the next one, a `create` change per node, a `move`
/// change per tenth file, a snapshot per fourth `create`, and some unreferenced blobs.
fn seed_sql(tenants: &str, files: i64) -> Vec<String> {
    let root = "(SELECT r.id FROM nodes r WHERE r.tenant_id = st.t AND r.path = '/')";
    let in_set = format!("IN (SELECT t FROM {tenants} st)");
    vec![
        format!(
            "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, created_by, modified_by)
             SELECT st.t, d.p, 'dir', {root}, 's', 's'
             FROM {tenants} st
             CROSS JOIN (SELECT '/kb' AS p UNION ALL
                         SELECT '/kb/f' || j FROM generate_series(0, {FOLDERS} - 1) j) d"
        ),
        format!(
            "INSERT INTO blobs (tenant_id, sha256, object_key, size_bytes, last_used_at)
             SELECT st.t, sha256(int8send(i)), 'k' || i, 1, now() - interval '30 days'
             FROM {tenants} st CROSS JOIN generate_series(1, {files} + {UNREFERENCED_BLOBS}) i
             WHERE i % {BLOB_FILE_EVERY} = 0 OR i > {files}"
        ),
        format!(
            "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content_text,
                                blob_sha256, content_sha256, size_bytes, created_by, modified_by)
             SELECT st.t, '/kb/f' || (i % {FOLDERS}) || '/doc' || i || '.md', 'file', {root},
                    CASE WHEN i % {BLOB_FILE_EVERY} = 0 THEN NULL ELSE 'x' END,
                    CASE WHEN i % {BLOB_FILE_EVERY} = 0 THEN sha256(int8send(i)) END,
                    sha256('x'::bytea), 1, 's', 's'
             FROM {tenants} st CROSS JOIN generate_series(1, {files}) i"
        ),
        format!(
            "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id,
                                created_by, modified_by)
             SELECT st.t, '/kb/f' || j || '/next', 'link',
                    (SELECT id FROM nodes WHERE tenant_id = st.t
                       AND path = '/kb/f' || ((j + 1) % {FOLDERS})),
                    true, {root}, 's', 's'
             FROM {tenants} st CROSS JOIN generate_series(0, {FOLDERS} - 1) j"
        ),
        format!(
            "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id, actor)
             SELECT n.tenant_id, gen_random_uuid(), n.id, 'create', n.path, n.acl_node_id, 's'
             FROM nodes n WHERE n.tenant_id {in_set}"
        ),
        format!(
            "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, old_path,
                                  acl_node_id, old_acl_node_id, actor)
             SELECT n.tenant_id, gen_random_uuid(), n.id, 'move', n.path, '/old' || n.path,
                    n.acl_node_id, n.acl_node_id, 's'
             FROM nodes n
             WHERE n.tenant_id {in_set} AND n.kind = 'file' AND n.path LIKE '%0.md'"
        ),
        format!(
            "INSERT INTO snapshots (tenant_id, change_id, node_id, acl_node_id, content,
                                    content_sha256, size_bytes, created_at)
             SELECT c.tenant_id, c.id, c.node_id, c.acl_node_id, 'x'::bytea,
                    sha256('x'::bytea), 1, now() - interval '30 days'
             FROM changes c JOIN nodes n ON n.tenant_id = c.tenant_id AND n.id = c.node_id
             WHERE c.tenant_id {in_set} AND c.op = 'create' AND n.kind = 'file'
               AND c.id % 4 = 0"
        ),
        format!(
            "INSERT INTO idempotency_keys (tenant_id, key, actor, operation, paths, status,
                                           created_at)
             SELECT st.t, gen_random_uuid(), 's', 'put', ARRAY['/kb/doc' || i || '.md'], 200,
                    now() - (i % 48) * interval '1 hour'
             FROM {tenants} st CROSS JOIN generate_series(1, {files}) i"
        ),
    ]
}

struct Seeded {
    app: TestApp,
    tenant: TenantId,
    root: Uuid,
    doc: Uuid,
    snapshot: i64,
}

async fn seeded() -> Seeded {
    let app = TestApp::spawn().await;
    app.owner_sql(&neighbour_roots_sql(NEIGHBOURS)).await;
    for sql in seed_sql(NEIGHBOUR_TENANTS, FILES_PER_NEIGHBOUR) {
        app.owner_sql(&sql).await;
    }
    for sql in seed_sql(TENANT, SEEDED_FILES) {
        app.owner_sql(&sql).await;
    }
    app.owner_raw(
        "ANALYZE nodes; ANALYZE changes; ANALYZE snapshots; ANALYZE blobs;
         ANALYZE idempotency_keys;",
    )
    .await;
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let (root, doc, snapshot): (Uuid, Uuid, i64) = sqlx::query_as(
        "SELECT (SELECT id FROM nodes WHERE path = '/'),
                (SELECT id FROM nodes WHERE path = '/kb/f7/doc1507.md'),
                (SELECT max(change_id) FROM snapshots)",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    Seeded {
        app,
        tenant,
        root,
        doc,
        snapshot,
    }
}

/// What a plan may not do on the tenant's partitions.
struct Guard {
    /// The tenant's partition of each guarded table.
    partitions: Vec<String>,
    /// Partial indexes on those partitions: each holds a subset of the tenant's rows (links,
    /// blob references, moves), so scanning the tenant's part of one is bounded by design.
    partial_indexes: Vec<String>,
}

impl Guard {
    /// All guarded tables share the hash, so the `nodes` partition's remainder names the rest.
    async fn load(tx: &mut Transaction<'static, Postgres>) -> Self {
        let nodes_partition: String =
            sqlx::query_scalar("SELECT tableoid::regclass::text FROM nodes LIMIT 1")
                .fetch_one(&mut **tx)
                .await
                .unwrap();
        let remainder = nodes_partition.strip_prefix("nodes").unwrap();
        let partitions: Vec<String> = GUARDED_TABLES
            .iter()
            .map(|table| format!("{table}{remainder}"))
            .collect();
        let partial_indexes = sqlx::query_scalar(
            "SELECT indexrelid::regclass::text FROM pg_index
             WHERE indpred IS NOT NULL AND indrelid::regclass::text = ANY($1)",
        )
        .bind(&partitions)
        .fetch_all(&mut **tx)
        .await
        .unwrap();
        Self {
            partitions,
            partial_indexes,
        }
    }

    fn is_guarded_index(&self, index: &str) -> bool {
        self.partitions
            .iter()
            .any(|partition| index.starts_with(&format!("{partition}_")))
            && !self.partial_indexes.iter().any(|partial| partial == index)
    }

    /// Full scans of a guarded partition, and, unless the query reads the whole tenant by
    /// design, index scans that only narrow to the tenant (they read all of its rows).
    fn violations(&self, plan: &Value, tenant_wide: bool, found: &mut Vec<String>) {
        match plan {
            Value::Object(node) => {
                let field = |name: &str| node.get(name).and_then(Value::as_str).unwrap_or("");
                let node_type = field("Node Type");
                let relation = field("Relation Name");
                let index = field("Index Name");
                if node_type == "Seq Scan" && self.partitions.iter().any(|p| p == relation) {
                    found.push(format!("Seq Scan on {relation}"));
                }
                if !tenant_wide
                    && self.is_guarded_index(index)
                    && only_narrows_tenant(field("Index Cond"))
                {
                    found.push(format!("{node_type} of all the tenant's rows in {index}"));
                }
                node.values()
                    .for_each(|value| self.violations(value, tenant_wide, found));
            }
            Value::Array(items) => items
                .iter()
                .for_each(|value| self.violations(value, tenant_wide, found)),
            _ => {}
        }
    }
}

/// Whether an index condition compares no column but `tenant_id`, as in
/// `(tenant_id = $1)`.
fn only_narrows_tenant(index_cond: &str) -> bool {
    let mut columns = index_cond.split('(').filter_map(|part| {
        let mut words = part.split_whitespace();
        let column = words.next()?;
        let operator = words.next()?;
        ["=", "<", ">", "<=", ">="]
            .contains(&operator)
            .then_some(column)
    });
    let mut narrowed = false;
    columns.all(|column| {
        narrowed = true;
        column == "tenant_id"
    }) && narrowed
}

/// Whether some node of `plan` reads `relation_prefix` (a table or one of its partitions)
/// without an index.
fn seq_scans(plan: &Value, relation_prefix: &str) -> bool {
    match plan {
        Value::Object(node) => {
            let field = |name: &str| node.get(name).and_then(Value::as_str).unwrap_or("");
            (field("Node Type") == "Seq Scan"
                && field("Relation Name").starts_with(relation_prefix))
                || node.values().any(|value| seq_scans(value, relation_prefix))
        }
        Value::Array(items) => items.iter().any(|value| seq_scans(value, relation_prefix)),
        _ => false,
    }
}

/// The unique indexes an `INSERT … ON CONFLICT` plan names as its arbiters.
fn arbiters(plan: &Value) -> Vec<String> {
    match plan {
        Value::Object(node) => node
            .get("Conflict Arbiter Indexes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|name| name.as_str().map(str::to_owned))
            .chain(node.values().flat_map(arbiters))
            .collect(),
        Value::Array(items) => items.iter().flat_map(arbiters).collect(),
        _ => Vec::new(),
    }
}

/// Whether some node of `plan` scans an index whose name contains `fragment`.
fn uses_index(plan: &Value, fragment: &str) -> bool {
    index_names(plan)
        .iter()
        .any(|index| index.contains(fragment))
}

/// Whether some node of `plan` left out partitions when the executor started: the pruning
/// on `tenant_id` a generic plan does at run time.
fn prunes_at_start(plan: &Value) -> bool {
    match plan {
        Value::Object(node) => {
            node.get("Subplans Removed")
                .and_then(Value::as_i64)
                .is_some_and(|removed| removed > 0)
                || node.values().any(prunes_at_start)
        }
        Value::Array(items) => items.iter().any(prunes_at_start),
        _ => false,
    }
}

/// Whether some node of `plan` scans the primary key of a partition of `table`.
fn uses_primary_key(plan: &Value, table: &str) -> bool {
    index_names(plan)
        .iter()
        .any(|name| name.starts_with(&format!("{table}_p")) && name.ends_with("_pkey"))
}

/// The names of the indexes `plan` scans.
fn index_names(plan: &Value) -> Vec<String> {
    match plan {
        Value::Object(node) => node
            .get("Index Name")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .into_iter()
            .chain(node.values().flat_map(index_names))
            .collect(),
        Value::Array(items) => items.iter().flat_map(index_names).collect(),
        _ => Vec::new(),
    }
}

type Explain<'q> = QueryScalar<'q, Postgres, Value, PgArguments>;

struct Planner {
    tx: Transaction<'static, Postgres>,
    guard: Guard,
    failures: Vec<String>,
}

impl Planner {
    /// A tenant transaction as the app role, where row-level security applies.
    async fn open(seeded: &Seeded) -> Self {
        let mut tx = seeded.app.state.db.tenant_tx(seeded.tenant).await.unwrap();
        let rls_active: bool = sqlx::query_scalar("SELECT row_security_active('nodes')")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert!(
            rls_active,
            "the plans must be taken under row-level security"
        );
        let guard = Guard::load(&mut tx).await;
        Self {
            tx,
            guard,
            failures: Vec::new(),
        }
    }

    /// A query that reads a narrow slice of the tenant.
    async fn check(
        &mut self,
        label: &str,
        sql: &str,
        bind: impl for<'q> FnOnce(Explain<'q>) -> Explain<'q>,
    ) -> [Value; 2] {
        self.plan_both(label, sql, bind, false).await
    }

    /// A background job that reads all of the tenant's rows: by index, never a full scan.
    async fn check_tenant_wide(
        &mut self,
        label: &str,
        sql: &str,
        bind: impl for<'q> FnOnce(Explain<'q>) -> Explain<'q>,
    ) {
        self.plan_both(label, sql, bind, true).await;
    }

    /// Plans `sql` with its values bound, then as a generic plan: sqlx prepares statements,
    /// and Postgres may settle on a generic plan after a few executions.
    async fn plan_both(
        &mut self,
        label: &str,
        sql: &str,
        bind: impl for<'q> FnOnce(Explain<'q>) -> Explain<'q>,
        tenant_wide: bool,
    ) -> [Value; 2] {
        let explain = format!("EXPLAIN (FORMAT JSON) {sql}");
        let custom: Value = bind(sqlx::query_scalar(sqlx::AssertSqlSafe(explain)))
            .fetch_one(&mut *self.tx)
            .await
            .unwrap_or_else(|error| panic!("{label}: {error}"));
        self.record(&format!("{label} (custom plan)"), &custom, tenant_wide);

        let explain = format!("EXPLAIN (GENERIC_PLAN, FORMAT JSON) {sql}");
        let row = sqlx::raw_sql(sqlx::AssertSqlSafe(explain))
            .fetch_one(&mut *self.tx)
            .await
            .unwrap_or_else(|error| panic!("{label} (generic plan): {error}"));
        let generic: Value = row.try_get(0).unwrap();
        self.record(&format!("{label} (generic plan)"), &generic, tenant_wide);
        [custom, generic]
    }

    /// A statement of `POST /v1/batch`: planned both ways, then as the batch runs it.
    async fn check_batch(
        &mut self,
        label: &str,
        sql: &str,
        bind: impl for<'q> Fn(Explain<'q>) -> Explain<'q>,
    ) -> [Value; 3] {
        let [custom, generic] = self.plan_both(label, sql, &bind, false).await;
        let executed = self.plan_generic_executed(label, sql, &bind).await;
        [custom, generic, executed]
    }

    /// Plans `sql` as a batch's transaction runs it (`tenant_tx_generic_plans`): a prepared
    /// statement under `plan_cache_mode = force_generic_plan`, executed with `bind`'s values.
    /// Unlike `EXPLAIN (GENERIC_PLAN)`, which skips the pruning at executor start since
    /// Postgres 16 and lists every partition, the plan shows the partitions it left out.
    async fn plan_generic_executed(
        &mut self,
        label: &str,
        sql: &str,
        bind: impl for<'q> FnOnce(Explain<'q>) -> Explain<'q>,
    ) -> Value {
        let label = format!("{label} (generic plan, executed)");
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "SET LOCAL plan_cache_mode = force_generic_plan;
             PREPARE {BATCH_STATEMENT} AS {sql}"
        )))
        .execute(&mut *self.tx)
        .await
        .unwrap_or_else(|error| panic!("{label}: {error}"));
        let types: Vec<String> = sqlx::query_scalar(
            "SELECT parameter_types::text[] FROM pg_prepared_statements WHERE name = $1",
        )
        .bind(BATCH_STATEMENT)
        .fetch_one(&mut *self.tx)
        .await
        .unwrap();
        // `EXECUTE` takes no bound values: Postgres renders `bind`'s values as literals of
        // the prepared statement's parameter types first.
        let literals = types
            .iter()
            .enumerate()
            .map(|(index, kind)| {
                let n = index + 1;
                format!("quote_nullable(${n}::{kind}) || '::{kind}'")
            })
            .collect::<Vec<_>>()
            .join(", ");
        let literals: Value = bind(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT to_jsonb(ARRAY[{literals}])"
        ))))
        .fetch_one(&mut *self.tx)
        .await
        .unwrap_or_else(|error| panic!("{label}: {error}"));
        let literals: Vec<String> = serde_json::from_value(literals).unwrap();
        let explain = format!(
            "EXPLAIN (FORMAT JSON) EXECUTE {BATCH_STATEMENT}({})",
            literals.join(", ")
        );
        let row = sqlx::raw_sql(sqlx::AssertSqlSafe(explain))
            .fetch_one(&mut *self.tx)
            .await
            .unwrap_or_else(|error| panic!("{label}: {error}"));
        let plan: Value = row.try_get(0).unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DEALLOCATE {BATCH_STATEMENT}")))
            .execute(&mut *self.tx)
            .await
            .unwrap();
        self.record(&label, &plan, false);
        plan
    }

    fn record(&mut self, label: &str, plan: &Value, tenant_wide: bool) {
        let mut found = Vec::new();
        self.guard.violations(plan, tenant_wide, &mut found);
        if !found.is_empty() {
            self.failures
                .push(format!("{label} plans {found:?}:\n{plan:#}"));
        }
    }

    fn assert_indexed(self) {
        assert!(
            self.failures.is_empty(),
            "{} plans scan more than they need:\n{}",
            self.failures.len(),
            self.failures.join("\n\n")
        );
    }
}

#[tokio::test]
async fn hot_queries_use_indexes_as_the_rls_role() {
    let seeded = seeded().await;
    let (tenant, doc, snapshot) = (seeded.tenant, seeded.doc, seeded.snapshot);
    let mut planner = Planner::open(&seeded).await;
    let folder = FsPath::parse("/kb/f7").unwrap();
    let (lo, hi) = folder.descendant_bounds();
    let chain: Vec<String> = folder
        .join("doc1507.md")
        .unwrap()
        .ancestors_and_self()
        .iter()
        .map(|path| path.as_str().to_owned())
        .collect();
    let readable = Some(vec![seeded.root]);
    let no_time = Option::<DateTime<Utc>>::None;
    let long_ago = Utc::now() - chrono::Duration::days(7);

    // The resolve, which the batch runs too.
    let plans = planner
        .check_batch("resolve chain", &nodes_at_paths_sql(), |q| {
            q.bind(tenant).bind(chain.clone())
        })
        .await;
    let executed = &plans[2];
    assert!(
        uses_index(executed, NODES_PATH_INDEX) && prunes_at_start(executed),
        "the resolve, as a batch runs it, does not use the nodes path index and prune at \
         start:\n{executed:#}"
    );
    planner
        .check("read content", READ_CONTENT_SQL, |q| {
            q.bind(tenant).bind(doc)
        })
        .await;
    planner
        .check("has descendants", HAS_DESCENDANTS_SQL, |q| {
            q.bind(tenant).bind(lo.clone()).bind(hi.clone())
        })
        .await;
    planner
        .check("readable descendants", READABLE_DESCENDANTS_SQL, |q| {
            q.bind(tenant)
                .bind(lo.clone())
                .bind(hi.clone())
                .bind(readable.clone())
        })
        .await;
    let deep_file = folder.join("doc1507.md").unwrap();
    let missing_name = folder.join("missing.md").unwrap();
    for (label, path) in [
        ("stat: a deep file", deep_file),
        ("stat: a missing name", missing_name),
    ] {
        let chain: Vec<String> = path
            .ancestors_and_self()
            .iter()
            .map(|step| step.as_str().to_owned())
            .collect();
        let (below_lo, below_hi) = path.descendant_bounds();
        let plans = planner
            .check(label, &STAT_SQL, |q| {
                q.bind(tenant)
                    .bind(chain)
                    .bind(STAT_PRINCIPAL)
                    .bind(Vec::<String>::new())
                    .bind(below_lo)
                    .bind(below_hi)
                    .bind(false)
            })
            .await;
        for plan in &plans {
            assert!(
                uses_index(plan, NODES_PATH_INDEX) && uses_index(plan, ACL_ENTRIES_INDEX),
                "{label} does not use the nodes path index and an acl_entries index:\n{plan:#}"
            );
            assert!(
                !seq_scans(plan, "acl_entries"),
                "{label} reads acl_entries without an index:\n{plan:#}"
            );
        }
    }
    planner
        .check("list children", LIST_CHILDREN_SQL, |q| {
            q.bind(tenant)
                .bind(lo.clone())
                .bind(hi.clone())
                .bind(readable.clone())
                .bind(folder.child_prefix())
                .bind(2 * PAGE)
                .bind(Option::<String>::None)
                .bind(PAGE)
        })
        .await;
    planner
        .check("existing folders", EXISTING_FOLDERS_SQL, |q| {
            q.bind(tenant)
                .bind(vec!["f7".to_owned()])
                .bind(vec![lo.clone()])
                .bind(vec![hi.clone()])
                .bind(readable.clone())
        })
        .await;
    planner
        .check("links in subtree", LINKS_IN_SUBTREE_SQL, |q| {
            q.bind(tenant)
                .bind(folder.as_str().to_owned())
                .bind(lo.clone())
                .bind(hi.clone())
        })
        .await;
    planner
        .check("links into subtree", LINKS_INTO_SUBTREE_SQL, |q| {
            q.bind(tenant)
                .bind(folder.as_str().to_owned())
                .bind(lo.clone())
                .bind(hi.clone())
        })
        .await;
    for recursive in [false, true] {
        let path = if recursive {
            "/kb/f7"
        } else {
            "/kb/f7/doc1507.md"
        };
        let plans = planner
            .check(
                &format!("changes (recursive: {recursive})"),
                CHANGES_SQL,
                |q| {
                    q.bind(tenant)
                        .bind(path)
                        .bind(recursive)
                        .bind(lo.clone())
                        .bind(hi.clone())
                        .bind(no_time)
                        .bind(no_time)
                        .bind(Option::<String>::None)
                        .bind(Option::<String>::None)
                        .bind(Option::<i64>::None)
                        .bind(readable.clone())
                        .bind(PAGE)
                },
            )
            .await;
        // The `old_path` arms of the `OR` reach moves through their own partial index (a
        // `BitmapOr` with the `path` arms), not by walking all of the tenant's changes.
        for plan in &plans {
            assert!(
                uses_index(plan, OLD_PATH_INDEX_COLUMN),
                "changes (recursive: {recursive}) does not use the old_path index:\n{plan:#}"
            );
        }
    }
    planner
        .check("snapshot", SNAPSHOT_SQL, |q| q.bind(tenant).bind(snapshot))
        .await;
    planner
        .check("versions", VERSIONS_SQL, |q| {
            q.bind(tenant)
                .bind(doc)
                .bind(readable.clone())
                .bind(None::<i64>)
                .bind(PAGE)
        })
        .await;

    let kb = FsPath::parse("/kb").unwrap();
    let (kb_lo, kb_hi) = kb.descendant_bounds();
    for allowed in [None, Some(vec![kb.as_str().to_owned()])] {
        let allowed_lows = allowed.as_ref().map(|_| vec![kb_lo.clone()]);
        let allowed_highs = allowed.as_ref().map(|_| vec![kb_hi.clone()]);
        planner
            .check(
                &format!("search scopes (paths restricted: {})", allowed.is_some()),
                SCOPES_SQL,
                |q| {
                    q.bind(tenant)
                        .bind(kb.as_str().to_owned())
                        .bind(kb.as_str().to_owned())
                        .bind(kb_lo.clone())
                        .bind(kb_hi.clone())
                        .bind(readable.clone())
                        .bind(4_i32)
                        .bind(51_i64)
                        .bind(allowed)
                        .bind(allowed_lows)
                        .bind(allowed_highs)
                },
            )
            .await;
    }
    planner
        .check("glob basename page", BASENAME_PAGE_SQL, |q| {
            q.bind(tenant)
                .bind(Some("doc1507.md"))
                .bind(kb_lo.clone())
                .bind(kb_hi.clone())
                .bind(readable.clone())
                .bind(1_000_i64)
        })
        .await;
    planner
        .check("glob range page", RANGE_PAGE_SQL, |q| {
            q.bind(tenant)
                .bind(Option::<String>::None)
                .bind(lo.clone())
                .bind(hi.clone())
                .bind(readable.clone())
                .bind(1_000_i64)
        })
        .await;
    planner
        .check("grep page", GREP_PAGE_SQL, |q| {
            q.bind(tenant)
                .bind(lo.clone())
                .bind(hi.clone())
                .bind(readable.clone())
                .bind(Some(vec!["%needle%".to_owned()]))
                .bind(true)
                .bind(32_i64)
        })
        .await;

    planner
        .check("lock unreferenced blobs", LOCK_UNREFERENCED_SQL, |q| {
            q.bind(tenant).bind(long_ago).bind(1_000_i64)
        })
        .await;
    planner
        .check("delete locked blobs", DELETE_LOCKED_SQL, |q| {
            q.bind(tenant).bind(vec![vec![0_u8; 32]]).bind(long_ago)
        })
        .await;
    planner
        .check_tenant_wide("prune snapshots", PRUNE_SNAPSHOTS_SQL, |q| {
            q.bind(tenant).bind(long_ago).bind(10_i64)
        })
        .await;
    planner
        .check("recall idempotency key", RECALL_SQL, |q| {
            q.bind(tenant)
                .bind(Uuid::new_v4())
                .bind("s")
                .bind("put")
                .bind(vec!["/kb/doc1.md".to_owned()])
                .bind(long_ago)
        })
        .await;
    planner
        .check("prune idempotency keys", PRUNE_IDEMPOTENCY_SQL, |q| {
            q.bind(tenant).bind(long_ago)
        })
        .await;

    // The bulk statements of `POST /v1/batch`, each also as the batch runs it (a generic
    // plan, pruned at start). The lock statement reads `tenants`, which is tiny and not
    // guarded: the guard's check is the only one.
    planner
        .check_batch(
            "batch: lock and read settings",
            LOCK_PATHS_READING_SETTINGS_SQL,
            |q| {
                q.bind(vec![format!("{tenant}:/kb/doc1.md")])
                    .bind(vec![true])
                    .bind(tenant)
            },
        )
        .await;
    let new_deep = FsPath::parse("/kb/f7/new/deep/file.md").unwrap();
    let (new_lo, new_hi) = new_deep.descendant_bounds();
    // The guard refuses a sequential scan on the tenant's partitions of `nodes` and
    // `idempotency_keys`; each of the four reads must also reach its own index.
    let plans = planner
        .check_batch("batch: prefetch", BATCH_PREFETCH_SQL, |q| {
            q.bind(tenant)
                .bind(vec![new_deep.as_str().to_owned()])
                .bind(vec![new_lo.clone()])
                .bind(vec![new_hi.clone()])
                .bind(vec![seeded.root])
                .bind(vec![doc])
                .bind(vec![Uuid::new_v4(), Uuid::new_v4()])
                .bind(RETENTION)
                .bind(vec![doc])
        })
        .await;
    for plan in &plans {
        let names = index_names(plan);
        let uses = |table: &str, suffix: &str| {
            names
                .iter()
                .any(|name| name.starts_with(&format!("{table}_p")) && name.ends_with(suffix))
        };
        assert!(
            uses_index(plan, NODES_PATH_INDEX)
                && uses("nodes", "_pkey")
                && uses("idempotency_keys", "_pkey")
                && uses_index(plan, TARGET_INDEX_COLUMN),
            "the batch prefetch does not use the nodes path index, the nodes and \
             idempotency_keys primary keys and the target_id index:\n{plan:#}"
        );
    }
    assert!(
        prunes_at_start(&plans[2]),
        "the batch prefetch, as a batch runs it, does not prune at start:\n{:#}",
        plans[2]
    );
    planner
        .check("batch: external key holders", KEY_HOLDERS_SQL, |q| {
            q.bind(tenant).bind(vec!["src:1".to_owned()])
        })
        .await;
    let new_file = "/kb/f7/new.md".to_owned();
    planner
        .check_batch("batch: insert files", &insert_files_returning_sql(), |q| {
            q.bind(tenant)
                .bind(vec![new_file.clone()])
                .bind(vec![seeded.root])
                .bind(vec![Some("x".to_owned())])
                .bind(vec![None::<Vec<u8>>])
                .bind(vec![vec![0_u8; 32]])
                .bind(vec![1_i64])
                .bind(vec![None::<String>])
                .bind(vec![None::<Value>])
                .bind(vec![None::<String>])
                .bind("s")
        })
        .await;
    // A batch with a delete keeps Postgres's own choice of plans (`Batch::opening`), so the
    // delete is planned both ways, not as a forced generic plan.
    planner
        .check("batch: delete files", DELETE_NODES_SQL, |q| {
            q.bind(tenant).bind(vec![doc])
        })
        .await;
    let update = planner
        .check_batch("batch: update files", &update_files_returning_sql(), |q| {
            q.bind(tenant)
                .bind(vec![doc])
                .bind(vec![Some("x".to_owned())])
                .bind(vec![None::<Vec<u8>>])
                .bind(vec![vec![0_u8; 32]])
                .bind(vec![1_i64])
                .bind(vec![None::<String>])
                .bind(vec![None::<Value>])
                .bind(vec![None::<String>])
                .bind("s")
        })
        .await;
    let plan = &update[2];
    assert!(
        uses_primary_key(plan, "nodes") && prunes_at_start(plan) && !seq_scans(plan, "nodes"),
        "the batch update, as a batch runs it, does not reach nodes by its primary key and \
         prune at start:\n{plan:#}"
    );
    planner
        .check("batch: remember idempotency keys", REMEMBER_KEYS_SQL, |q| {
            q.bind(tenant)
                .bind(vec![Uuid::new_v4()])
                .bind("s")
                .bind(vec!["put".to_owned()])
                .bind(vec!["/kb/doc1.md".to_owned()])
                .bind(vec![201_i16])
                .bind(vec![None::<Value>])
                .bind(RETENTION)
        })
        .await;

    let plans = planner
        .check_batch("batch: changes and keys", &CHANGES_AND_KEYS_SQL, |q| {
            q.bind(tenant)
                .bind(vec![Uuid::new_v4()])
                .bind("s")
                .bind(vec!["put".to_owned()])
                .bind(vec!["/kb/doc1.md".to_owned()])
                .bind(vec![201_i16])
                .bind(vec![None::<Value>])
                .bind(RETENTION)
                .bind(Uuid::new_v4())
                .bind(None::<Value>)
                .bind(vec![doc])
                .bind(vec!["write".to_owned()])
                .bind(vec!["/kb/doc1.md".to_owned()])
                .bind(vec![None::<String>])
                .bind(vec![doc])
                .bind(vec![None::<Uuid>])
                .bind(vec![None::<Vec<u8>>])
                .bind(vec![None::<i64>])
        })
        .await;
    for plan in &plans {
        assert!(
            arbiters(plan)
                .iter()
                .all(|name| name.starts_with("idempotency_keys_p") && name.ends_with("_pkey"))
                && !arbiters(plan).is_empty(),
            "the key insert's arbiter is not the key's primary key:\n{plan:#}"
        );
    }

    // The foreign-key check a node delete makes: no node may name the deleted one as its
    // carrier. It must go through the carrier index, not read the tenant's partition. The
    // generic plan does here only because the neighbours' carriers share the partition: for
    // a tenant alone in its partition with one carrier it estimates every row and reads the
    // partition, which is why a batch with a delete does not force generic plans.
    let [custom, generic] = planner
        .check("carrier foreign-key check", CARRIER_REFERENCES_SQL, |q| {
            q.bind(doc).bind(tenant)
        })
        .await;
    for plan in [&custom, &generic] {
        assert!(
            uses_index(plan, CARRIER_INDEX),
            "the carrier check does not use {CARRIER_INDEX}:\n{plan:#}"
        );
    }

    planner.assert_indexed();
}
