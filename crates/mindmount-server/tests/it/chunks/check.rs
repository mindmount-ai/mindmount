//! The check of a tenant's chunks against its rows (spec §7): orphans and missing chunks,
//! each confirmed before it is reported, and `queue_orphans`, which only queues.

use crate::common;
use crate::history::policy::history_on;
use crate::object_queue::{PAST_THE_GRACE_MINUTES, delete_pass};

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use common::{TestApp, clock};
use futures::StreamExt;
use futures::stream::{self, BoxStream};
use mindmount_proto::ids::{ChangeId, NodeId};
use mindmount_server::blobs::{BlobError, BlobMeta, BlobStore, ByteRange, ByteStream};
use mindmount_server::chunks::check::{CheckReport, Holder, Missing, check_tenant};
use mindmount_server::chunks::key::ChunkKey;
use mindmount_server::store::object_queue::queue_dropped;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::storage::{CHUNK, manifest_of, pattern, put_bytes};

/// How long a test waits for another task.
const WAIT: Duration = Duration::from_secs(20);

pub(crate) async fn check(app: &TestApp, queue_orphans: bool) -> CheckReport {
    check_with(app, app.state.blobs.as_ref(), queue_orphans).await
}

async fn check_with(app: &TestApp, blobs: &dyn BlobStore, queue_orphans: bool) -> CheckReport {
    let tenant = app.tenant_id().await;
    let prefix = &app.state.config.blobs.prefix;
    tokio::time::timeout(
        WAIT,
        check_tenant(&app.state.db, blobs, prefix, tenant, queue_orphans),
    )
    .await
    .expect("a check finishes")
    .unwrap()
}

/// The check finds nothing: every chunk object is held, pending or queued, and every held id
/// has its object.
pub(crate) async fn assert_check_finds_nothing(app: &TestApp) {
    let report = check(app, false).await;
    assert!(report.is_clean(), "{report:?}");
}

/// Writes an object for a fresh chunk id of the app's tenant that no row knows.
pub(crate) async fn put_stray_object(app: &TestApp) -> Uuid {
    let id = Uuid::new_v4();
    let key = key_of(app, id).await;
    app.state
        .blobs
        .put(&key, Bytes::from_static(b"stray"))
        .await
        .unwrap();
    id
}

async fn key_of(app: &TestApp, id: Uuid) -> ChunkKey {
    let tenant = app.tenant_id().await;
    ChunkKey::new(&app.state.config.blobs.prefix, tenant, id)
}

async fn object_exists(app: &TestApp, id: Uuid) -> bool {
    let key = key_of(app, id).await;
    app.state.blobs.head(&key).await.unwrap().is_some()
}

pub(crate) async fn delete_object(app: &TestApp, id: Uuid) {
    let key = key_of(app, id).await;
    for (_, result) in app.state.blobs.delete_many(&[key]).await {
        result.unwrap();
    }
}

pub(crate) async fn node_id(app: &TestApp, path: &str) -> NodeId {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT id FROM nodes WHERE path = $1")
        .bind(path)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
}

/// The version of `path` that holds `chunk`.
async fn version_holding(app: &TestApp, path: &str, chunk: Uuid) -> ChangeId {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT change_id FROM versions WHERE path = $1 AND $2 = ANY(chunk_ids)")
        .bind(path)
        .bind(chunk)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_tenant_with_files_and_history_is_clean() {
    let app = TestApp::spawn().await;
    history_on(&app, "/", 7).await;
    put_bytes(&app, "/a.bin", pattern(CHUNK + 1)).await;
    put_bytes(&app, "/a.bin", vec![7; CHUNK + 1]).await;

    let report = check(&app, false).await;
    assert!(report.is_clean(), "{report:?}");
    assert_eq!(report.listed, 4, "two chunks a version");
}

#[tokio::test]
async fn an_object_in_no_manifest_is_an_orphan() {
    let app = TestApp::spawn().await;
    put_bytes(&app, "/a.bin", pattern(CHUNK + 1)).await;
    let stray = put_stray_object(&app).await;

    let report = check(&app, false).await;
    assert_eq!(report.orphans, vec![stray]);
    assert!(report.missing.is_empty(), "{report:?}");
    assert_eq!(report.listed, 3);
    assert!(
        object_exists(&app, stray).await,
        "the check deletes nothing"
    );
}

#[tokio::test]
async fn a_pending_upload_and_a_queued_id_are_not_orphans() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    let pending = put_stray_object(&app).await;
    let queued = put_stray_object(&app).await;
    let stray = put_stray_object(&app).await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("INSERT INTO object_uploads (tenant_id, chunk_id) VALUES ($1, $2)")
        .bind(tenant)
        .bind(pending)
        .execute(&mut *tx)
        .await
        .unwrap();
    queue_dropped(&mut tx, tenant, &[queued]).await.unwrap();
    tx.commit().await.unwrap();

    let report = check(&app, false).await;
    assert_eq!(report.orphans, vec![stray], "only the stray one");
    assert_eq!(report.listed, 3);
}

#[tokio::test]
async fn an_id_with_no_object_is_missing() {
    let app = TestApp::spawn().await;
    history_on(&app, "/", 7).await;
    put_bytes(&app, "/a.bin", pattern(CHUNK + 1)).await;
    let (ids, _) = manifest_of(&app, "/a.bin").await;
    let gone = ids[1];
    delete_object(&app, gone).await;

    let report = check(&app, false).await;
    assert!(report.orphans.is_empty(), "{report:?}");
    let version = version_holding(&app, "/a.bin", gone).await;
    let node = node_id(&app, "/a.bin").await;
    let mut missing = report.missing.clone();
    missing.sort_by_key(|m| matches!(m.holder, Holder::Version(_)));
    assert_eq!(
        missing,
        vec![
            Missing {
                chunk: gone,
                holder: Holder::Node(node),
            },
            Missing {
                chunk: gone,
                holder: Holder::Version(version),
            },
        ],
        "the file and its version both hold it"
    );
    assert_eq!(report.listed, 1);
}

#[tokio::test]
async fn queue_orphans_queues_and_never_deletes() {
    let app = TestApp::spawn().await;
    let stray = put_stray_object(&app).await;

    let report = check(&app, true).await;
    assert_eq!(report.orphans, vec![stray]);
    assert!(object_exists(&app, stray).await, "queued, not deleted");
    assert!(common::bucket::queued_ids(&app).await.contains(&stray));

    let again = check(&app, true).await;
    assert!(again.is_clean(), "a queued object is no orphan: {again:?}");
    let pass = tokio::time::timeout(WAIT, delete_pass(&app))
        .await
        .expect("a delete pass finishes");
    assert_eq!(pass.deleted, 0, "due after the grace: {pass:?}");
    assert!(object_exists(&app, stray).await);

    clock::age(&app, PAST_THE_GRACE_MINUTES).await;
    let pass = tokio::time::timeout(WAIT, delete_pass(&app))
        .await
        .expect("a delete pass finishes");
    assert_eq!(pass.deleted, 1, "{pass:?}");
    assert!(!object_exists(&app, stray).await);
    assert_check_finds_nothing(&app).await;
}

/// The server's blob store with a listing that, once read whole, waits until the test lets it
/// go: what the check reads is then older than the rows it reads.
struct HeldListing {
    inner: Arc<dyn BlobStore>,
    reached: Arc<Semaphore>,
    release: Arc<Semaphore>,
}

#[async_trait]
impl BlobStore for HeldListing {
    async fn put(&self, key: &ChunkKey, bytes: Bytes) -> Result<(), BlobError> {
        self.inner.put(key, bytes).await
    }
    async fn get(&self, key: &ChunkKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError> {
        self.inner.get(key, range).await
    }
    async fn head(&self, key: &ChunkKey) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(key).await
    }
    async fn delete_many(&self, keys: &[ChunkKey]) -> Vec<(ChunkKey, Result<(), BlobError>)> {
        self.inner.delete_many(keys).await
    }
    fn list(&self, prefix: &str) -> BoxStream<'static, Result<ChunkKey, BlobError>> {
        let listing = self.inner.list(prefix);
        let (reached, release) = (self.reached.clone(), self.release.clone());
        stream::once(async move {
            let keys: Vec<Result<ChunkKey, BlobError>> = listing.collect().await;
            reached.add_permits(1);
            release.acquire().await.unwrap().forget();
            stream::iter(keys)
        })
        .flatten()
        .boxed()
    }
}

/// A save replaces the file's chunks and the worker deletes the old objects while the
/// listing is held: the new chunks are not listed but held (a fresh read and a `HEAD` clear
/// them), and the old ones are listed but no row knows them (a `HEAD` clears them).
#[tokio::test]
async fn a_release_racing_the_listing_is_not_reported_missing() {
    let app = TestApp::spawn().await;
    put_bytes(&app, "/a.bin", pattern(CHUNK + 1)).await;
    let (old, _) = manifest_of(&app, "/a.bin").await;
    let held = HeldListing {
        inner: app.state.blobs.clone(),
        reached: Arc::new(Semaphore::new(0)),
        release: Arc::new(Semaphore::new(0)),
    };
    let (reached, release) = (held.reached.clone(), held.release.clone());
    let checking = tokio::spawn({
        let app_state = app.state.clone();
        let tenant = app.tenant_id().await;
        async move {
            let prefix = app_state.config.blobs.prefix.clone();
            check_tenant(&app_state.db, &held, &prefix, tenant, false).await
        }
    });
    tokio::time::timeout(WAIT, reached.acquire())
        .await
        .expect("the check lists")
        .unwrap()
        .forget();

    put_bytes(&app, "/a.bin", vec![7; CHUNK + 1]).await;
    clock::age(&app, PAST_THE_GRACE_MINUTES).await;
    let pass = tokio::time::timeout(WAIT, delete_pass(&app))
        .await
        .expect("a delete pass finishes");
    assert_eq!(pass.deleted, old.len(), "{pass:?}");
    release.add_permits(1);

    let report = tokio::time::timeout(WAIT, checking)
        .await
        .expect("the check finishes")
        .unwrap()
        .unwrap();
    assert!(report.is_clean(), "{report:?}");
    assert_eq!(report.listed, old.len(), "the listing predates the save");
    assert_check_finds_nothing(&app).await;
}
