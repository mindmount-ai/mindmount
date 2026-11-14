//! Guards the index rule under row-level security: as the app role, no hot query may plan a
//! `Seq Scan` on the tenant's partition of `nodes`, `changes`, `versions`, `idempotency_keys`
//! or `folder_versions`. Each query is
//! planned twice: with its values bound (a custom plan) and as a generic plan, which is what
//! a prepared statement settles on after a few executions.
//!
//! "spec" names `docs/specs/2026-11-13-file-history.md`; "spec N" is its design section N.

#[allow(dead_code)] // this binary uses a few of the shared helpers
mod common;

use chrono::{DateTime, Utc};
use common::{TestApp, neighbour_roots_sql};
use mindmount_proto::path::FsPath;
use mindmount_server::expiry::{
    EXPIRED_VERSIONS_SQL, EXPIRY_BATCH, LOCK_NODES_SQL,
    LOCK_VERSIONS_SQL as EXPIRY_LOCK_VERSIONS_SQL,
};
use mindmount_server::jobs::PRUNE_IDEMPOTENCY_SQL;
use mindmount_server::store::anchors::LIST_ANCHORS_SQL;
use mindmount_server::store::at::{
    CHAIN_ANCHORS_SQL, CHANGE_AT_TIME_SQL, FILE_AT_SQL, FOLDER_AT_SQL, FOLDER_CARRIERS_SQL,
    FOLDERS_CARRIERS_SQL, LATER_START_BELOW_SQL, MOMENT_TIME_SQL, PAST_FILES_SQL, PAST_FOLDERS_SQL,
    VIEW_ALL_SQL,
};
use mindmount_server::store::batch::{
    DELETE_NODES_SQL, KEY_HOLDERS_SQL, LINKS_TO_SQL, LOCK_FILES_SQL, UPDATE_FILES_SQL,
};
use mindmount_server::store::files::READ_CONTENT_SQL;
use mindmount_server::store::folder_versions::{REMOVE_EXPIRED_FOLDERS_SQL, UPDATE_FOLDERS_SQL};
use mindmount_server::store::folders::LINKS_INTO_SUBTREE_SQL;
use mindmount_server::store::history::{
    CHANGES_SQL, DELETE_CARRIERS_SQL, LIVE_CARRIERS_SQL, VERSION_PATHS_SQL, VERSIONS_SQL,
};
use mindmount_server::store::history_policy::POLICIES_ABOVE_SQL;
use mindmount_server::store::idempotency::{RECALL_KEYS_SQL, RECALL_SQL, REMEMBER_KEYS_SQL};
use mindmount_server::store::ids::TenantId;
use mindmount_server::store::listing::{
    EXISTING_FOLDERS_SQL, LIST_CHILDREN_SQL, READABLE_DESCENDANTS_SQL,
};
use mindmount_server::store::moves::LINKS_IN_SUBTREE_SQL;
use mindmount_server::store::node::{HAS_DESCENDANTS_SQL, nodes_at_paths_sql};
use mindmount_server::store::object_queue::{
    CLAIM_DUE_DELETES_SQL, DELETE_BATCH, RELEASE_KEYS_SQL, TAKE_STALE_UPLOADS_SQL,
};
use mindmount_server::store::purge::{
    LOCK_NODES_SQL as PURGE_LOCK_NODES_SQL, LOCK_VERSIONS_SQL as PURGE_LOCK_VERSIONS_SQL,
    PURGE_CANDIDATES_SQL, PURGE_FOLDER_ROWS_SQL,
};
use mindmount_server::store::restore::FOLDER_CHANGED_SINCE_SQL;
use mindmount_server::store::search::SCOPES_SQL;
use mindmount_server::store::search::glob::{BASENAME_PAGE_SQL, RANGE_PAGE_SQL};
use mindmount_server::store::search::grep::GREP_PAGE_SQL;
use mindmount_server::store::versions::{READ_VERSION_CONTENT_SQL, RELEASE_VERSIONS_SQL};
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
const OBJECT_FILE_EVERY: i64 = 10;
const GUARDED_TABLES: [&str; 5] = [
    "nodes",
    "changes",
    "versions",
    "idempotency_keys",
    "folder_versions",
];
const PAGE: i64 = 101;
/// Partition indexes are named after their columns: `changes_pN_tenant_id_old_path_id_idx`.
const OLD_PATH_INDEX_COLUMN: &str = "old_path";
/// The key index on a partition is named after its columns: `versions_p2_tenant_id_object_key_idx`.
const OBJECT_KEY_INDEX: &str = "tenant_id_object_key_idx";
/// The carrier index on a partition is named after its columns: `nodes_p2_acl_node_id_tenant_id_idx`.
const CARRIER_INDEX: &str = "acl_node_id_tenant_id_idx";
/// What the foreign key on `(tenant_id, acl_node_id)` runs when a node is deleted.
const CARRIER_REFERENCES_SQL: &str =
    "SELECT 1 FROM nodes x WHERE acl_node_id = $1 AND tenant_id = $2 FOR KEY SHARE OF x";

/// The tenant under test, as a seeding set.
const TENANT: &str = "(SELECT $1::uuid AS t)";
/// The neighbour tenants, as a seeding set.
const NEIGHBOUR_TENANTS: &str =
    "(SELECT tenant_id AS t FROM nodes WHERE tenant_id <> $1 AND path = '/')";

/// For each tenant in `tenants` (a subquery with column `t`): folders `/kb` and
/// `/kb/f0`..`/kb/f99` (anchors) holding `files` files (every tenth one in S3), a
/// `traverse` link in each folder to the next one, a `create` change per node, a `move`
/// change per tenth file, and a version per fourth file `create`.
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
            "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content_text,
                                object_key, content_sha256, size_bytes, created_by, modified_by)
             SELECT st.t, '/kb/f' || (i % {FOLDERS}) || '/doc' || i || '.md', 'file', {root},
                    CASE WHEN i % {OBJECT_FILE_EVERY} = 0 THEN NULL ELSE 'x' END,
                    CASE WHEN i % {OBJECT_FILE_EVERY} = 0 THEN 'k' || i END,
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
            "INSERT INTO versions (tenant_id, change_id, node_id, path, parent_path, kind,
                                   content, object_key, content_sha256, size_bytes,
                                   window_days, policy_node_id, updated_at)
             SELECT c.tenant_id, c.id, c.node_id, n.path,
                    regexp_replace(n.path, '/[^/]*$', ''), 'create',
                    CASE WHEN n.object_key IS NULL THEN 'x'::bytea END, n.object_key,
                    sha256('x'::bytea), 1, 30, n.acl_node_id, now() - interval '30 days'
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
    app.owner_raw("ANALYZE nodes; ANALYZE changes; ANALYZE versions; ANALYZE idempotency_keys;")
        .await;
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let (root, doc): (Uuid, Uuid) = sqlx::query_as(
        "SELECT (SELECT id FROM nodes WHERE path = '/'),
                (SELECT id FROM nodes WHERE path = '/kb/f7/doc1507.md')",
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
    }
}

/// What a plan may not do on the tenant's partitions.
struct Guard {
    /// The tenant's partition of each guarded table.
    partitions: Vec<String>,
    /// Partial indexes on those partitions: each holds a subset of the tenant's rows (links,
    /// object keys, moves), so scanning the tenant's part of one is bounded by design.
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

    /// Full scans of a guarded partition, and index scans that only narrow to the tenant (they
    /// read all of its rows).
    fn violations(&self, plan: &Value, found: &mut Vec<String>) {
        match plan {
            Value::Object(node) => {
                let field = |name: &str| node.get(name).and_then(Value::as_str).unwrap_or("");
                let node_type = field("Node Type");
                let relation = field("Relation Name");
                let index = field("Index Name");
                if node_type == "Seq Scan" && self.partitions.iter().any(|p| p == relation) {
                    found.push(format!("Seq Scan on {relation}"));
                }
                if self.is_guarded_index(index) && only_narrows_tenant(field("Index Cond")) {
                    found.push(format!("{node_type} of all the tenant's rows in {index}"));
                }
                node.values()
                    .for_each(|value| self.violations(value, found));
            }
            Value::Array(items) => items.iter().for_each(|value| self.violations(value, found)),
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
        self.plan_both(label, sql, bind).await
    }

    /// Plans `sql` with its values bound, then as a generic plan: sqlx prepares statements,
    /// and Postgres may settle on a generic plan after a few executions.
    async fn plan_both(
        &mut self,
        label: &str,
        sql: &str,
        bind: impl for<'q> FnOnce(Explain<'q>) -> Explain<'q>,
    ) -> [Value; 2] {
        let explain = format!("EXPLAIN (FORMAT JSON) {sql}");
        let custom: Value = bind(sqlx::query_scalar(sqlx::AssertSqlSafe(explain)))
            .fetch_one(&mut *self.tx)
            .await
            .unwrap_or_else(|error| panic!("{label}: {error}"));
        self.record(&format!("{label} (custom plan)"), &custom);

        let explain = format!("EXPLAIN (GENERIC_PLAN, FORMAT JSON) {sql}");
        let row = sqlx::raw_sql(sqlx::AssertSqlSafe(explain))
            .fetch_one(&mut *self.tx)
            .await
            .unwrap_or_else(|error| panic!("{label} (generic plan): {error}"));
        let generic: Value = row.try_get(0).unwrap();
        self.record(&format!("{label} (generic plan)"), &generic);
        [custom, generic]
    }

    fn record(&mut self, label: &str, plan: &Value) {
        let mut found = Vec::new();
        self.guard.violations(plan, &mut found);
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

/// Both tests seed every tenant but their own as a neighbour (`NEIGHBOUR_TENANTS`); run side
/// by side, each would seed into the other's tenants. They take this in turn.
static NEIGHBOUR_SEEDING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn hot_queries_use_indexes_as_the_rls_role() {
    let _seeding = NEIGHBOUR_SEEDING.lock().await;
    let seeded = seeded().await;
    a_deep_writes_folder_statement_is_index_only(&seeded).await;
    reads_of_the_past_read_only_what_they_answer(&seeded).await;
    let (tenant, doc) = (seeded.tenant, seeded.doc);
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
        .check("policies above removed links", POLICIES_ABOVE_SQL, |q| {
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

    // Whether a node or a version still references a key: through the key indexes, not by
    // reading every file or version of the tenant.
    let plans = planner
        .check("release object keys", RELEASE_KEYS_SQL, |q| {
            q.bind(tenant)
                .bind(vec!["k10".to_owned(), "k20".to_owned()])
                .bind(3_600.0_f64)
        })
        .await;
    let key_indexes: Vec<String> = planner
        .guard
        .partitions
        .iter()
        .filter(|partition| partition.starts_with("nodes") || partition.starts_with("versions"))
        .map(|partition| format!("{partition}_{OBJECT_KEY_INDEX}"))
        .collect();
    for plan in &plans {
        for index in &key_indexes {
            assert!(
                uses_index(plan, index),
                "release does not use {index}:\n{plan:#}"
            );
        }
    }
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

    // The bulk statements of `POST /v1/batch`.
    planner
        .check("batch: lock files", LOCK_FILES_SQL, |q| {
            q.bind(tenant).bind(vec![doc])
        })
        .await;
    planner
        .check("batch: external key holders", KEY_HOLDERS_SQL, |q| {
            q.bind(tenant).bind(vec!["src:1".to_owned()])
        })
        .await;
    planner
        .check("batch: links to deleted files", LINKS_TO_SQL, |q| {
            q.bind(tenant).bind(vec![doc])
        })
        .await;
    planner
        .check("batch: delete files", DELETE_NODES_SQL, |q| {
            q.bind(tenant).bind(vec![doc])
        })
        .await;
    planner
        .check("batch: update files", UPDATE_FILES_SQL, |q| {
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
    planner
        .check("batch: recall idempotency keys", RECALL_KEYS_SQL, |q| {
            q.bind(tenant).bind(vec![Uuid::new_v4()]).bind(long_ago)
        })
        .await;
    planner
        .check("batch: remember idempotency keys", REMEMBER_KEYS_SQL, |q| {
            q.bind(tenant)
                .bind(vec![Uuid::new_v4()])
                .bind("s")
                .bind(vec!["put".to_owned()])
                .bind(vec!["/kb/doc1.md".to_owned()])
                .bind(vec![201_i16])
                .bind(vec![None::<Value>])
                .bind(long_ago)
        })
        .await;

    // The foreign-key check a node delete makes: no node may name the deleted one as its
    // carrier. It must go through the carrier index, not read the tenant's partition.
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
    // Last: it ends and expires versions and adds folder rows, which the checks above must
    // not see.
    expiry_pass_uses_the_expiry_index(&seeded).await;
}

/// Queued deletes and pending uploads per tenant: one in a hundred due or stale.
const QUEUE_ROWS: i64 = 20_000;
const DUE_EVERY: i64 = 100;
/// The partition index of the due index is named after its columns.
const DUE_INDEX: &str = "tenant_id_next_attempt_at_idx";
const STALE_INDEX: &str = "tenant_id_heartbeat_at_idx";

/// The delete worker claims due rows and takes stale uploads through their indexes, not by
/// reading the tenant's whole queue, which may hold many rows still in their grace.
#[tokio::test]
async fn delete_worker_claim_uses_the_due_index() {
    let _seeding = NEIGHBOUR_SEEDING.lock().await;
    let app = TestApp::spawn().await;
    app.owner_sql(&neighbour_roots_sql(NEIGHBOURS)).await;
    let tenants = format!("(SELECT $1::uuid AS t UNION ALL SELECT t FROM {NEIGHBOUR_TENANTS} n)");
    app.owner_sql(&format!(
        "INSERT INTO object_deletes (tenant_id, object_key, next_attempt_at)
         SELECT st.t, 'k' || i,
                now() + CASE WHEN i % {DUE_EVERY} = 0 THEN -interval '1 hour' ELSE interval '1 hour' END
         FROM {tenants} st CROSS JOIN generate_series(1, {QUEUE_ROWS}) i"
    ))
    .await;
    app.owner_sql(&format!(
        "INSERT INTO object_uploads (tenant_id, object_key, heartbeat_at)
         SELECT st.t, 'k' || i,
                now() - CASE WHEN i % {DUE_EVERY} = 0 THEN interval '1 hour' ELSE interval '0' END
         FROM {tenants} st CROSS JOIN generate_series(1, {QUEUE_ROWS}) i"
    ))
    .await;
    app.owner_raw("ANALYZE object_deletes; ANALYZE object_uploads;")
        .await;
    let tenant = app.tenant_id().await;
    let seeded = Seeded {
        app,
        tenant,
        root: Uuid::nil(),
        doc: Uuid::nil(),
    };
    let mut planner = Planner::open(&seeded).await;
    let batch = i64::try_from(DELETE_BATCH).unwrap();
    let claims = planner
        .check("claim due deletes", CLAIM_DUE_DELETES_SQL, |q| {
            q.bind(tenant).bind(300.0_f64).bind(batch)
        })
        .await;
    let stale = planner
        .check("take stale uploads", TAKE_STALE_UPLOADS_SQL, |q| {
            q.bind(tenant).bind(900.0_f64).bind(batch)
        })
        .await;
    let checks = [
        ("claim", &claims, DUE_INDEX, "next_attempt_at"),
        ("stale", &stale, STALE_INDEX, "heartbeat_at"),
    ];
    for (label, plans, index, column) in checks {
        for plan in plans {
            assert!(
                narrows_by(plan, index, column),
                "{label} does not narrow {index} by {column}:\n{plan:#}"
            );
        }
    }
    planner.assert_indexed();
}

/// Whether some node of `plan` scans an index whose name contains `index` with a condition
/// on `column`, so it reads only the rows that match, not all of the tenant's.
fn narrows_by(plan: &Value, index: &str, column: &str) -> bool {
    match plan {
        Value::Object(node) => {
            let field = |name: &str| node.get(name).and_then(Value::as_str).unwrap_or("");
            (field("Index Name").contains(index) && field("Index Cond").contains(column))
                || node.values().any(|value| narrows_by(value, index, column))
        }
        Value::Array(items) => items.iter().any(|value| narrows_by(value, index, column)),
        _ => false,
    }
}

/// Open folder rows per tenant: one per seeded folder, and a deep chain under `/kb/f7`.
const DEEP_FOLDERS: i64 = 2_000;
/// Partition indexes are named after their table and columns: a `nodes` index led by
/// `(tenant_id, path)`, and `folder_versions_open` (`folder_versions_p7_tenant_id_path_idx`).
const NODES_PATH_INDEX: [&str; 2] = ["nodes_p", "_tenant_id_path_"];
const FOLDER_ROWS_INDEX: [&str; 2] = ["folder_versions_p", "_tenant_id_path_idx"];

/// A write deep in a versioned folder runs one statement over its ancestor folders. Each
/// folder's probe for a live entry and its open-row lookup are index probes, never a read of
/// the tenant's nodes or folder rows. Run inside `hot_queries_use_indexes_as_the_rls_role`:
/// tests that seed neighbour tenants cannot run side by side, as each would seed the other's.
async fn a_deep_writes_folder_statement_is_index_only(seeded: &Seeded) {
    let tenants = format!("(SELECT $1::uuid AS t UNION ALL SELECT t FROM {NEIGHBOUR_TENANTS} n)");
    seeded
        .app
        .owner_sql(&format!(
            "INSERT INTO folder_versions (tenant_id, path, parent_path, change_id, window_days,
                                          policy_node_id)
             SELECT st.t, '/kb/f' || j, '/kb', j, 30, gen_random_uuid()
             FROM {tenants} st CROSS JOIN generate_series(0, {FOLDERS} - 1) j
             UNION ALL
             SELECT st.t, '/kb/f7/sub/d' || j, '/kb/f7/sub', 1000 + j, 30, gen_random_uuid()
             FROM {tenants} st CROSS JOIN generate_series(1, {DEEP_FOLDERS}) j"
        ))
        .await;
    seeded.app.owner_raw("ANALYZE folder_versions;").await;
    let tenant = seeded.tenant;
    let mut planner = Planner::open(seeded).await;
    let file = FsPath::parse("/kb/f7/sub/d9/deeper/new.md").unwrap();
    let folders: Vec<FsPath> = file
        .ancestors()
        .into_iter()
        .filter(|folder| !folder.is_root())
        .collect();
    let paths: Vec<String> = folders.iter().map(|f| f.as_str().to_owned()).collect();
    let parents: Vec<String> = folders
        .iter()
        .map(|f| f.parent().unwrap().as_str().to_owned())
        .collect();
    let (lowers, uppers): (Vec<String>, Vec<String>) =
        folders.iter().map(FsPath::descendant_bounds).unzip();
    let windows = vec![30_i32; folders.len()];
    let policies = vec![Uuid::new_v4(); folders.len()];
    let plans = planner
        .check("ancestor folders of a write", UPDATE_FOLDERS_SQL, |q| {
            q.bind(tenant)
                .bind(1_i64)
                .bind(paths.clone())
                .bind(parents.clone())
                .bind(lowers.clone())
                .bind(uppers.clone())
                .bind(windows.clone())
                .bind(policies.clone())
                .bind(vec!["/kb/f7/sub".to_owned()])
                .bind(vec![Uuid::new_v4()])
                .bind(Option::<Uuid>::None)
        })
        .await;
    for plan in &plans {
        assert!(
            !plan.to_string().contains("\"Relation Name\":\"changes"),
            "a folder's own carrier reads no changes:\n{plan:#}"
        );
        assert!(
            narrows_by_index(plan, NODES_PATH_INDEX, "path"),
            "the probe does not narrow the nodes path index by path:\n{plan:#}"
        );
        assert!(
            narrows_by_index(plan, FOLDER_ROWS_INDEX, "path"),
            "the open-row lookup does not narrow folder_versions_open by path:\n{plan:#}"
        );
    }
    planner.assert_indexed();
}

/// `narrows_by` for an index whose name contains every one of `fragments`.
fn narrows_by_index(plan: &Value, fragments: [&str; 2], column: &str) -> bool {
    match plan {
        Value::Object(node) => {
            let field = |name: &str| node.get(name).and_then(Value::as_str).unwrap_or("");
            let index = field("Index Name");
            (fragments.iter().all(|fragment| index.contains(fragment))
                && field("Index Cond").contains(column))
                || node
                    .values()
                    .any(|value| narrows_by_index(value, fragments, column))
        }
        Value::Array(items) => items
            .iter()
            .any(|value| narrows_by_index(value, fragments, column)),
        _ => false,
    }
}

/// One in `ENDED_EVERY` seeded versions has ended, and one in `EXPIRED_EVERY` of those has
/// expired: most ended versions are still in their window.
const ENDED_EVERY: i64 = 8;
const EXPIRED_EVERY: i64 = 5;
/// The partition index of `versions_expiry` and `folder_versions_expiry`.
const EXPIRY_INDEX: &str = "tenant_id_expires_at_idx";

/// The expiry pass finds the oldest expired versions and folder rows through their expiry
/// indexes, never by reading the tenant's history; its locks, its delete and the anchors
/// listing's per-anchor aggregate are key lookups. Run last inside
/// `hot_queries_use_indexes_as_the_rls_role`, on its seeded data, which it changes.
async fn expiry_pass_uses_the_expiry_index(seeded: &Seeded) {
    let tenants = format!("(SELECT $1::uuid AS t UNION ALL SELECT t FROM {NEIGHBOUR_TENANTS} n)");
    seeded
        .app
        .owner_sql(&format!(
            "UPDATE versions SET superseded_by = change_id,
                    expires_at = now() + CASE WHEN change_id % ({ENDED_EVERY} * {EXPIRED_EVERY}) = 0
                                              THEN -interval '1 day' ELSE interval '1 day' END
             WHERE tenant_id IN (SELECT t FROM {tenants} st) AND change_id % {ENDED_EVERY} = 0"
        ))
        .await;
    seeded
        .app
        .owner_sql(&format!(
            "INSERT INTO folder_versions (tenant_id, path, parent_path, change_id, superseded_by,
                                          expires_at, ended_carrier, window_days, policy_node_id)
             SELECT st.t, '/kb/gone' || j, '/kb', 100000 + j, 100000 + j,
                    now() + CASE WHEN j % {EXPIRED_EVERY} = 0
                                 THEN -interval '1 day' ELSE interval '1 day' END,
                    gen_random_uuid(), 30, gen_random_uuid()
             FROM {tenants} st CROSS JOIN generate_series(1, {DEEP_FOLDERS}) j"
        ))
        .await;
    seeded
        .app
        .owner_raw("ANALYZE versions; ANALYZE folder_versions;")
        .await;
    let tenant = seeded.tenant;
    let batch = i64::try_from(EXPIRY_BATCH).unwrap();
    let mut planner = Planner::open(seeded).await;
    let versions = planner
        .check("expired versions", EXPIRED_VERSIONS_SQL, |q| {
            q.bind(tenant).bind(batch)
        })
        .await;
    let folders = planner
        .check("expired folder rows", REMOVE_EXPIRED_FOLDERS_SQL, |q| {
            q.bind(tenant).bind(batch)
        })
        .await;
    for plan in versions.iter().chain(&folders) {
        assert!(
            narrows_by(plan, EXPIRY_INDEX, "expires_at"),
            "the pass does not narrow an expiry index by expires_at:\n{plan:#}"
        );
    }
    planner
        .check("expiry: lock nodes", LOCK_NODES_SQL, |q| {
            q.bind(tenant).bind(vec![seeded.doc])
        })
        .await;
    planner
        .check("expiry: lock versions", EXPIRY_LOCK_VERSIONS_SQL, |q| {
            q.bind(tenant).bind(vec![1_i64, 2]).bind(vec![seeded.doc])
        })
        .await;
    planner
        .check("expiry: release versions", RELEASE_VERSIONS_SQL, |q| {
            q.bind(tenant).bind(vec![1_i64, 2])
        })
        .await;
    planner
        .check("anchors with their history size", LIST_ANCHORS_SQL, |q| {
            q.bind(tenant)
                .bind("/kb/f7")
                .bind("/kb/f7/")
                .bind("/kb/f70")
                .bind("")
                .bind(101_i64)
        })
        .await;
    planner
        .check("purge: candidates", PURGE_CANDIDATES_SQL, |q| {
            q.bind(tenant)
                .bind("/kb/f7")
                .bind("/kb/f7/")
                .bind("/kb/f70")
                .bind(None::<i64>)
                .bind(1_001_i64)
        })
        .await;
    planner
        .check("purge: lock nodes", PURGE_LOCK_NODES_SQL, |q| {
            q.bind(tenant).bind(vec![seeded.doc])
        })
        .await;
    planner
        .check("purge: lock versions", PURGE_LOCK_VERSIONS_SQL, |q| {
            q.bind(tenant).bind(vec![1_i64, 2]).bind(vec![seeded.doc])
        })
        .await;
    planner
        .check("purge: folder rows", PURGE_FOLDER_ROWS_SQL, |q| {
            q.bind(tenant)
                .bind("/kb/gone7")
                .bind("/kb/gone7/")
                .bind("/kb/gone70")
                .bind(None::<i64>)
                .bind(Some("/kb"))
        })
        .await;
    planner.assert_indexed();
}

/// Versions and folder rows deep under `/docs/sub/`, against a few direct children of `/docs`.
const DEEP_VERSIONS: i64 = 50_000;
const DEEP_VERSION_FOLDERS: i64 = 500;
const DIRECT_FILES: i64 = 20;
/// Change ids of the seeded history, past every change the base seed made.
const PAST_CHANGES: i64 = 10_000_000;
/// How many rows a scan of `/docs`'s direct children may expect: its direct files' versions
/// and folder rows, never the subtree's 50,000.
const DIRECT_CHILD_ROWS: f64 = 1_000.0;
/// Partition index names: `versions_pN_tenant_id_parent_path_path_change_id_idx` and the like.
const PARENT_INDEX: &str = "_tenant_id_parent_path_path_change_id_idx";
const PATH_INDEX: &str = "_tenant_id_path_change_id_idx";
const NODE_INDEX: &str = "_tenant_id_node_id_change_id_idx";

/// The scans of an index of `table` whose name ends with `suffix`, with their estimated rows.
fn index_scans(plan: &Value, table: &str, suffix: &str, found: &mut Vec<f64>) {
    match plan {
        Value::Object(node) => {
            let index = node.get("Index Name").and_then(Value::as_str).unwrap_or("");
            let of_table = index
                .strip_prefix(table)
                .is_some_and(|rest| rest.starts_with("_p"));
            if of_table && index.ends_with(suffix) {
                found.push(node.get("Plan Rows").and_then(Value::as_f64).unwrap_or(0.0));
            }
            node.values()
                .for_each(|value| index_scans(value, table, suffix, found));
        }
        Value::Array(items) => items
            .iter()
            .for_each(|value| index_scans(value, table, suffix, found)),
        _ => {}
    }
}

/// Asserts `plan` scans `table` through the index ending with `suffix`, and, when `bound` is
/// given, that no such scan expects more rows than it.
fn assert_scans(label: &str, plan: &Value, table: &str, suffix: &str, bound: Option<f64>) {
    let mut rows = Vec::new();
    index_scans(plan, table, suffix, &mut rows);
    assert!(
        !rows.is_empty(),
        "{label} does not use {table}{suffix}:\n{plan:#}"
    );
    if let Some(bound) = bound {
        assert!(
            rows.iter().all(|estimate| *estimate <= bound),
            "{label} expects {rows:?} rows from {table}{suffix}, over {bound}:\n{plan:#}"
        );
    }
}

/// Asserts that `plan` searches `table` by a lower bound on `column` (`column > …` in an
/// index condition) and never tests a range of `column` as a filter of a `table` scan. Under
/// row-level security only a leakproof condition goes into an index lookup; a bound built in
/// place (`path > f.path || '/'`, and text `||` is not leakproof) stays a filter, and the
/// scan reads all of the tenant's rows. The plan guard misses that when the planner reaches
/// the rows by another route, so the probe's own index condition is asserted.
fn assert_bound_in_index(label: &str, plan: &Value, table: &str, column: &str) {
    let mut conditions = Vec::new();
    let mut filters = Vec::new();
    table_conditions(plan, table, &mut conditions, &mut filters);
    let lower = format!("{column} > ");
    assert!(
        conditions
            .iter()
            .any(|condition| condition.contains(&lower)),
        "{label}: no scan of {table} has `{lower}…` in its index condition:\n{plan:#}"
    );
    let ranges = [format!("({column} > "), format!("({column} < ")];
    assert!(
        !filters
            .iter()
            .any(|filter| ranges.iter().any(|range| filter.contains(range.as_str()))),
        "{label}: a scan of {table} filters a range of {column}: {filters:?}:\n{plan:#}"
    );
}

/// The index conditions and filters of the scans of `table`'s partitions under `plan`.
fn table_conditions(
    plan: &Value,
    table: &str,
    conditions: &mut Vec<String>,
    filters: &mut Vec<String>,
) {
    match plan {
        Value::Object(node) => {
            let field = |name: &str| node.get(name).and_then(Value::as_str).unwrap_or("");
            let of_table = field("Relation Name")
                .strip_prefix(table)
                .is_some_and(|rest| rest.starts_with("_p"));
            if of_table {
                conditions.push(field("Index Cond").to_owned());
                filters.push(field("Filter").to_owned());
            }
            node.values()
                .for_each(|value| table_conditions(value, table, conditions, filters));
        }
        Value::Array(items) => items
            .iter()
            .for_each(|value| table_conditions(value, table, conditions, filters)),
        _ => {}
    }
}

const CREATED_INDEX: &str = "_tenant_id_created_at_id_idx";

/// The scans of a relation under `plan`: (index name, scan direction), empty for a scan with
/// no index.
fn relation_scans<'a>(plan: &'a Value, found: &mut Vec<(&'a str, &'a str)>) {
    if plan.get("Relation Name").is_some() {
        let field = |name: &str| plan.get(name).and_then(Value::as_str).unwrap_or("");
        found.push((field("Index Name"), field("Scan Direction")));
    }
    if let Some(children) = plan.get("Plans").and_then(Value::as_array) {
        children
            .iter()
            .for_each(|child| relation_scans(child, found));
    }
}

/// Asserts `plan` is one index probe: a `Limit` of one row whose every scan reads `table`'s
/// index ending with `suffix` backward (one per partition in a generic plan), so its cost
/// does not grow with the rows after the probe.
fn assert_one_probe(label: &str, plan: &Value, table: &str, suffix: &str) {
    let top = &plan[0]["Plan"];
    assert_eq!(top["Node Type"], "Limit", "{label}:\n{plan:#}");
    assert_eq!(top["Plan Rows"].as_f64(), Some(1.0), "{label}:\n{plan:#}");
    let mut scans = Vec::new();
    relation_scans(top, &mut scans);
    let probes = scans.iter().all(|(index, direction)| {
        index.starts_with(&format!("{table}_p"))
            && index.ends_with(suffix)
            && *direction == "Backward"
    });
    assert!(
        !scans.is_empty() && probes,
        "{label} does not probe {table}{suffix} backward:\n{plan:#}"
    );
}

/// Reads of the past (spec 8) on a folder with a deep history: a file at a moment reads its
/// path's versions (`versions_path`); a point-in-time view of `/docs` reads only its direct
/// children, through `versions_parent` and `folder_versions_parent`, with the visibility
/// filter, never the 50,000 versions and the folder rows under `/docs/sub/`; the version list
/// reads one file's versions (`versions_node`). Run inside
/// `hot_queries_use_indexes_as_the_rls_role`, on its seeded data.
async fn reads_of_the_past_read_only_what_they_answer(seeded: &Seeded) {
    let app = &seeded.app;
    app.owner_sql(&format!(
        "INSERT INTO versions (tenant_id, change_id, node_id, path, parent_path, kind, content,
                               content_sha256, size_bytes, window_days, policy_node_id,
                               updated_at)
         SELECT $1, {PAST_CHANGES} + i, gen_random_uuid(),
                '/docs/sub/d' || (i % {DEEP_VERSION_FOLDERS}) || '/f' || i || '.md',
                '/docs/sub/d' || (i % {DEEP_VERSION_FOLDERS}), 'create', 'x'::bytea,
                sha256('x'::bytea), 1, 30, gen_random_uuid(), now()
         FROM generate_series(1, {DEEP_VERSIONS}) i
         UNION ALL
         SELECT $1, {PAST_CHANGES} + {DEEP_VERSIONS} + i, gen_random_uuid(),
                '/docs/a' || i || '.md', '/docs', 'create', 'x'::bytea, sha256('x'::bytea), 1,
                30, gen_random_uuid(), now()
         FROM generate_series(1, {DIRECT_FILES}) i"
    ))
    .await;
    app.owner_sql(&format!(
        "INSERT INTO folder_versions (tenant_id, path, parent_path, change_id, window_days,
                                      policy_node_id)
         SELECT $1, '/docs/sub/d' || j, '/docs/sub', {PAST_CHANGES} + j, 30, gen_random_uuid()
         FROM generate_series(0, {DEEP_VERSION_FOLDERS} - 1) j
         UNION ALL
         SELECT $1, '/docs/sub/d' || (j % {DEEP_VERSION_FOLDERS}) || '/e' || j,
                '/docs/sub/d' || (j % {DEEP_VERSION_FOLDERS}), {PAST_CHANGES} + j, 30,
                gen_random_uuid()
         FROM generate_series(1, {DEEP_FOLDERS}) j
         UNION ALL
         SELECT $1, '/docs/sub', '/docs', {PAST_CHANGES}, 30, gen_random_uuid()"
    ))
    .await;
    app.owner_raw("ANALYZE versions; ANALYZE folder_versions;")
        .await;
    let tenant = seeded.tenant;
    let readable = Some(vec![seeded.root]);
    let moment = PAST_CHANGES + DEEP_VERSIONS + DIRECT_FILES;
    let docs = FsPath::parse("/docs").unwrap();
    let docs_path = docs.as_str().to_owned();
    let after = docs.child_prefix();
    let (lower, upper) = docs.descendant_bounds();
    let mut planner = Planner::open(seeded).await;

    let file_at = planner
        .check("file at a moment", FILE_AT_SQL, |q| {
            q.bind(tenant).bind("/docs/a7.md").bind(moment)
        })
        .await;
    for plan in &file_at {
        assert_scans("file at a moment", plan, "versions", PATH_INDEX, None);
        assert_scans("file at a moment", plan, "versions", NODE_INDEX, None);
    }
    let files = planner
        .check("point-in-time view: files", PAST_FILES_SQL, |q| {
            q.bind(tenant)
                .bind(docs_path.clone())
                .bind(moment)
                .bind(after.clone())
                .bind(PAGE)
                .bind(readable.clone())
        })
        .await;
    let folders = planner
        .check("point-in-time view: folders", PAST_FOLDERS_SQL, |q| {
            q.bind(tenant)
                .bind(docs_path.clone())
                .bind(moment)
                .bind(after.clone())
                .bind(PAGE)
                .bind(readable.clone())
                .bind(seeded.root)
        })
        .await;
    // The custom plan knows the folder and estimates its direct children; a generic plan
    // guesses a row count for any folder, so only the index is asserted there.
    for (index, plan) in files.iter().enumerate() {
        let bound = (index == 0).then_some(DIRECT_CHILD_ROWS);
        assert_scans("view: files", plan, "versions", PARENT_INDEX, bound);
    }
    for (index, plan) in folders.iter().enumerate() {
        let bound = (index == 0).then_some(DIRECT_CHILD_ROWS);
        assert_scans(
            "view: folders",
            plan,
            "folder_versions",
            PARENT_INDEX,
            bound,
        );
        assert_bound_in_index("view: folders", plan, "nodes", "path");
    }
    planner
        .check("folder at a moment", FOLDER_AT_SQL, |q| {
            q.bind(tenant).bind("/docs").bind("/docs/sub").bind(moment)
        })
        .await;
    let folder_carriers = planner
        .check("folder carriers", FOLDER_CARRIERS_SQL, |q| {
            q.bind(tenant)
                .bind("/docs")
                .bind("/docs/sub")
                .bind("/docs/sub/")
                .bind("/docs/sub0")
        })
        .await;
    for plan in &folder_carriers {
        assert_bound_in_index("folder carriers", plan, "nodes", "path");
    }
    // A folder restore's whole view reads the subtree's versions (one of the deep folders
    // here) by path, and each node's newest version by node.
    let deep = FsPath::parse("/docs/sub/d1").unwrap();
    let (deep_lower, deep_upper) = deep.descendant_bounds();
    let whole_view = planner
        .check("whole view of a folder", VIEW_ALL_SQL, |q| {
            q.bind(tenant)
                .bind(deep_lower.clone())
                .bind(deep_upper.clone())
                .bind(moment)
                .bind(1_001_i64)
        })
        .await;
    for plan in &whole_view {
        assert_scans("whole view", plan, "versions", PATH_INDEX, None);
        assert_scans("whole view", plan, "versions", NODE_INDEX, None);
    }
    // The tenant's newest changes (the seeded ones, ids far below the versions' ones): the
    // check walks the change log from the given id, never the folder's whole past.
    let recent: i64 = sqlx::query_scalar("SELECT max(id) - 10 FROM changes WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(app.owner_pool().await)
        .await
        .unwrap();
    let changed = planner
        .check("folder changed since", FOLDER_CHANGED_SINCE_SQL, |q| {
            q.bind(tenant)
                .bind(docs_path.clone())
                .bind(lower.clone())
                .bind(upper.clone())
                .bind(recent)
        })
        .await;
    assert_scans(
        "folder changed since",
        &changed[0],
        "changes",
        "_pkey",
        None,
    );
    let folders_carriers = planner
        .check("carriers of folders", FOLDERS_CARRIERS_SQL, |q| {
            q.bind(tenant)
                .bind(vec!["/docs/sub".to_owned()])
                .bind(vec!["/docs".to_owned()])
                .bind(vec!["/docs/sub/".to_owned()])
                .bind(vec!["/docs/sub0".to_owned()])
        })
        .await;
    for plan in &folders_carriers {
        assert_bound_in_index("carriers of folders", plan, "nodes", "path");
    }
    planner
        .check("moment time", MOMENT_TIME_SQL, |q| {
            q.bind(tenant).bind(moment)
        })
        .await;
    let at_time = planner
        .check("change at a time", CHANGE_AT_TIME_SQL, |q| {
            q.bind(tenant).bind(Utc::now())
        })
        .await;
    for plan in &at_time {
        assert_one_probe("change at a time", plan, "changes", CREATED_INDEX);
    }
    planner
        .check("anchors on a chain", CHAIN_ANCHORS_SQL, |q| {
            q.bind(tenant)
                .bind(vec!["/".to_owned(), "/docs".to_owned()])
        })
        .await;
    planner
        .check("history starts below", LATER_START_BELOW_SQL, |q| {
            q.bind(tenant)
                .bind(lower.clone())
                .bind(upper.clone())
                .bind(Some(Utc::now()))
        })
        .await;
    planner
        .check("version content", READ_VERSION_CONTENT_SQL, |q| {
            q.bind(tenant).bind(moment)
        })
        .await;
    planner
        .check("live carriers", LIVE_CARRIERS_SQL, |q| {
            q.bind(tenant).bind(vec![seeded.doc])
        })
        .await;
    planner
        .check("delete carriers", DELETE_CARRIERS_SQL, |q| {
            q.bind(tenant).bind(vec![seeded.doc])
        })
        .await;
    planner
        .check("version paths", VERSION_PATHS_SQL, |q| {
            q.bind(tenant).bind(seeded.doc)
        })
        .await;
    let list = planner
        .check("version list", VERSIONS_SQL, |q| {
            q.bind(tenant)
                .bind(seeded.doc)
                .bind(Option::<Vec<String>>::None)
                .bind(Option::<i64>::None)
                .bind(PAGE)
        })
        .await;
    for plan in &list {
        assert_scans("version list", plan, "versions", NODE_INDEX, None);
    }
    planner.assert_indexed();
}
