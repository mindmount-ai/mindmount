//! Versions own content (issue #28): one object per version, the old version kept or deleted
//! at overwrite by the folder's policy, deletes and retention queueing objects, and restore
//! copying into a new object. Every test ends with `assert_references_intact`.

use crate::common;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use agent_fs_proto::api::{
    DeleteFolderRequest, MoveRequest, RestoreRequest, TenantSettings, VersionsResponse,
};
use agent_fs_proto::error::ErrorCode;
use agent_fs_proto::ids::NodeId;
use agent_fs_proto::types::EntryMeta;
use agent_fs_server::app::{AppState, serve_on};
use agent_fs_server::blobs::{
    BlobError, BlobKey, BlobMeta, BlobStore, BlobUpload, ByteRange, ByteStream,
};
use agent_fs_server::db::Db;
use agent_fs_server::error::AppError;
use agent_fs_server::jobs::{PRUNE_VERSIONS_SQL, prune_versions};
use agent_fs_server::store::files::READ_CONTENT_SQL;
use agent_fs_server::store::ids::TenantId;
use agent_fs_server::store::listing::{
    EXISTING_FOLDERS_SQL, LIST_CHILDREN_SQL, READABLE_DESCENDANTS_SQL,
};
use agent_fs_server::store::node::{
    HAS_DESCENDANTS_SQL, NODE_COLUMNS, NODE_FROM, nodes_at_paths_sql,
};
use agent_fs_server::store::objects::{claim_upload, register_upload, with_heartbeat};
use agent_fs_server::store::search::SCOPES_SQL;
use agent_fs_server::store::search::glob::{BASENAME_PAGE_SQL, RANGE_PAGE_SQL};
use agent_fs_server::store::search::grep::GREP_PAGE_SQL;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use common::{Actor, TestApp, TestServer, assert_references_intact, count, object_owner, p};
use futures::StreamExt;
use reqwest::Method;

/// Above the default inline limit (256 KiB), so the content is stored as an object.
const BLOB_BYTES: usize = 300_000;
/// `jobs.object_delete_grace_secs`'s default.
const DELETE_GRACE_SECS: &str = "3600";

/// Writes `BLOB_BYTES` copies of `fill` to `path` as a blob.
async fn put_blob(app: &TestApp, path: &str, fill: u8) -> EntryMeta {
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url(path))
        .header("content-type", "application/octet-stream")
        .body(vec![fill; BLOB_BYTES])
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert!(status.is_success(), "writing {path}: {status} {text}");
    serde_json::from_str(&text).unwrap()
}

fn node_of(entry: &EntryMeta) -> NodeId {
    entry.node_id.expect("a file entry names its node")
}

/// The object keys of `node`'s versions, oldest first; NULL (inline) versions are left out.
async fn version_keys(app: &TestApp, node: NodeId) -> Vec<String> {
    app.owner_texts(&format!(
        "SELECT object_key FROM versions
         WHERE tenant_id = $1 AND node_id = '{node}' AND object_key IS NOT NULL
         ORDER BY change_id"
    ))
    .await
}

async fn version_rows(app: &TestApp, node: NodeId) -> usize {
    app.owner_texts(&format!(
        "SELECT id::text FROM versions WHERE tenant_id = $1 AND node_id = '{node}'"
    ))
    .await
    .len()
}

/// The keys queued in this tenant's `object_deletes`.
async fn queued_keys(app: &TestApp) -> Vec<String> {
    app.owner_texts("SELECT object_key FROM object_deletes WHERE tenant_id = $1")
        .await
}

async fn in_bucket(app: &TestApp, key: &str) -> bool {
    app.state
        .blobs
        .head(&BlobKey::from_stored(key.to_owned()))
        .await
        .unwrap()
        .is_some()
}

/// Retention keeps one non-current version per file, for no time.
async fn keep_one_version_for_no_time(app: &TestApp) {
    let settings = TenantSettings {
        inline_text_max_bytes: None,
        snapshot_retention_days: Some(0),
        snapshot_keep_last: Some(1),
    };
    let saved = app
        .root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&settings)
        .send()
        .await
        .unwrap();
    assert!(saved.status().is_success());
}

async fn versions_at(app: &TestApp, path: &str) -> VersionsResponse {
    let response = app
        .root()
        .request(Method::GET, "/v1/versions")
        .query(&[("path", path)])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

#[tokio::test]
async fn two_writes_of_identical_bytes_make_two_objects() {
    let app = TestApp::spawn().await;
    let a = put_blob(&app, "/a.bin", b'x').await;
    let b = put_blob(&app, "/b.bin", b'x').await;

    let a_keys = version_keys(&app, node_of(&a)).await;
    let b_keys = version_keys(&app, node_of(&b)).await;
    assert_eq!((a_keys.len(), b_keys.len()), (1, 1));
    assert_ne!(
        a_keys[0], b_keys[0],
        "identical bytes still get their own object"
    );
    assert!(in_bucket(&app, &a_keys[0]).await);
    assert!(in_bucket(&app, &b_keys[0]).await);
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn an_overwrite_outside_a_versioned_folder_queues_the_old_object() {
    let app = TestApp::spawn().await;
    let first = put_blob(&app, "/a.bin", b'1').await;
    let old_key = version_keys(&app, node_of(&first)).await.remove(0);
    put_blob(&app, "/a.bin", b'2').await;

    assert_eq!(version_rows(&app, node_of(&first)).await, 1);
    assert_eq!(object_owner(&app, &old_key).await, Some("object_deletes"));
    let timing = app
        .owner_texts(&format!(
            "SELECT extract(epoch FROM delete_after - enqueued_at)::bigint::text || ' '
                    || (next_attempt_at = delete_after)::text
             FROM object_deletes WHERE tenant_id = $1 AND object_key = '{old_key}'"
        ))
        .await;
    assert_eq!(timing, [format!("{DELETE_GRACE_SECS} true")]);
    assert!(
        in_bucket(&app, &old_key).await,
        "the object stays until the worker deletes it after the grace"
    );
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn an_overwrite_in_a_versioned_folder_keeps_the_old_text() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    let first = app.root().seed_text("/kept/a.md", "v1").await;
    app.root().seed_text("/kept/a.md", "v2").await;
    let node = node_of(&first);

    let contents = app
        .owner_texts(&format!(
            "SELECT coalesce(content, '<none>') FROM versions
             WHERE tenant_id = $1 AND node_id = '{node}' ORDER BY change_id"
        ))
        .await;
    assert_eq!(
        contents,
        ["v1", "<none>"],
        "the old text moved into its row"
    );
    let first_change = app
        .owner_texts(&format!(
            "SELECT min(change_id)::text FROM versions WHERE tenant_id = $1 AND node_id = '{node}'"
        ))
        .await
        .remove(0);
    let old = app
        .root()
        .request(
            Method::GET,
            &format!("{}?at_change={first_change}", Actor::file_url("/kept/a.md")),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(old.status(), 200);
    assert_eq!(old.text().await.unwrap(), "v1");
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn an_overwrite_in_a_versioned_folder_keeps_the_old_object() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    let first = put_blob(&app, "/kept/a.bin", b'1').await;
    put_blob(&app, "/kept/a.bin", b'2').await;

    let keys = version_keys(&app, node_of(&first)).await;
    assert_eq!(keys.len(), 2);
    assert!(queued_keys(&app).await.is_empty());
    for key in &keys {
        assert_eq!(object_owner(&app, key).await, Some("versions"));
    }
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn retention_deletes_old_versions_never_the_current_and_queues_them() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    keep_one_version_for_no_time(&app).await;
    let mut written = Vec::new();
    for fill in b'1'..=b'5' {
        written.push(put_blob(&app, "/kept/a.bin", fill).await);
    }
    let node = node_of(&written[0]);
    let keys = version_keys(&app, node).await;
    assert_eq!(keys.len(), 5);
    let changes_before = count(&app, "SELECT count(*) FROM changes").await;

    let pruned = prune_versions(&app.state, app.tenant_id().await)
        .await
        .unwrap();

    assert_eq!(pruned, 3, "one kept version and the current one stay");
    assert_eq!(version_keys(&app, node).await, keys[3..]);
    let mut queued = queued_keys(&app).await;
    queued.sort();
    let mut oldest = keys[..3].to_vec();
    oldest.sort();
    assert_eq!(queued, oldest);
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes").await,
        changes_before,
        "the change log is never pruned"
    );
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn a_file_delete_queues_all_its_versions() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    let first = put_blob(&app, "/kept/a.bin", b'1').await;
    put_blob(&app, "/kept/a.bin", b'2').await;
    let mut keys = version_keys(&app, node_of(&first)).await;

    assert_eq!(app.root().delete_file("/kept/a.bin").await.status(), 204);

    assert_eq!(version_rows(&app, node_of(&first)).await, 0);
    let mut queued = queued_keys(&app).await;
    queued.sort();
    keys.sort();
    assert_eq!(queued, keys);
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn a_move_overwrite_queues_the_replaced_files_versions() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    let replaced = put_blob(&app, "/kept/dst.bin", b'1').await;
    put_blob(&app, "/kept/dst.bin", b'2').await;
    let mut replaced_keys = version_keys(&app, node_of(&replaced)).await;
    let moved = put_blob(&app, "/src.bin", b'3').await;
    let moved_keys = version_keys(&app, node_of(&moved)).await;

    let body = MoveRequest {
        from: p("/src.bin"),
        to: p("/kept/dst.bin"),
        overwrite: true,
        target_if_match: None,
    };
    assert_eq!(app.root().move_path(&body).await.status(), 200);

    assert_eq!(version_rows(&app, node_of(&replaced)).await, 0);
    let mut queued = queued_keys(&app).await;
    queued.sort();
    replaced_keys.sort();
    assert_eq!(queued, replaced_keys);
    assert_eq!(object_owner(&app, &moved_keys[0]).await, Some("versions"));
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn a_folder_delete_queues_every_files_objects() {
    const FILES: u8 = 10;
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    for file in 0..FILES {
        let path = format!("/kept/d/{file}.bin");
        put_blob(&app, &path, file).await;
        put_blob(&app, &path, file + FILES).await;
    }
    let mut keys = app
        .owner_texts("SELECT object_key FROM versions WHERE tenant_id = $1")
        .await;
    assert_eq!(keys.len(), 2 * usize::from(FILES));

    let deleted = app
        .root()
        .request(Method::POST, "/v1/delete-folder")
        .json(&DeleteFolderRequest { path: p("/kept/d") })
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200);

    assert_eq!(count(&app, "SELECT count(*) FROM versions").await, 0);
    let mut queued = queued_keys(&app).await;
    queued.sort();
    keys.sort();
    assert_eq!(queued, keys);
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn restore_copies_into_a_new_object_and_a_new_current_version() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    let first = put_blob(&app, "/kept/a.bin", b'1').await;
    put_blob(&app, "/kept/a.bin", b'2').await;
    let node = node_of(&first);
    let first_key = version_keys(&app, node).await.remove(0);
    let first_change = versions_at(&app, "/kept/a.bin")
        .await
        .versions
        .last()
        .unwrap()
        .change_id;

    let restored = app
        .root()
        .request(Method::POST, "/v1/restore")
        .json(&RestoreRequest {
            change_id: first_change,
            path: None,
            if_version: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(restored.status(), 200);

    let keys = version_keys(&app, node).await;
    assert_eq!(keys.len(), 3);
    let current_key = keys.last().unwrap();
    assert_ne!(current_key, &first_key, "restore copies into a new object");
    assert_eq!(object_owner(&app, &first_key).await, Some("versions"));
    let body = app
        .root()
        .get_file("/kept/a.bin")
        .await
        .bytes()
        .await
        .unwrap();
    assert_eq!(body.as_ref(), vec![b'1'; BLOB_BYTES].as_slice());
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn versions_lists_the_current_version_outside_any_policy() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "only").await;

    assert_eq!(versions_at(&app, "/a.md").await.versions.len(), 1);
    assert_references_intact(&app).await;
}

/// The keys pending in this tenant's `object_uploads`.
async fn pending_keys(app: &TestApp) -> Vec<String> {
    app.owner_texts("SELECT object_key FROM object_uploads WHERE tenant_id = $1")
        .await
}

#[tokio::test]
async fn a_committed_upload_leaves_no_pending_row() {
    let app = TestApp::spawn().await;
    let written = put_blob(&app, "/a.bin", b'x').await;

    let key = version_keys(&app, node_of(&written)).await.remove(0);
    assert_eq!(object_owner(&app, &key).await, Some("versions"));
    assert_eq!(pending_keys(&app).await, Vec::<String>::new());
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn a_refused_write_queues_its_upload_at_once() {
    let app = TestApp::spawn().await;
    let stale = common::etag_of(&app.root().put_text("/a.bin", "one").await);
    assert_eq!(app.root().put_text("/a.bin", "two").await.status(), 200);

    let refused = app
        .root()
        .request(Method::PUT, &Actor::file_url("/a.bin"))
        .header("if-match", stale.as_str())
        .body(vec![b'x'; BLOB_BYTES])
        .send()
        .await
        .unwrap();
    common::assert_refused(refused, 412, ErrorCode::VersionConflict).await;

    assert_eq!(pending_keys(&app).await, Vec::<String>::new());
    let queued = queued_keys(&app).await;
    assert_eq!(queued.len(), 1, "the refused write's upload is queued");
    assert!(in_bucket(&app, &queued[0]).await, "it waits out the grace");
    assert_references_intact(&app).await;
}

/// A body that breaks off after the inline limit has started an upload. The upload is
/// aborted and its key queued at once, not left pending.
#[tokio::test]
async fn a_broken_upload_body_queues_its_key() {
    const IDLE_TIMEOUT: Duration = Duration::from_secs(1);
    let app =
        TestApp::spawn_with(|config| config.limits.upload.body_idle_timeout = IDLE_TIMEOUT).await;
    let start = futures::stream::once(async {
        Ok::<_, std::io::Error>(bytes::Bytes::from(vec![b'x'; BLOB_BYTES]))
    });
    let broken = start.chain(futures::stream::pending());

    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url("/a.bin"))
        .body(reqwest::Body::wrap_stream(broken))
        .send()
        .await
        .unwrap();
    common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;

    assert_eq!(pending_keys(&app).await, Vec::<String>::new());
    assert_eq!(queued_keys(&app).await.len(), 1);
    assert_references_intact(&app).await;
}

/// Review focus 2: an upload that outlived the stale age had its key queued by the
/// stale-upload pass. Committing it would give the key two owners, so the commit is refused.
#[tokio::test]
async fn a_commit_after_its_pending_row_went_stale_is_refused() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    let key = BlobKey::for_new_blob(&app.state.config.blobs.prefix, tenant);
    register_upload(&app.state.db, tenant, &key).await.unwrap();
    app.owner_sql(&format!(
        "WITH stale AS (DELETE FROM object_uploads WHERE tenant_id = $1 AND object_key = '{key}'
                        RETURNING object_key)
         INSERT INTO object_deletes (tenant_id, object_key, delete_after, next_attempt_at)
         SELECT $1, object_key, now(), now() FROM stale",
        key = key.as_str()
    ))
    .await;

    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let refused = claim_upload(&mut tx, tenant, &key).await.unwrap_err();
    tx.rollback().await.unwrap();

    assert_eq!(refused.code, ErrorCode::Unavailable);
    assert_eq!(
        object_owner(&app, key.as_str()).await,
        Some("object_deletes")
    );
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn the_heartbeat_keeps_a_long_upload_fresh() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    let key = BlobKey::for_new_blob(&app.state.config.blobs.prefix, tenant);
    register_upload(&app.state.db, tenant, &key).await.unwrap();
    app.owner_sql(
        "UPDATE object_uploads SET heartbeat_at = now() - interval '1 hour' WHERE tenant_id = $1",
    )
    .await;

    let slow_upload = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        Ok::<(), AppError>(())
    };
    with_heartbeat(
        &app.state.db,
        tenant,
        &key,
        Duration::from_millis(50),
        slow_upload,
    )
    .await
    .unwrap();

    let fresh = app
        .owner_texts(
            "SELECT (heartbeat_at > now() - interval '1 second')::text
             FROM object_uploads WHERE tenant_id = $1",
        )
        .await;
    assert_eq!(fresh, ["true"]);
}

/// Heartbeat interval for the tests below: short, so a few run within a test.
const TEST_HEARTBEAT: Duration = Duration::from_millis(50);

/// An upload whose pending row was taken by the stale-upload pass has its key queued.
/// Finishing it would create an object no table owns, so the next heartbeat stops it.
#[tokio::test]
async fn an_upload_whose_pending_row_vanished_is_stopped() {
    const LONG_UPLOAD: Duration = Duration::from_secs(5);
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    let key = BlobKey::for_new_blob(&app.state.config.blobs.prefix, tenant);
    register_upload(&app.state.db, tenant, &key).await.unwrap();
    app.owner_sql("DELETE FROM object_uploads WHERE tenant_id = $1")
        .await;

    let started = std::time::Instant::now();
    let long_upload = async {
        tokio::time::sleep(LONG_UPLOAD).await;
        Ok::<(), AppError>(())
    };
    let stopped = with_heartbeat(&app.state.db, tenant, &key, TEST_HEARTBEAT, long_upload).await;

    let error = stopped.expect_err("the upload is stopped");
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert!(
        started.elapsed() < LONG_UPLOAD,
        "stopped at a heartbeat, not after the work"
    );
}

#[tokio::test]
async fn the_heartbeat_stops_when_the_work_ends() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    let key = BlobKey::for_new_blob(&app.state.config.blobs.prefix, tenant);
    register_upload(&app.state.db, tenant, &key).await.unwrap();

    let quick_upload = async { Ok::<(), AppError>(()) };
    with_heartbeat(&app.state.db, tenant, &key, TEST_HEARTBEAT, quick_upload)
        .await
        .unwrap();
    app.owner_sql(
        "UPDATE object_uploads SET heartbeat_at = now() - interval '1 hour' WHERE tenant_id = $1",
    )
    .await;
    tokio::time::sleep(TEST_HEARTBEAT * 4).await;

    let stale = app
        .owner_texts(
            "SELECT (heartbeat_at < now() - interval '59 minutes')::text
             FROM object_uploads WHERE tenant_id = $1",
        )
        .await;
    assert_eq!(stale, ["true"], "no heartbeat after the work ended");
}

#[tokio::test]
async fn restoring_a_pruned_version_is_not_found() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    keep_one_version_for_no_time(&app).await;
    for text in ["one", "two", "three"] {
        app.root().seed_text("/kept/a.md", text).await;
    }
    let oldest = versions_at(&app, "/kept/a.md")
        .await
        .versions
        .last()
        .unwrap()
        .change_id;
    prune_versions(&app.state, app.tenant_id().await)
        .await
        .unwrap();

    let restored = app
        .root()
        .request(Method::POST, "/v1/restore")
        .json(&RestoreRequest {
            change_id: oldest,
            path: None,
            if_version: None,
        })
        .send()
        .await
        .unwrap();
    common::assert_refused(restored, 404, ErrorCode::NotFound).await;
    assert_references_intact(&app).await;
}

/// Prunes every kept version of its tenant (retention with nothing kept, as
/// `prune_versions` would) just before it copies, then copies.
struct PruningBeforeCopy {
    inner: Arc<dyn BlobStore>,
    db: Db,
    tenant: TenantId,
    grace: Duration,
    pruned: AtomicI64,
}

#[async_trait]
impl BlobStore for PruningBeforeCopy {
    async fn start_upload(&self, key: &BlobKey) -> Result<Box<dyn BlobUpload>, BlobError> {
        self.inner.start_upload(key).await
    }
    async fn get(&self, key: &BlobKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError> {
        self.inner.get(key, range).await
    }
    async fn head(&self, key: &BlobKey) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(key).await
    }
    async fn delete_many(&self, keys: &[BlobKey]) -> Result<Vec<Result<(), BlobError>>, BlobError> {
        self.inner.delete_many(keys).await
    }
    async fn copy(&self, from: &BlobKey, to: &BlobKey) -> Result<(), BlobError> {
        let mut retention = self.db.tenant_tx(self.tenant).await.unwrap();
        let everything_old: DateTime<Utc> = sqlx::query_scalar("SELECT now() + interval '1 hour'")
            .fetch_one(&mut *retention)
            .await
            .unwrap();
        let pruned: i64 = sqlx::query_scalar(PRUNE_VERSIONS_SQL)
            .bind(self.tenant)
            .bind(self.grace.as_secs_f64())
            .bind(0_i64)
            .bind(everything_old)
            .fetch_one(&mut *retention)
            .await
            .unwrap();
        retention.commit().await.unwrap();
        self.pruned.fetch_add(pruned, Ordering::SeqCst);
        self.inner.copy(from, to).await
    }
    async fn presign_get(&self, key: &BlobKey, ttl: Duration) -> Result<String, BlobError> {
        self.inner.presign_get(key, ttl).await
    }
}

/// Review focus 3: retention prunes the version between restore's read and its copy. The
/// pruned object waits out its grace, so the copy still finds it and the restore commits.
#[tokio::test]
async fn restore_copies_even_when_the_version_is_pruned_mid_copy() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    let first = put_blob(&app, "/kept/a.bin", b'1').await;
    put_blob(&app, "/kept/a.bin", b'2').await;
    let kept_key = version_keys(&app, node_of(&first)).await.remove(0);
    let first_change = versions_at(&app, "/kept/a.bin")
        .await
        .versions
        .last()
        .unwrap()
        .change_id;
    let tenant = app.tenant_id().await;
    let pruning = Arc::new(PruningBeforeCopy {
        inner: app.state.blobs.clone(),
        db: app.state.db.clone(),
        tenant,
        grace: app.state.config.jobs.object_delete_grace,
        pruned: AtomicI64::new(0),
    });
    let pruning_app = serve_with_blobs(&app, pruning.clone()).await;

    let restored = pruning_app
        .root()
        .request(Method::POST, "/v1/restore")
        .json(&RestoreRequest {
            change_id: first_change,
            path: None,
            if_version: None,
        })
        .send()
        .await
        .unwrap();

    assert_eq!(restored.status(), 200);
    assert_eq!(pruning.pruned.load(Ordering::SeqCst), 1);
    let body = app
        .root()
        .get_file("/kept/a.bin")
        .await
        .bytes()
        .await
        .unwrap();
    assert_eq!(body.as_ref(), vec![b'1'; BLOB_BYTES].as_slice());
    assert_eq!(object_owner(&app, &kept_key).await, Some("object_deletes"));
    assert_references_intact(&app).await;
}

/// A second server for `app`'s tenant whose state uses `blobs`.
async fn serve_with_blobs(app: &TestApp, blobs: Arc<dyn BlobStore>) -> TestApp {
    let state = AppState {
        blobs,
        ..app.state.clone()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(serve_on(listener, state.clone()));
    TestApp::from_server(TestServer {
        base_url,
        metrics_base_url: app.metrics_base_url.clone(),
        tenant: app.tenant.clone(),
        state,
    })
}

/// Spec decision 3: `stat`, `list`, `glob`, `grep` and an inline read gain no join.
#[test]
fn the_browse_statements_never_read_versions() {
    let statements = [
        ("NODE_COLUMNS", NODE_COLUMNS.to_owned()),
        ("NODE_FROM", NODE_FROM.to_owned()),
        ("nodes_at_paths_sql", nodes_at_paths_sql()),
        ("HAS_DESCENDANTS_SQL", HAS_DESCENDANTS_SQL.to_owned()),
        ("LIST_CHILDREN_SQL", LIST_CHILDREN_SQL.to_owned()),
        ("EXISTING_FOLDERS_SQL", EXISTING_FOLDERS_SQL.to_owned()),
        (
            "READABLE_DESCENDANTS_SQL",
            READABLE_DESCENDANTS_SQL.to_owned(),
        ),
        ("SCOPES_SQL", SCOPES_SQL.to_owned()),
        ("BASENAME_PAGE_SQL", BASENAME_PAGE_SQL.to_owned()),
        ("RANGE_PAGE_SQL", RANGE_PAGE_SQL.to_owned()),
        ("GREP_PAGE_SQL", GREP_PAGE_SQL.to_owned()),
        ("READ_CONTENT_SQL", READ_CONTENT_SQL.to_owned()),
    ];
    for (name, sql) in statements {
        assert!(!sql.contains("versions"), "{name} reads versions: {sql}");
    }
}

/// Spec decision 2: a version row deleted any other way would release its object without
/// queueing it.
#[test]
fn only_delete_versions_deletes_version_rows() {
    let pattern =
        regex::Regex::new(r"(?i)(delete\s+from|truncate)\s+(only\s+)?(\w+\.)?versions(_p\d+)?\b")
            .unwrap();
    let src = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src"));
    let mut found = Vec::new();
    let mut pending = vec![src.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let source = std::fs::read_to_string(&path).unwrap();
                let relative = path.strip_prefix(src).unwrap().display().to_string();
                found.extend(pattern.find_iter(&source).map(|_| relative.clone()));
            }
        }
    }
    assert_eq!(found, ["store/objects.rs"]);
}
