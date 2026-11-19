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
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content_text, content_hash, size_bytes, created_by, modified_by)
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
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content_text, content_hash, size_bytes, created_by, modified_by)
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

/// Inserts a node at `path` with the given storage columns as the table owner; `chunk` is a
/// chunk id, stored as a one-chunk manifest of a 1-byte file. Links point at `target`.
async fn insert_with_storage(
    owner: &sqlx::PgPool,
    tenant: TenantId,
    root: Uuid,
    kind: &str,
    path: &str,
    (text, bytes, chunk): (Option<&str>, Option<&[u8]>, Option<Uuid>),
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    let is_file = kind == "file";
    let is_link = kind == "link";
    sqlx::query(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, target_id, traverse,
                            content_text, content_bytes, chunk_ids, content_blocks,
                            content_hash, size_bytes, created_by, modified_by)
         VALUES ($1, $2, $3, $4, CASE WHEN $5 THEN $4 END, CASE WHEN $5 THEN true END,
                 $6, $7, CASE WHEN $8::uuid IS NOT NULL THEN ARRAY[$8::uuid] END,
                 CASE WHEN $8::uuid IS NOT NULL THEN sha256('a'::bytea) END,
                 CASE WHEN $9 THEN sha256('a'::bytea) END, CASE WHEN $9 THEN 1 END, 't', 't')",
    )
    .bind(tenant)
    .bind(path)
    .bind(kind)
    .bind(root)
    .bind(is_link)
    .bind(text)
    .bind(bytes)
    .bind(chunk)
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
    let text = Some("a");
    let bytes = Some(b"\xff".as_slice());
    let key = Some(Uuid::new_v4());

    // Postgres tests check constraints in name order, so a row breaking two names the first.
    let refused_files = [
        (
            "/text-and-bytes",
            (text, bytes, None),
            "nodes_file_text_is_alone",
        ),
        (
            "/text-and-key",
            (text, None, key),
            "nodes_file_text_is_alone",
        ),
        (
            "/bytes-and-key",
            (None, bytes, key),
            "nodes_file_has_content",
        ),
        ("/all-three", (text, bytes, key), "nodes_file_has_content"),
        ("/none", (None, None, None), "nodes_file_has_content"),
    ];
    for (path, storage, constraint) in refused_files {
        let result = insert_with_storage(&owner, tenant, root, "file", path, storage).await;
        assert_eq!(violated_constraint(result), constraint, "{path}");
    }
    let stored_files = [
        ("/text", (text, None, None)),
        ("/bytes", (None, bytes, None)),
        ("/object", (None, None, key)),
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
            "/link-key",
            (None, None, key),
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

/// One byte over one 4 MiB block: its block hashes are two 32-byte digests.
const TWO_BLOCK_FILE_BYTES: i64 = 4_194_305;

/// The storage columns `insert_file_blocks` and `insert_version_blocks` take: chunk ids
/// (else one inline byte), packed block hashes, and the size.
type BlockColumns = (Option<Vec<Uuid>>, Option<Vec<u8>>, i64);

/// Inserts a file node as the table owner: in object storage as the chunks `ids`, else one
/// inline byte; with `blocks` as its packed block hashes and `size` as its size.
async fn insert_file_blocks(
    owner: &sqlx::PgPool,
    tenant: TenantId,
    root: Uuid,
    path: &str,
    (ids, blocks, size): BlockColumns,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content_bytes, chunk_ids,
                            content_blocks, content_hash, size_bytes, created_by, modified_by)
         VALUES ($1, $2, 'file', $3, CASE WHEN $4::uuid[] IS NULL THEN '\\x61'::bytea END, $4,
                 $5, sha256('a'::bytea), $6, 't', 't')",
    )
    .bind(tenant)
    .bind(path)
    .bind(root)
    .bind(ids)
    .bind(blocks)
    .bind(size)
    .execute(owner)
    .await
}

/// `insert_file_blocks` for a non-delete version.
async fn insert_version_blocks(
    owner: &sqlx::PgPool,
    tenant: TenantId,
    root: Uuid,
    change_id: i64,
    (ids, blocks, size): BlockColumns,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO versions (tenant_id, change_id, node_id, path, parent_path, kind, content,
                               chunk_ids, content_blocks, content_hash, size_bytes,
                               window_days, policy_node_id, updated_at)
         VALUES ($1, $2, $3, '/a.md', '/', 'save',
                 CASE WHEN $4::uuid[] IS NULL THEN '\\x61'::bytea END, $4, $5,
                 sha256('a'::bytea), $6, 30, $3, now())",
    )
    .bind(tenant)
    .bind(change_id)
    .bind(root)
    .bind(ids)
    .bind(blocks)
    .bind(size)
    .execute(owner)
    .await
}

/// Block hashes go with chunk ids and only with them, 32 bytes per chunk and per started
/// 4 MiB block of the file, on nodes and versions alike (large-file writes spec, "The content
/// hash"; chunked storage spec, section 1).
#[tokio::test]
async fn content_blocks_follow_chunk_ids() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    let tenant = TenantId::new_v4();
    let root = insert_root(&db, tenant).await;
    let owner = owner_pool().await;
    let two_blocks = || Some(vec![7u8; 64]);
    let one_block = || Some(vec![7u8; 32]);
    let ids = |count: usize| Some((0..count).map(|_| Uuid::new_v4()).collect::<Vec<_>>());

    let refused = [
        (
            "ids-without-blocks",
            (ids(2), None, TWO_BLOCK_FILE_BYTES),
            "follow_chunk_ids",
        ),
        (
            "blocks-without-ids",
            (None, one_block(), 1),
            "follow_chunk_ids",
        ),
        (
            "fewer-blocks-than-ids",
            (ids(2), one_block(), TWO_BLOCK_FILE_BYTES),
            "match_chunk_ids",
        ),
        (
            "too-few-blocks-for-the-size",
            (ids(1), one_block(), TWO_BLOCK_FILE_BYTES),
            "match_size",
        ),
    ];
    for (change_id, (name, row, check)) in (1..).zip(refused) {
        let node = insert_file_blocks(&owner, tenant, root, &format!("/{name}"), row.clone()).await;
        assert_eq!(
            violated_constraint(node),
            format!("nodes_content_blocks_{check}"),
            "{name}"
        );
        let version = insert_version_blocks(&owner, tenant, root, change_id, row).await;
        assert_eq!(
            violated_constraint(version),
            format!("versions_content_blocks_{check}"),
            "{name}"
        );
    }
    let stored = [
        ("chunks", (ids(2), two_blocks(), TWO_BLOCK_FILE_BYTES)),
        ("inline", (None, None, 1)),
    ];
    for (change_id, (name, row)) in (10..).zip(stored) {
        insert_file_blocks(&owner, tenant, root, &format!("/{name}"), row.clone())
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        insert_version_blocks(&owner, tenant, root, change_id, row)
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
    }
}

/// The tables file history and the delete queue use, each partitioned and isolated by tenant.
const HISTORY_TABLES: [&str; 4] = [
    "versions",
    "folder_versions",
    "object_uploads",
    "object_deletes",
];
const PARTITIONS: i64 = 32;

/// Inserts a version as the table owner; `content` and `chunk` are its two content columns
/// (a chunk id is a one-chunk manifest, with one block hash).
async fn insert_version(
    owner: &sqlx::PgPool,
    tenant: TenantId,
    root: Uuid,
    change_id: i64,
    kind: &str,
    (content, chunk): (Option<&[u8]>, Option<Uuid>),
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO versions (tenant_id, change_id, node_id, path, parent_path, kind, content,
                               chunk_ids, content_blocks, window_days, policy_node_id,
                               updated_at)
         VALUES ($1, $2, $3, '/a.md', '/', $4, $5,
                 CASE WHEN $6::uuid IS NOT NULL THEN ARRAY[$6::uuid] END,
                 CASE WHEN $6::uuid IS NOT NULL THEN sha256('a'::bytea) END, 30, $3, now())",
    )
    .bind(tenant)
    .bind(change_id)
    .bind(root)
    .bind(kind)
    .bind(content)
    .bind(chunk)
    .execute(owner)
    .await
}

/// The definition of the `versions` check that `result` violated.
async fn violated_version_check(
    owner: &sqlx::PgPool,
    result: Result<sqlx::postgres::PgQueryResult, sqlx::Error>,
) -> String {
    let name = violated_constraint(result);
    sqlx::query_scalar(
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint
         WHERE conrelid = 'versions'::regclass AND conname = $1",
    )
    .bind(&name)
    .fetch_one(owner)
    .await
    .unwrap_or_else(|error| panic!("{name}: {error}"))
}

#[tokio::test]
async fn the_history_schema_has_chunk_ids_and_no_blobs() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    let tenant = TenantId::new_v4();
    let root = insert_root(&db, tenant).await;
    let owner = owner_pool().await;

    let gone: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM unnest(ARRAY['blobs', 'snapshots']) AS name
         WHERE to_regclass(name) IS NOT NULL",
    )
    .fetch_all(&owner)
    .await
    .unwrap();
    assert_eq!(gone, Vec::<String>::new(), "dropped tables");
    let node_columns: Vec<String> = sqlx::query_scalar(
        "SELECT column_name::text FROM information_schema.columns
         WHERE table_name = 'nodes' ORDER BY column_name",
    )
    .fetch_all(&owner)
    .await
    .unwrap();
    for dropped in ["blob_sha256", "snapshots", "object_key"] {
        assert!(!node_columns.iter().any(|c| c == dropped), "{dropped}");
    }
    for added in [
        "chunk_ids",
        "history_change_id",
        "history",
        "history_window_days",
        "history_since",
        "history_until",
    ] {
        assert!(node_columns.iter().any(|c| c == added), "{added}");
    }

    for table in HISTORY_TABLES {
        let (secured, partitions): (bool, i64) = sqlx::query_as(
            "SELECT c.relrowsecurity,
                    (SELECT count(*) FROM pg_inherits WHERE inhparent = c.oid)
             FROM pg_class c WHERE c.oid = to_regclass($1)",
        )
        .bind(table)
        .fetch_one(&owner)
        .await
        .unwrap_or_else(|error| panic!("{table}: {error}"));
        assert!(secured, "{table} has row-level security");
        assert_eq!(partitions, PARTITIONS, "{table}");
    }
    let indexes: Vec<(String, bool)> = sqlx::query_as(
        "SELECT c.relname::text, i.indisunique FROM pg_index i
         JOIN pg_class c ON c.oid = i.indexrelid
         WHERE c.relname IN ('nodes_chunk_ids', 'versions_chunk_ids', 'versions_parent',
                             'folder_versions_parent', 'folder_versions_open',
                             'folder_versions_policy', 'folder_versions_expiry')
         ORDER BY 1",
    )
    .fetch_all(&owner)
    .await
    .unwrap();
    assert_eq!(
        indexes,
        [
            ("folder_versions_expiry".to_owned(), false),
            ("folder_versions_open".to_owned(), false),
            ("folder_versions_parent".to_owned(), false),
            ("folder_versions_policy".to_owned(), false),
            ("nodes_chunk_ids".to_owned(), false),
            ("versions_chunk_ids".to_owned(), false),
            ("versions_parent".to_owned(), false),
        ],
        "a chunk may be held by many rows"
    );

    let delete_with_content =
        insert_version(&owner, tenant, root, 1, "delete", (Some(b"x"), None)).await;
    let check = violated_version_check(&owner, delete_with_content).await;
    assert!(check.contains("(kind <> 'delete'"), "{check}");
    let save_without_content = insert_version(&owner, tenant, root, 2, "save", (None, None)).await;
    let check = violated_version_check(&owner, save_without_content).await;
    assert!(check.contains("(kind = 'delete'"), "{check}");
    let shared = Uuid::new_v4();
    for change_id in [3, 4] {
        insert_version(
            &owner,
            tenant,
            root,
            change_id,
            "save",
            (None, Some(shared)),
        )
        .await
        .expect("versions share a chunk");
    }
    for path in ["/one", "/two"] {
        insert_with_storage(
            &owner,
            tenant,
            root,
            "file",
            path,
            (None, None, Some(shared)),
        )
        .await
        .expect("nodes share a chunk");
    }
    sqlx::query(
        "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id,
                              principal, actor)
         VALUES ($1, gen_random_uuid(), $2, 'purge', '/', $2, 't', 't')",
    )
    .bind(tenant)
    .bind(root)
    .execute(&owner)
    .await
    .expect("a purge is a change");
}

/// The table, partition and column of every storage column (`nodes.content_text`,
/// `nodes.content_bytes`, `versions.content`) whose compression is not lz4, and the number
/// that is.
async fn storage_column_compression(owner: &sqlx::PgPool) -> (Vec<String>, i64) {
    const STORAGE_COLUMNS: &str = "FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
         WHERE c.relkind IN ('r', 'p')
           AND ((c.relname ~ '^nodes(_p\\d+)?$' AND a.attname IN ('content_text', 'content_bytes'))
             OR (c.relname ~ '^versions(_p\\d+)?$' AND a.attname = 'content'))";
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
    let version_partitions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_inherits WHERE inhparent = 'versions'::regclass",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    let (not_lz4, lz4) = storage_column_compression(&owner).await;
    assert_eq!(not_lz4, Vec::<String>::new());
    assert_eq!(lz4, 2 * (partitions + 1) + version_partitions + 1);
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
