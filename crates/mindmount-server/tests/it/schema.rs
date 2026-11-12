use crate::common;
use mindmount_server::store::ids::TenantId;

use mindmount_server::db::Db;
use uuid::Uuid;

/// SQLSTATE of a row-level security policy violation.
const INSUFFICIENT_PRIVILEGE: &str = "42501";
/// SQLSTATE of a write in a read-only transaction.
const READ_ONLY_SQL_TRANSACTION: &str = "25006";

async fn insert_root(db: &Db, tenant: TenantId) -> Uuid {
    let id = Uuid::new_v4();
    let mut tx = db.tenant_tx(tenant).await.unwrap();
    sqlx::query(
        "INSERT INTO nodes (tenant_id, id, path, kind, acl_node_id, created_by, modified_by)
         VALUES ($1, $2, '/', 'dir', $2, 'test', 'test')",
    )
    .bind(tenant)
    .bind(id)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    id
}

async fn count_nodes(db: &Db, tenant: TenantId) -> i64 {
    let mut tx = db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT count(*) FROM nodes")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
}

#[tokio::test]
async fn row_level_security_isolates_tenants() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    let tenant_a = TenantId::new_v4();
    let tenant_b = TenantId::new_v4();
    insert_root(&db, tenant_a).await;

    assert_eq!(count_nodes(&db, tenant_a).await, 1);
    assert_eq!(count_nodes(&db, tenant_b).await, 0);
}

#[tokio::test]
async fn rows_for_another_tenant_are_rejected() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    let mut tx = db.tenant_tx(TenantId::new_v4()).await.unwrap();
    let id = Uuid::new_v4();
    let result = sqlx::query(
        "INSERT INTO nodes (tenant_id, id, path, kind, acl_node_id, created_by, modified_by)
         VALUES ($1, $2, '/', 'dir', $2, 'test', 'test')",
    )
    .bind(TenantId::new_v4())
    .bind(id)
    .execute(&mut *tx)
    .await;
    let error = result.expect_err("WITH CHECK must reject another tenant's row");
    assert_eq!(
        error
            .as_database_error()
            .and_then(|db| db.code())
            .as_deref(),
        Some(INSUFFICIENT_PRIVILEGE),
        "the row-level security policy rejects it, not some other error: {error}"
    );
}

#[tokio::test]
async fn nothing_is_visible_without_a_tenant() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    insert_root(&db, TenantId::new_v4()).await;
    let pool = common::app_pool().await;
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(visible, 0);
}

#[tokio::test]
async fn read_transactions_see_one_snapshot_and_cannot_write() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    let tenant = TenantId::new_v4();
    insert_root(&db, tenant).await;

    let mut read = db.tenant_read_tx(tenant).await.unwrap();
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes")
        .fetch_one(&mut *read)
        .await
        .unwrap();
    let root: Uuid = sqlx::query_scalar("SELECT id FROM nodes WHERE path = '/'")
        .fetch_one(&mut *read)
        .await
        .unwrap();

    let mut write = db.tenant_tx(tenant).await.unwrap();
    sqlx::query(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content_text, content_sha256, size_bytes, created_by, modified_by)
         VALUES ($1, '/late.md', 'file', $2, 'x', sha256('x'::bytea), 1, 't', 't')",
    )
    .bind(tenant)
    .bind(root)
    .execute(&mut *write)
    .await
    .unwrap();
    write.commit().await.unwrap();

    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes")
        .fetch_one(&mut *read)
        .await
        .unwrap();
    assert_eq!(
        before, after,
        "a read transaction must not see rows committed after it started"
    );
    let error = sqlx::query("DELETE FROM nodes WHERE path = '/late.md'")
        .execute(&mut *read)
        .await
        .expect_err("read transactions are READ ONLY");
    assert_eq!(
        error
            .as_database_error()
            .and_then(|db| db.code())
            .as_deref(),
        Some(READ_ONLY_SQL_TRANSACTION),
        "the transaction refuses the write, not some other error: {error}"
    );
}

#[tokio::test]
async fn generated_name_is_the_last_segment() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    let tenant = TenantId::new_v4();
    let root = insert_root(&db, tenant).await;
    let mut tx = db.tenant_tx(tenant).await.unwrap();
    sqlx::query(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content_text, content_sha256, size_bytes, created_by, modified_by)
         VALUES ($1, '/a/b.md', 'file', $2, 'x', sha256('x'::bytea), 1, 't', 't')",
    )
    .bind(tenant)
    .bind(root)
    .execute(&mut *tx)
    .await
    .unwrap();
    let name: String = sqlx::query_scalar("SELECT name FROM nodes WHERE path = '/a/b.md'")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(name, "b.md");
}

/// A pool connected as the table owner, which bypasses row-level security.
async fn owner_pool() -> sqlx::PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(common::OWNER_POOL_MAX_CONNECTIONS)
        .connect(&common::env().admin_db_url)
        .await
        .expect("owner pool")
}

/// The name of the constraint the insert violated; panics if it did not fail on one.
fn violated_constraint(result: Result<sqlx::postgres::PgQueryResult, sqlx::Error>) -> String {
    let error = result.expect_err("the insert must violate a constraint");
    error
        .as_database_error()
        .and_then(|db| db.constraint())
        .map(str::to_owned)
        .unwrap_or_else(|| panic!("not a constraint violation: {error}"))
}

/// Inserts a node at `path` with the given storage columns as the table owner; `blob` is the
/// SHA-256 of an existing blob row. Links point at `target`.
async fn insert_with_storage(
    owner: &sqlx::PgPool,
    tenant: TenantId,
    root: Uuid,
    kind: &str,
    path: &str,
    (text, bytes, blob): (Option<&str>, Option<&[u8]>, Option<&[u8]>),
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    let is_file = kind == "file";
    let is_link = kind == "link";
    sqlx::query(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, target_id, traverse,
                            content_text, content_bytes, blob_sha256, content_sha256,
                            size_bytes, created_by, modified_by)
         VALUES ($1, $2, $3, $4, CASE WHEN $5 THEN $4 END, CASE WHEN $5 THEN true END,
                 $6, $7, $8, CASE WHEN $9 THEN sha256('a'::bytea) END,
                 CASE WHEN $9 THEN 1 END, 't', 't')",
    )
    .bind(tenant)
    .bind(path)
    .bind(kind)
    .bind(root)
    .bind(is_link)
    .bind(text)
    .bind(bytes)
    .bind(blob)
    .bind(is_file)
    .execute(owner)
    .await
}

#[tokio::test]
async fn each_kind_holds_only_the_storage_columns_it_may() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    let tenant = TenantId::new_v4();
    let root = insert_root(&db, tenant).await;
    let owner = owner_pool().await;
    let blob: Vec<u8> = vec![7; 32];
    sqlx::query(
        "INSERT INTO blobs (tenant_id, sha256, object_key, size_bytes) VALUES ($1, $2, 'k', 1)",
    )
    .bind(tenant)
    .bind(&blob)
    .execute(&owner)
    .await
    .unwrap();
    let text = Some("a");
    let bytes = Some(b"\xff".as_slice());
    let blob = Some(blob.as_slice());

    // Postgres tests check constraints in name order, so a row breaking two names the first.
    let refused_files = [
        (
            "/text-and-bytes",
            (text, bytes, None),
            "nodes_file_text_is_alone",
        ),
        (
            "/text-and-blob",
            (text, None, blob),
            "nodes_file_text_is_alone",
        ),
        (
            "/bytes-and-blob",
            (None, bytes, blob),
            "nodes_file_has_content",
        ),
        ("/all-three", (text, bytes, blob), "nodes_file_has_content"),
        ("/none", (None, None, None), "nodes_file_has_content"),
    ];
    for (path, storage, constraint) in refused_files {
        let result = insert_with_storage(&owner, tenant, root, "file", path, storage).await;
        assert_eq!(violated_constraint(result), constraint, "{path}");
    }
    let stored_files = [
        ("/text", (text, None, None)),
        ("/bytes", (None, bytes, None)),
        ("/blob", (None, None, blob)),
    ];
    for (path, storage) in stored_files {
        insert_with_storage(&owner, tenant, root, "file", path, storage)
            .await
            .unwrap_or_else(|error| panic!("{path}: {error}"));
    }
    let wrong_size = sqlx::query(
        "UPDATE nodes SET size_bytes = size_bytes + 1 WHERE tenant_id = $1 AND path = '/text'",
    )
    .bind(tenant)
    .execute(&owner)
    .await;
    assert_eq!(
        violated_constraint(wrong_size),
        "nodes_text_content_matches_size",
        "text that is the content has the file's size"
    );

    let refused_others = [
        (
            "link",
            "/link-text",
            (text, None, None),
            "nodes_link_has_no_content",
        ),
        (
            "link",
            "/link-bytes",
            (None, bytes, None),
            "nodes_link_has_no_content",
        ),
        (
            "dir",
            "/dir-text",
            (text, None, None),
            "nodes_dir_has_no_content",
        ),
        (
            "dir",
            "/dir-bytes",
            (None, bytes, None),
            "nodes_dir_has_no_content",
        ),
    ];
    for (kind, path, storage, constraint) in refused_others {
        let result = insert_with_storage(&owner, tenant, root, kind, path, storage).await;
        assert_eq!(violated_constraint(result), constraint, "{path}");
    }
}

#[tokio::test]
async fn a_snapshot_keeps_its_bytes_in_postgres_or_in_object_storage() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    let tenant = TenantId::new_v4();
    let root = insert_root(&db, tenant).await;
    let owner = owner_pool().await;
    let binary: &[u8] = &[0xff, 0x00];
    sqlx::query(
        "INSERT INTO snapshots (tenant_id, change_id, node_id, acl_node_id, content,
                                content_sha256, size_bytes)
         VALUES ($1, 1, $2, $2, $3, sha256($3), 2)",
    )
    .bind(tenant)
    .bind(root)
    .bind(binary)
    .execute(&owner)
    .await
    .expect("a snapshot holds any bytes");
    let neither = sqlx::query(
        "INSERT INTO snapshots (tenant_id, change_id, node_id, acl_node_id, content_sha256,
                                size_bytes)
         VALUES ($1, 2, $2, $2, sha256(''::bytea), 0)",
    )
    .bind(tenant)
    .bind(root)
    .execute(&owner)
    .await;
    assert_eq!(violated_constraint(neither), "snapshots_check");
}

/// The table, partition and column of every storage column (`nodes.content_text`,
/// `nodes.content_bytes`, `snapshots.content`) whose compression is not lz4, and the number
/// that is.
async fn storage_column_compression(owner: &sqlx::PgPool) -> (Vec<String>, i64) {
    const STORAGE_COLUMNS: &str = "FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
         WHERE c.relkind IN ('r', 'p')
           AND ((c.relname ~ '^nodes(_p\\d+)?$' AND a.attname IN ('content_text', 'content_bytes'))
             OR (c.relname ~ '^snapshots(_p\\d+)?$' AND a.attname = 'content'))";
    let not_lz4: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT c.relname || '.' || a.attname {STORAGE_COLUMNS} AND a.attcompression <> 'l'"
    )))
    .fetch_all(owner)
    .await
    .unwrap();
    let lz4: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) {STORAGE_COLUMNS} AND a.attcompression = 'l'"
    )))
    .fetch_one(owner)
    .await
    .unwrap();
    (not_lz4, lz4)
}

#[tokio::test]
async fn storage_columns_are_lz4_compressed_in_every_partition() {
    let owner = owner_pool().await;
    let partitions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pg_inherits WHERE inhparent = 'nodes'::regclass")
            .fetch_one(&owner)
            .await
            .unwrap();
    let snapshot_partitions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_inherits WHERE inhparent = 'snapshots'::regclass",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    let (not_lz4, lz4) = storage_column_compression(&owner).await;
    assert_eq!(not_lz4, Vec::<String>::new());
    assert_eq!(lz4, 2 * (partitions + 1) + snapshot_partitions + 1);
}

/// A job's finish is recorded by the app role with an upsert, which needs `INSERT` for the
/// first finish and `UPDATE` for the later ones.
#[tokio::test]
async fn the_app_role_records_job_finishes() {
    let pool = common::app_pool().await;
    let job = format!("test-{}", Uuid::new_v4());
    for _ in 0..2 {
        sqlx::query(
            "INSERT INTO job_runs (job, last_finished_at) VALUES ($1, now())
             ON CONFLICT (job) DO UPDATE SET last_finished_at = EXCLUDED.last_finished_at",
        )
        .bind(&job)
        .execute(&pool)
        .await
        .unwrap();
    }
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM job_runs WHERE job = $1")
        .bind(&job)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
}
