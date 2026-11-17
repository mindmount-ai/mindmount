//! `mindmount_unused_chunks`: which chunk ids no row of the current tenant holds, read as
//! `mindmount_app`. Rows are written as the table owner.

use mindmount_server::chunks::release::unused_chunks;
use mindmount_server::db::Db;
use mindmount_server::store::ids::TenantId;
use sqlx::PgPool;
use uuid::Uuid;

use crate::common;

/// A chunk's size: a file holding `n` chunks is `n` of these long.
const CHUNK_BYTES: i64 = 4 * 1024 * 1024;

/// The table owner's pool, which row-level security does not apply to.
async fn owner_pool() -> PgPool {
    PgPool::connect(&common::env().admin_db_url)
        .await
        .expect("owner pool")
}

async fn app_db() -> Db {
    Db::connect(&common::env().app_db_url, 2).await.unwrap()
}

/// A tenant with a root, as the owner; returns the root's id.
async fn new_tenant(owner: &PgPool, tenant: TenantId) -> Uuid {
    let root = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO nodes (tenant_id, id, path, kind, acl_node_id, created_by, modified_by)
         VALUES ($1, $2, '/', 'dir', $2, 't', 't')",
    )
    .bind(tenant)
    .bind(root)
    .execute(owner)
    .await
    .unwrap();
    root
}

/// A file of `tenant` whose content is the chunks `ids`. `object_key` still exists, so the
/// row also sets it and `content_blocks`, sized for the chunks.
async fn node_holding(owner: &PgPool, tenant: TenantId, root: Uuid, ids: &[Uuid]) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, object_key, content_blocks,
                            chunk_ids, content_hash, size_bytes, created_by, modified_by)
         VALUES ($1, '/f' || gen_random_uuid(), 'file', $2, 'k' || gen_random_uuid(),
                 decode(repeat('00', 32 * cardinality($3::uuid[])), 'hex'), $3,
                 sha256('x'::bytea), $4 * cardinality($3::uuid[]), 't', 't')
         RETURNING id",
    )
    .bind(tenant)
    .bind(root)
    .bind(ids)
    .bind(CHUNK_BYTES)
    .fetch_one(owner)
    .await
    .unwrap()
}

/// A past version of a file of `tenant` (no node) whose content is the chunks `ids`.
async fn version_holding(owner: &PgPool, tenant: TenantId, root: Uuid, ids: &[Uuid]) {
    sqlx::query(
        "INSERT INTO versions (tenant_id, change_id, node_id, path, parent_path, kind,
                               object_key, content_blocks, chunk_ids, content_hash,
                               size_bytes, window_days, policy_node_id, updated_at)
         VALUES ($1, (random() * 1e15)::bigint, gen_random_uuid(), '/old', '', 'save',
                 'k' || gen_random_uuid(),
                 decode(repeat('00', 32 * cardinality($3::uuid[])), 'hex'), $3,
                 sha256('x'::bytea), $4 * cardinality($3::uuid[]), 30, $2, now())",
    )
    .bind(tenant)
    .bind(root)
    .bind(ids)
    .bind(CHUNK_BYTES)
    .execute(owner)
    .await
    .unwrap();
}

/// `unused_chunks(ids)` in a transaction of `tenant`, sorted.
async fn unused_for(db: &Db, tenant: TenantId, ids: &[Uuid]) -> Vec<Uuid> {
    let mut tx = db.tenant_tx(tenant).await.unwrap();
    let mut unused = unused_chunks(&mut tx, ids).await.unwrap();
    tx.rollback().await.unwrap();
    unused.sort_unstable();
    unused
}

#[tokio::test]
async fn unused_chunks_answers_ids_no_node_and_no_version_hold() {
    let (owner, db) = (owner_pool().await, app_db().await);
    let tenant = TenantId::new_v4();
    let root = new_tenant(&owner, tenant).await;
    let [in_node, in_version, in_both, in_neither, beside] = [(); 5].map(|()| Uuid::new_v4());
    node_holding(&owner, tenant, root, &[beside, in_node, in_both]).await;
    version_holding(&owner, tenant, root, &[in_version]).await;
    version_holding(&owner, tenant, root, &[in_both, beside]).await;

    let asked = [in_node, in_neither, in_version, in_both, in_neither];
    assert_eq!(
        unused_for(&db, tenant, &asked).await,
        vec![in_neither],
        "only the id no row holds is unused, once"
    );
}

#[tokio::test]
async fn unused_chunks_reads_only_the_current_tenant() {
    let (owner, db) = (owner_pool().await, app_db().await);
    let (tenant_a, tenant_b) = (TenantId::new_v4(), TenantId::new_v4());
    let root_a = new_tenant(&owner, tenant_a).await;
    let root_b = new_tenant(&owner, tenant_b).await;
    let (held_by_a, held_by_b, held_by_b_version) =
        (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    node_holding(&owner, tenant_a, root_a, &[held_by_a]).await;
    node_holding(&owner, tenant_b, root_b, &[held_by_b]).await;
    version_holding(&owner, tenant_b, root_b, &[held_by_b_version]).await;

    let asked = [held_by_a, held_by_b, held_by_b_version];
    let mut only_b = vec![held_by_b, held_by_b_version];
    only_b.sort_unstable();
    assert_eq!(
        unused_for(&db, tenant_a, &asked).await,
        only_b,
        "with tenant A set, B's ids are answered from A's rows only, and A's id is in use"
    );
    assert_eq!(
        unused_for(&db, tenant_b, &asked).await,
        vec![held_by_a],
        "with tenant B set, A's id is answered from B's rows only"
    );
}

/// The function finds each table's partition of the tenant from one of its rows: a tenant
/// with no `nodes` rows (only past versions), or with no rows at all, is still answered.
#[tokio::test]
async fn unused_chunks_answers_a_tenant_without_nodes() {
    let (owner, db) = (owner_pool().await, app_db().await);
    let only_versions = TenantId::new_v4();
    let held = Uuid::new_v4();
    version_holding(&owner, only_versions, Uuid::new_v4(), &[held]).await;
    let other = Uuid::new_v4();
    let asked = [held, other];

    assert_eq!(
        unused_for(&db, only_versions, &asked).await,
        vec![other],
        "a tenant with versions and no nodes"
    );
    let mut both = asked.to_vec();
    both.sort_unstable();
    assert_eq!(
        unused_for(&db, TenantId::new_v4(), &asked).await,
        both,
        "a tenant with no rows holds nothing"
    );
}

#[tokio::test]
async fn unused_chunks_answers_nothing_with_no_tenant_set() {
    let (owner, db) = (owner_pool().await, app_db().await);
    let tenant = TenantId::new_v4();
    let root = new_tenant(&owner, tenant).await;
    let held = Uuid::new_v4();
    node_holding(&owner, tenant, root, &[held]).await;
    let asked = [held, Uuid::new_v4()];

    let mut never_set = db.pool().acquire().await.unwrap();
    assert_eq!(
        unused_chunks(&mut never_set, &asked).await.unwrap(),
        Vec::<Uuid>::new(),
        "a connection that never set a tenant"
    );
    let mut tx = db.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('mindmount.tenant', '', true)")
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(
        unused_chunks(&mut tx, &asked).await.unwrap(),
        Vec::<Uuid>::new(),
        "a tenant setting left empty, as a pooled connection has after a tenant transaction"
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn public_cannot_execute_unused_chunks() {
    let owner = owner_pool().await;
    let (public, app): (bool, bool) = sqlx::query_as(
        "SELECT has_function_privilege('public', 'mindmount_unused_chunks(uuid[])', 'EXECUTE'),
                has_function_privilege('mindmount_app', 'mindmount_unused_chunks(uuid[])', 'EXECUTE')",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(!public, "PUBLIC must not execute the definer function");
    assert!(app, "the app role executes it");
}

/// The chunk-id indexes keep no pending list: every probe would scan a partition's whole
/// pending list (migration 0011 has the numbers). A partition's index takes its options from
/// the parent's when it is created, so each one is checked.
#[tokio::test]
async fn chunk_id_indexes_have_no_pending_list() {
    const PARENTS: [&str; 2] = ["nodes_chunk_ids", "versions_chunk_ids"];
    const PARTITIONS_EACH: usize = 32;
    let owner = owner_pool().await;
    let indexes: Vec<(String, Vec<String>)> = sqlx::query_as(
        "SELECT c.relname::text, coalesce(c.reloptions, '{}')
         FROM pg_class c
         WHERE c.relname = ANY($1)
            OR c.oid IN (SELECT i.inhrelid FROM pg_inherits i
                         JOIN pg_class p ON p.oid = i.inhparent
                         WHERE p.relname = ANY($1))",
    )
    .bind(PARENTS)
    .fetch_all(&owner)
    .await
    .unwrap();
    assert_eq!(
        indexes.len(),
        PARENTS.len() * (1 + PARTITIONS_EACH),
        "each index and its partitions: {indexes:?}"
    );
    for (index, options) in &indexes {
        assert!(
            options.iter().any(|option| option == "fastupdate=off"),
            "{index} has a pending list: {options:?}"
        );
    }
}
