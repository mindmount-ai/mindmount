use crate::batch::{BatchForm, delete_json, item_statuses, items_json, put_json, send_batch};
use crate::common;
use crate::folders::delete_folder;

use std::collections::BTreeSet;
use std::time::Duration;

use bytes::Bytes;
use common::{Actor, TestApp};
use futures::TryStreamExt;
use mindmount_server::blobs::{BlobKey, ByteRange, build_blob_store};
use mindmount_server::config::{BlobBackend, BlobConfig, UploadLimits};
use mindmount_server::store::ids::TenantId;
use mindmount_server::store::object_queue::{self, OBJECT_DELETE_GRACE};
use reqwest::Method;

fn store() -> std::sync::Arc<dyn mindmount_server::blobs::BlobStore> {
    let env = common::env();
    let config = BlobConfig {
        backend: BlobBackend::S3,
        bucket: env.bucket.clone(),
        region: "us-east-1".into(),
        endpoint: Some(env.s3_endpoint.parse().expect("the S3 endpoint is a URL")),
        force_path_style: true,
        prefix: "test".into(),
    };
    build_blob_store(&config, &UploadLimits::default()).unwrap()
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect()
}

#[tokio::test]
async fn uploads_in_parts_and_reads_back() {
    let store = store();
    let key = BlobKey::for_new_blob("test", TenantId::new_v4());
    let data = pattern(20 * 1024 * 1024);

    let mut upload = store.start_upload(&key).await.unwrap();
    for chunk in data.chunks(1024 * 1024) {
        upload.write(Bytes::copy_from_slice(chunk)).await.unwrap();
    }
    upload.finish().await.unwrap();

    assert_eq!(
        store.head(&key).await.unwrap().unwrap().size,
        data.len() as u64
    );
    let body: Vec<u8> = store
        .get(&key, None)
        .await
        .unwrap()
        .map_ok(|b| b.to_vec())
        .try_concat()
        .await
        .unwrap();
    assert_eq!(body, data);

    let range = ByteRange {
        start: 10,
        end_exclusive: 20,
    };
    let part: Vec<u8> = store
        .get(&key, Some(range))
        .await
        .unwrap()
        .map_ok(|b| b.to_vec())
        .try_concat()
        .await
        .unwrap();
    assert_eq!(part, data[10..20]);
}

#[tokio::test]
async fn abort_leaves_no_object() {
    let store = store();
    let key = BlobKey::for_new_blob("test", TenantId::new_v4());
    let mut upload = store.start_upload(&key).await.unwrap();
    upload.write(Bytes::from_static(b"partial")).await.unwrap();
    upload.abort().await.unwrap();
    assert!(store.head(&key).await.unwrap().is_none());
}

#[tokio::test]
async fn delete_is_idempotent_and_presign_names_the_key() {
    let store = store();
    let key = BlobKey::for_new_blob("test", TenantId::new_v4());
    let mut upload = store.start_upload(&key).await.unwrap();
    upload.write(Bytes::from_static(b"hello")).await.unwrap();
    upload.finish().await.unwrap();

    let url = store
        .presign_get(&key, Duration::from_secs(60))
        .await
        .unwrap();
    assert!(url.contains(key.as_str()), "{url}");

    store.delete(&key).await.unwrap();
    store.delete(&key).await.unwrap();
    assert!(store.head(&key).await.unwrap().is_none());
}

/// One byte over the default inline limit, so the body always goes to S3.
pub(crate) const LARGE_FILE_BYTES: usize = mindmount_proto::DEFAULT_INLINE_MAX_BYTES + 1;
/// How long a test waits for a request it expects to finish.
const REQUEST_LIMIT: Duration = Duration::from_secs(20);

/// Writes `fill` bytes at `path`, large enough to be stored in S3.
pub(crate) async fn put_large(app: &TestApp, path: &str, fill: u8) {
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url(path))
        .body(vec![fill; LARGE_FILE_BYTES])
        .send()
        .await
        .unwrap();
    assert!(
        response.status().is_success(),
        "{path}: {}",
        response.status()
    );
}

/// The S3 key of the file at `path`.
pub(crate) async fn object_key(app: &TestApp, path: &str) -> String {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT object_key FROM nodes WHERE path = $1 AND object_key IS NOT NULL")
        .bind(path)
        .fetch_one(&mut *tx)
        .await
        .unwrap_or_else(|error| panic!("{path} has no object key: {error}"))
}

/// The keys in the delete queue.
pub(crate) async fn queued(app: &TestApp) -> BTreeSet<String> {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT object_key FROM object_deletes")
        .fetch_all(&mut *tx)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

fn set_of<const N: usize>(keys: [&String; N]) -> BTreeSet<String> {
    keys.into_iter().cloned().collect()
}

/// Points the file at `path` at `key` (with its block hashes, hash and size), as the table
/// owner: two nodes then share one key, as a restore to another path makes them.
async fn share_key(app: &TestApp, path: &str, key: &str) {
    let tenant = app.tenant_id().await;
    sqlx::query(
        "UPDATE nodes SET (object_key, content_blocks, content_hash, size_bytes) =
             (SELECT o.object_key, o.content_blocks, o.content_hash, o.size_bytes FROM nodes o
              WHERE o.tenant_id = $1 AND o.object_key = $3)
         WHERE tenant_id = $1 AND path = $2",
    )
    .bind(tenant)
    .bind(path)
    .bind(key)
    .execute(app.owner_pool().await)
    .await
    .unwrap();
}

#[tokio::test]
async fn overwriting_a_large_file_queues_its_old_object() {
    let app = TestApp::spawn().await;
    put_large(&app, "/a.bin", 1).await;
    let old = object_key(&app, "/a.bin").await;
    put_large(&app, "/a.bin", 2).await;
    let new = object_key(&app, "/a.bin").await;

    assert_ne!(old, new, "every upload is its own object");
    assert_eq!(queued(&app).await, set_of([&old]));
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let waits_the_grace: bool = sqlx::query_scalar(
        "SELECT next_attempt_at >= queued_at + make_interval(secs => $1) FROM object_deletes",
    )
    .bind(OBJECT_DELETE_GRACE.as_secs_f64())
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert!(
        waits_the_grace,
        "the old object outlives the reads that started before"
    );
    let objects = common::bucket::objects(&app).await;
    assert!(
        objects.contains(&old) && objects.contains(&new),
        "{objects:?}"
    );
    let read = app.root().get_file("/a.bin").await.bytes().await.unwrap();
    assert_eq!(read.as_ref(), vec![2; LARGE_FILE_BYTES]);
}

#[tokio::test]
async fn deleting_a_large_file_queues_its_object() {
    let app = TestApp::spawn().await;
    put_large(&app, "/a.bin", 1).await;
    let key = object_key(&app, "/a.bin").await;
    assert!(app.root().delete_file("/a.bin").await.status().is_success());
    assert_eq!(queued(&app).await, set_of([&key]));
}

#[tokio::test]
async fn identical_uploads_are_separate_objects() {
    let app = TestApp::spawn().await;
    put_large(&app, "/a.bin", 7).await;
    put_large(&app, "/b.bin", 7).await;
    let a = object_key(&app, "/a.bin").await;
    let b = object_key(&app, "/b.bin").await;
    assert_ne!(a, b);
    assert_eq!(common::bucket::objects(&app).await, set_of([&a, &b]));
    assert!(app.root().delete_file("/a.bin").await.status().is_success());
    assert_eq!(
        queued(&app).await,
        set_of([&a]),
        "the other file keeps its own"
    );
}

#[tokio::test]
async fn an_inline_overwrite_queues_nothing() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "one").await;
    app.root().seed_text("/a.md", "two").await;
    assert!(app.root().delete_file("/a.md").await.status().is_success());
    assert_eq!(queued(&app).await, BTreeSet::new());
}

#[tokio::test]
async fn a_folder_delete_and_a_batch_delete_queue_their_objects() {
    let app = TestApp::spawn().await;
    put_large(&app, "/f/a.bin", 1).await;
    put_large(&app, "/f/deep/b.bin", 2).await;
    app.root().seed_text("/f/c.md", "inline").await;
    let in_folder = [
        object_key(&app, "/f/a.bin").await,
        object_key(&app, "/f/deep/b.bin").await,
    ];
    assert_eq!(delete_folder(app.root(), "/f").await.status(), 200);
    assert_eq!(queued(&app).await, in_folder.iter().cloned().collect());

    put_large(&app, "/c.bin", 3).await;
    put_large(&app, "/d.bin", 4).await;
    put_large(&app, "/e.bin", 5).await;
    let in_batch = [
        object_key(&app, "/c.bin").await,
        object_key(&app, "/d.bin").await,
        object_key(&app, "/e.bin").await,
    ];
    let form = BatchForm::new(items_json(vec![
        delete_json("/c.bin"),
        delete_json("/d.bin"),
        put_json("/e.bin", "small"),
    ]))
    .part("small", "now inline");
    assert_eq!(
        item_statuses(send_batch(app.root(), form).await).await,
        [204, 204, 200]
    );
    let expected: BTreeSet<String> = in_folder.iter().chain(&in_batch).cloned().collect();
    assert_eq!(queued(&app).await, expected);
}

#[tokio::test]
async fn a_key_another_node_references_is_not_queued() {
    let app = TestApp::spawn().await;
    put_large(&app, "/a.bin", 1).await;
    put_large(&app, "/b.bin", 2).await;
    let key = object_key(&app, "/a.bin").await;
    share_key(&app, "/b.bin", &key).await;

    assert!(app.root().delete_file("/a.bin").await.status().is_success());
    assert_eq!(queued(&app).await, BTreeSet::new(), "/b.bin still uses it");
    assert_eq!(
        app.root()
            .get_file("/b.bin")
            .await
            .bytes()
            .await
            .unwrap()
            .as_ref(),
        vec![1; LARGE_FILE_BYTES]
    );
    assert!(app.root().delete_file("/b.bin").await.status().is_success());
    assert_eq!(queued(&app).await, set_of([&key]));
}

/// Two transactions remove the last two references to one key at once. Without the key lock
/// each would still see the other's row and neither would queue it.
#[tokio::test]
async fn two_last_removals_of_one_key_queue_it_once() {
    let app = TestApp::spawn().await;
    put_large(&app, "/a.bin", 1).await;
    put_large(&app, "/b.bin", 2).await;
    let key = object_key(&app, "/a.bin").await;
    share_key(&app, "/b.bin", &key).await;
    let tenant = app.tenant_id().await;

    let mut owner = app.owner_pool().await.begin().await.unwrap();
    let owner_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *owner)
        .await
        .unwrap();
    sqlx::query("DELETE FROM nodes WHERE tenant_id = $1 AND path = '/b.bin'")
        .bind(tenant)
        .execute(&mut *owner)
        .await
        .unwrap();
    let blob_key = BlobKey::from_stored(key.clone());
    object_queue::release_keys(&mut owner, tenant, &[&blob_key], OBJECT_DELETE_GRACE)
        .await
        .unwrap();

    let delete = tokio::spawn(
        app.root()
            .request(Method::DELETE, &Actor::file_url("/a.bin"))
            .send(),
    );
    common::wait_until_blocked_by(&app, owner_pid).await;
    assert!(!delete.is_finished(), "the delete waits for the key lock");
    owner.commit().await.unwrap();

    let response = tokio::time::timeout(REQUEST_LIMIT, delete)
        .await
        .expect("the delete finishes once the key lock is free")
        .unwrap()
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
    assert_eq!(queued(&app).await, set_of([&key]));
}
