use crate::common;
use agent_fs_server::store::ids::TenantId;

use agent_fs_server::db::Db;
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
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content, content_sha256, size_bytes, current_version_id, created_by, modified_by)
         VALUES ($1, '/late.md', 'file', $2, 'x', sha256('x'::bytea), 1, gen_random_uuid(), 't', 't')",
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
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content, content_sha256, size_bytes, current_version_id, created_by, modified_by)
         VALUES ($1, '/a/b.md', 'file', $2, 'x', sha256('x'::bytea), 1, gen_random_uuid(), 't', 't')",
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

/// Hash partitions of every tenant table (`0001_init.sql`).
const TENANT_PARTITIONS: i64 = 32;

/// Spec "ACL, RLS, audit": the tables that own objects are tenant tables like the others.
#[tokio::test]
async fn the_object_tables_are_partitioned_tenant_tables() {
    let pool = common::app_pool().await;
    for table in ["versions", "object_uploads", "object_deletes"] {
        let (partitioned, row_security, policies, partitions): (bool, bool, i64, i64) =
            sqlx::query_as(
                "SELECT c.relkind = 'p', c.relrowsecurity,
                        (SELECT count(*) FROM pg_policies
                         WHERE tablename = c.relname AND policyname = 'tenant_isolation'),
                        (SELECT count(*) FROM pg_inherits WHERE inhparent = c.oid)
                 FROM pg_class c
                 WHERE c.relname = $1 AND c.relnamespace = 'public'::regnamespace",
            )
            .bind(table)
            .fetch_one(&pool)
            .await
            .unwrap_or_else(|error| panic!("{table}: {error}"));
        assert!(partitioned, "{table} is partitioned");
        assert!(row_security, "{table} has row-level security");
        assert_eq!(policies, 1, "{table} has the tenant_isolation policy");
        assert_eq!(partitions, TENANT_PARTITIONS, "{table} partitions");
    }
}

/// Versions replaced the shared blobs and the snapshots (spec "Removed").
#[tokio::test]
async fn the_blobs_and_snapshots_tables_are_gone() {
    let pool = common::app_pool().await;
    let left: Vec<String> = sqlx::query_scalar(
        "SELECT relname::text FROM pg_class
         WHERE relname IN ('blobs', 'snapshots') AND relnamespace = 'public'::regnamespace",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(left.is_empty(), "{left:?}");
    let column: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.columns
         WHERE table_name = 'nodes' AND column_name = 'blob_sha256'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(column, 0, "nodes.blob_sha256 is gone");
}
