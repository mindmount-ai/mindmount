//! Guards the index rule under row-level security: as the app role, no hot query may plan a
//! `Seq Scan` on the tenant's partition of `nodes`, `changes`, `versions`, `object_uploads`,
//! `object_deletes` or `idempotency_keys`. Each query is
//! planned twice: with its values bound (a custom plan) and as a generic plan, which is what
//! a prepared statement settles on after a few executions.

#[allow(dead_code)] // this binary uses a few of the shared helpers
mod common;

use agent_fs_proto::path::FsPath;
use agent_fs_server::jobs::{PRUNE_IDEMPOTENCY_SQL, PRUNE_VERSIONS_SQL};
use agent_fs_server::object_deletes::{
    BACK_OFF_SQL, FORGET_DELETED_SQL, LOCK_DUE_DELETES_SQL, QUEUE_STATS_SQL,
    RELEASE_STALE_UPLOADS_SQL,
};
use agent_fs_server::store::files::READ_CONTENT_SQL;
use agent_fs_server::store::folders::LINKS_INTO_SUBTREE_SQL;
use agent_fs_server::store::history::{CHANGES_SQL, VERSION_SQL, VERSIONS_SQL};
use agent_fs_server::store::idempotency::RECALL_SQL;
use agent_fs_server::store::ids::TenantId;
use agent_fs_server::store::listing::{
    EXISTING_FOLDERS_SQL, LIST_CHILDREN_SQL, READABLE_DESCENDANTS_SQL,
};
use agent_fs_server::store::moves::LINKS_IN_SUBTREE_SQL;
use agent_fs_server::store::node::{HAS_DESCENDANTS_SQL, nodes_at_paths_sql};
use agent_fs_server::store::objects::{
    DELETE_FILE_VERSIONS_SQL, DROP_CURRENT_VERSIONS_SQL, KEEP_CURRENT_VERSIONS_SQL,
    VERSION_OBJECT_KEY_SQL,
};
use agent_fs_server::store::search::SCOPES_SQL;
use agent_fs_server::store::search::glob::{BASENAME_PAGE_SQL, RANGE_PAGE_SQL};
use agent_fs_server::store::search::grep::GREP_PAGE_SQL;
use chrono::{DateTime, Utc};
use common::{TestApp, neighbour_roots_sql};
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
const GUARDED_TABLES: [&str; 6] = [
    "nodes",
    "changes",
    "versions",
    "object_uploads",
    "object_deletes",
    "idempotency_keys",
];
/// The delete grace the version statements bind, in seconds.
const GRACE_SECS: f64 = 3_600.0;
const PAGE: i64 = 101;
/// Partition indexes are named after their columns: `changes_pN_tenant_id_old_path_id_idx`.
const OLD_PATH_INDEX_COLUMN: &str = "old_path";

/// The tenant under test, as a seeding set.
const TENANT: &str = "(SELECT $1::uuid AS t)";
/// The neighbour tenants, as a seeding set.
const NEIGHBOUR_TENANTS: &str =
    "(SELECT tenant_id AS t FROM nodes WHERE tenant_id <> $1 AND path = '/')";

/// For each tenant in `tenants` (a subquery with column `t`): folders `/kb` and
/// `/kb/f0`..`/kb/f99` (anchors) holding `files` files (every tenth one blob-stored), a
/// `traverse` link in each folder to the next one, a `create` change per node, a `move`
/// change per tenth file, a current version per file (from its `create`), a kept
/// version per `move`, and per file a queued delete (half of them due) and a pending upload
/// (half of them stale).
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
            "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content, current_version_id,
                                content_sha256, size_bytes, created_by, modified_by)
             SELECT st.t, '/kb/f' || (i % {FOLDERS}) || '/doc' || i || '.md', 'file', {root},
                    CASE WHEN i % {BLOB_FILE_EVERY} = 0 THEN NULL ELSE 'x' END,
                    gen_random_uuid(), sha256('x'::bytea), 1, 's', 's'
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
            "INSERT INTO versions (tenant_id, id, node_id, change_id, acl_node_id, object_key,
                                   content_sha256, size_bytes, created_at)
             SELECT n.tenant_id, n.current_version_id, n.id, c.id, n.acl_node_id,
                    CASE WHEN n.content IS NULL THEN 'k' || n.id END, sha256('x'::bytea), 1,
                    now() - interval '30 days'
             FROM nodes n
             JOIN changes c ON c.tenant_id = n.tenant_id AND c.node_id = n.id AND c.op = 'create'
             WHERE n.tenant_id {in_set} AND n.kind = 'file'"
        ),
        format!(
            "INSERT INTO versions (tenant_id, node_id, change_id, acl_node_id, content,
                                   content_sha256, size_bytes, created_at, superseded_at)
             SELECT c.tenant_id, c.node_id, c.id, c.acl_node_id, 'x', sha256('x'::bytea), 1,
                    now() - interval '30 days', now() - interval '30 days'
             FROM changes c WHERE c.tenant_id {in_set} AND c.op = 'move'"
        ),
        format!(
            "INSERT INTO object_deletes (tenant_id, object_key, delete_after, next_attempt_at)
             SELECT st.t, 'd' || i, now(), now() + (i % 2 * 2 - 1) * interval '1 hour'
             FROM {tenants} st CROSS JOIN generate_series(1, {files}) i"
        ),
        format!(
            "INSERT INTO object_uploads (tenant_id, object_key, heartbeat_at)
             SELECT st.t, 'u' || i, now() - (i % 2) * interval '1 hour'
             FROM {tenants} st CROSS JOIN generate_series(1, {files}) i"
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
    /// A kept version's change id.
    kept_change: i64,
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
        "ANALYZE nodes; ANALYZE changes; ANALYZE versions; ANALYZE object_uploads;
         ANALYZE object_deletes; ANALYZE idempotency_keys;",
    )
    .await;
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let (root, doc, kept_change): (Uuid, Uuid, i64) = sqlx::query_as(
        "SELECT (SELECT id FROM nodes WHERE path = '/'),
                (SELECT id FROM nodes WHERE path = '/kb/f7/doc1507.md'),
                (SELECT max(change_id) FROM versions)",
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
        kept_change,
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

/// Whether some node of `plan` scans an index whose name contains `fragment`.
fn uses_index(plan: &Value, fragment: &str) -> bool {
    match plan {
        Value::Object(node) => {
            node.get("Index Name")
                .and_then(Value::as_str)
                .is_some_and(|index| index.contains(fragment))
                || node.values().any(|value| uses_index(value, fragment))
        }
        Value::Array(items) => items.iter().any(|value| uses_index(value, fragment)),
        _ => false,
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
    ) -> [Value; 2] {
        self.plan_both(label, sql, bind, true).await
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

    /// The tenant's partition of the partitioned index `index`: partition indexes are named
    /// after their columns, not after their parent.
    async fn partition_index_of(&mut self, index: &str) -> String {
        sqlx::query_scalar(
            "SELECT i.inhrelid::regclass::text FROM pg_inherits i
             JOIN pg_index x ON x.indexrelid = i.inhrelid
             WHERE i.inhparent = $1::regclass AND x.indrelid::regclass::text = ANY($2)",
        )
        .bind(index)
        .bind(&self.guard.partitions)
        .fetch_one(&mut *self.tx)
        .await
        .unwrap_or_else(|error| panic!("{index}: {error}"))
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
    let (tenant, doc, kept_change) = (seeded.tenant, seeded.doc, seeded.kept_change);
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

    planner
        .check("resolve chain", &nodes_at_paths_sql(), |q| {
            q.bind(tenant).bind(chain.clone())
        })
        .await;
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
        .check("version", VERSION_SQL, |q| q.bind(tenant).bind(kept_change))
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
        .check("version object key", VERSION_OBJECT_KEY_SQL, |q| {
            q.bind(tenant).bind(Uuid::new_v4())
        })
        .await;
    planner
        .check("keep current versions", KEEP_CURRENT_VERSIONS_SQL, |q| {
            q.bind(tenant).bind(vec![doc])
        })
        .await;
    planner
        .check("drop current versions", DROP_CURRENT_VERSIONS_SQL, |q| {
            q.bind(tenant).bind(GRACE_SECS).bind(vec![doc])
        })
        .await;
    planner
        .check("delete file versions", DELETE_FILE_VERSIONS_SQL, |q| {
            q.bind(tenant).bind(GRACE_SECS).bind(vec![doc])
        })
        .await;
    let kept_index = planner.partition_index_of("versions_kept").await;
    let plans = planner
        .check_tenant_wide("prune versions", PRUNE_VERSIONS_SQL, |q| {
            q.bind(tenant).bind(GRACE_SECS).bind(10_i64).bind(long_ago)
        })
        .await;
    // Retention reads the superseded rows only, never one row per file.
    for plan in &plans {
        assert!(
            uses_index(plan, &kept_index),
            "prune versions does not use {kept_index}:\n{plan:#}"
        );
    }
    let now = Utc::now();
    let queued_keys = vec!["d1".to_owned(), "d2".to_owned()];
    planner
        .check("lock due deletes", LOCK_DUE_DELETES_SQL, |q| {
            q.bind(tenant).bind(now).bind(1_000_i64)
        })
        .await;
    planner
        .check("forget deleted objects", FORGET_DELETED_SQL, |q| {
            q.bind(tenant).bind(queued_keys.clone())
        })
        .await;
    planner
        .check("back off deletes", BACK_OFF_SQL, |q| {
            q.bind(tenant)
                .bind(queued_keys.clone())
                .bind(vec!["e".to_owned(); 2])
                .bind(12_i32)
                .bind(3_600.0_f64)
        })
        .await;
    planner
        .check("release stale uploads", RELEASE_STALE_UPLOADS_SQL, |q| {
            q.bind(tenant)
                .bind(now - chrono::Duration::minutes(15))
                .bind(1_000_i64)
                .bind(GRACE_SECS)
        })
        .await;
    planner
        .check_tenant_wide("delete queue stats", QUEUE_STATS_SQL, |q| {
            q.bind(tenant).bind(10_i32)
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

    planner.assert_indexed();
}
