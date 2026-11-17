use crate::batch::{BatchForm, delete_json, item_statuses, items_json, put_json, send_batch};
use crate::common;
use crate::folders::delete_folder;

use std::collections::BTreeSet;

use bytes::Bytes;
use common::{Actor, TestApp};
use futures::TryStreamExt;
use mindmount_server::blobs::{ByteRange, build_blob_store};
use mindmount_server::chunks::key::ChunkKey;
use mindmount_server::config::{BlobBackend, BlobConfig};
use mindmount_server::store::ids::TenantId;
use mindmount_server::store::object_queue::OBJECT_DELETE_GRACE;
use reqwest::Method;
use uuid::Uuid;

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
    build_blob_store(&config).unwrap()
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect()
}

fn new_key() -> ChunkKey {
    ChunkKey::new("test", TenantId::new_v4(), Uuid::new_v4())
}

async fn read(
    store: &dyn mindmount_server::blobs::BlobStore,
    key: &ChunkKey,
    range: Option<ByteRange>,
) -> Vec<u8> {
    store
        .get(key, range)
        .await
        .unwrap()
        .map_ok(|b| b.to_vec())
        .try_concat()
        .await
        .unwrap()
}

#[tokio::test]
async fn puts_and_reads_back_whole_and_ranged() {
    let store = store();
    let key = new_key();
    let data = pattern(5 * 1024 * 1024);
    store.put(&key, Bytes::from(data.clone())).await.unwrap();

    assert_eq!(
        store.head(&key).await.unwrap().unwrap().size,
        data.len() as u64
    );
    assert_eq!(read(store.as_ref(), &key, None).await, data);
    let range = ByteRange {
        start: 10,
        end_exclusive: 20,
    };
    assert_eq!(read(store.as_ref(), &key, Some(range)).await, data[10..20]);
}

#[tokio::test]
async fn delete_many_is_idempotent() {
    let store = store();
    let (kept, gone) = (new_key(), new_key());
    store.put(&kept, Bytes::from_static(b"kept")).await.unwrap();
    store.put(&gone, Bytes::from_static(b"gone")).await.unwrap();

    for _ in 0..2 {
        let answers = store.delete_many(std::slice::from_ref(&gone)).await;
        assert!(
            answers.iter().all(|(_, result)| result.is_ok()),
            "{answers:?}"
        );
    }
    assert!(store.head(&gone).await.unwrap().is_none());
    assert!(store.head(&kept).await.unwrap().is_some());
}

/// One byte over the default inline limit, so the body always goes to S3 (one chunk).
pub(crate) const LARGE_FILE_BYTES: usize = mindmount_proto::DEFAULT_INLINE_MAX_BYTES + 1;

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

/// The chunk ids of the file at `path`.
pub(crate) async fn chunk_ids(app: &TestApp, path: &str) -> BTreeSet<Uuid> {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let ids: Option<Vec<Uuid>> = sqlx::query_scalar("SELECT chunk_ids FROM nodes WHERE path = $1")
        .bind(path)
        .fetch_one(&mut *tx)
        .await
        .unwrap_or_else(|error| panic!("{path} has no row: {error}"));
    ids.unwrap_or_else(|| panic!("{path} has no chunks"))
        .into_iter()
        .collect()
}

/// The chunk ids in the delete queue.
pub(crate) async fn queued(app: &TestApp) -> BTreeSet<Uuid> {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT chunk_id FROM object_deletes")
        .fetch_all(&mut *tx)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

fn union<const N: usize>(sets: [&BTreeSet<Uuid>; N]) -> BTreeSet<Uuid> {
    sets.into_iter().flatten().copied().collect()
}

#[tokio::test]
async fn overwriting_a_large_file_queues_its_old_chunks() {
    let app = TestApp::spawn().await;
    put_large(&app, "/a.bin", 1).await;
    let old = chunk_ids(&app, "/a.bin").await;
    put_large(&app, "/a.bin", 2).await;
    let new = chunk_ids(&app, "/a.bin").await;

    assert!(old.is_disjoint(&new), "every upload is its own chunks");
    assert_eq!(queued(&app).await, old);
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let waits_the_grace: bool = sqlx::query_scalar(
        "SELECT bool_and(next_attempt_at >= queued_at + make_interval(secs => $1))
         FROM object_deletes",
    )
    .bind(OBJECT_DELETE_GRACE.as_secs_f64())
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert!(
        waits_the_grace,
        "the old chunks outlive the reads that started before"
    );
    let objects = common::bucket::object_ids(&app).await;
    assert!(union([&old, &new]).is_subset(&objects), "{objects:?}");
    let read = app.root().get_file("/a.bin").await.bytes().await.unwrap();
    assert_eq!(read.as_ref(), vec![2; LARGE_FILE_BYTES]);
}

#[tokio::test]
async fn deleting_a_large_file_queues_its_chunks() {
    let app = TestApp::spawn().await;
    put_large(&app, "/a.bin", 1).await;
    let ids = chunk_ids(&app, "/a.bin").await;
    assert!(app.root().delete_file("/a.bin").await.status().is_success());
    assert_eq!(queued(&app).await, ids);
}

#[tokio::test]
async fn identical_uploads_are_separate_chunks() {
    let app = TestApp::spawn().await;
    put_large(&app, "/a.bin", 7).await;
    put_large(&app, "/b.bin", 7).await;
    let a = chunk_ids(&app, "/a.bin").await;
    let b = chunk_ids(&app, "/b.bin").await;
    assert!(a.is_disjoint(&b));
    assert_eq!(common::bucket::object_ids(&app).await, union([&a, &b]));
    assert!(app.root().delete_file("/a.bin").await.status().is_success());
    assert_eq!(queued(&app).await, a, "the other file keeps its own");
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
async fn a_folder_delete_and_a_batch_delete_queue_their_chunks() {
    let app = TestApp::spawn().await;
    put_large(&app, "/f/a.bin", 1).await;
    put_large(&app, "/f/deep/b.bin", 2).await;
    app.root().seed_text("/f/c.md", "inline").await;
    let in_folder = union([
        &chunk_ids(&app, "/f/a.bin").await,
        &chunk_ids(&app, "/f/deep/b.bin").await,
    ]);
    assert_eq!(delete_folder(app.root(), "/f").await.status(), 200);
    assert_eq!(queued(&app).await, in_folder);

    put_large(&app, "/c.bin", 3).await;
    put_large(&app, "/d.bin", 4).await;
    put_large(&app, "/e.bin", 5).await;
    let in_batch = union([
        &chunk_ids(&app, "/c.bin").await,
        &chunk_ids(&app, "/d.bin").await,
        &chunk_ids(&app, "/e.bin").await,
    ]);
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
    assert_eq!(queued(&app).await, union([&in_folder, &in_batch]));
}
