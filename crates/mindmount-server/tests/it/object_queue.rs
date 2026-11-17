//! Pending uploads and the delete queue (spec "Content storage without history", and the
//! chunked storage spec §2): every chunk is registered before its first byte, adopted by the
//! write that stores it, and otherwise queued; the delete worker deletes a queued chunk's
//! object after the grace, once no row holds it.
//!
//! "spec" names `docs/specs/2026-11-13-file-history.md`; "spec N" is its design section N.

use crate::blobs::{chunk_ids, put_large, queued};
use crate::common;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use common::{Actor, TestApp};
use futures::stream::BoxStream;
use mindmount_proto::error::ErrorCode;
use mindmount_server::app::AppState;
use mindmount_server::blobs::{BlobError, BlobMeta, BlobStore, ByteRange, ByteStream};
use mindmount_server::chunks::key::ChunkKey;
use mindmount_server::chunks::upload;
use mindmount_server::config::Config;
use mindmount_server::store::object_queue::{
    self, DELETE_CLAIM_LEASE, DeletePass, run_delete_pass_for_tenant,
};
use reqwest::Method;
use tokio::sync::Semaphore;
use uuid::Uuid;

/// One byte over the default inline limit, so the body always goes to S3 (one chunk).
const LARGE_FILE_BYTES: usize = mindmount_proto::DEFAULT_INLINE_MAX_BYTES + 1;
/// How long a test waits for a request it expects to finish.
const REQUEST_LIMIT: Duration = Duration::from_secs(20);
/// A heartbeat fast enough for a test to see it.
const TEST_HEARTBEAT: Duration = Duration::from_millis(100);
/// Ages past `OBJECT_DELETE_GRACE` (60 minutes).
pub(crate) const PAST_THE_GRACE_MINUTES: i64 = 61;
/// Ages past `UPLOAD_STALE_AFTER` (15 minutes).
const PAST_STALE_MINUTES: i64 = 16;
const FAILURES_METRIC: &str = "mindmount_object_delete_failures_total";

/// Holds an armed chunk `PUT` until the test releases it.
pub(crate) struct Gate {
    armed: AtomicBool,
    reached: Semaphore,
    release: Semaphore,
    /// The ids of the chunks that reached the gate, in order.
    seen: Mutex<Vec<Uuid>>,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            armed: AtomicBool::new(false),
            reached: Semaphore::new(0),
            release: Semaphore::new(0),
            seen: Mutex::new(Vec::new()),
        }
    }
}

impl Gate {
    /// From now on, every chunk `PUT` waits at the gate.
    pub(crate) fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    /// Waits until a chunk `PUT` waits at the gate; answers its chunk id.
    pub(crate) async fn reached(&self) -> Uuid {
        tokio::time::timeout(REQUEST_LIMIT, self.reached.acquire())
            .await
            .expect("a chunk upload reaches the gate")
            .unwrap()
            .forget();
        *self
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last()
            .expect("the gate saw a chunk")
    }

    /// Lets one waiting chunk `PUT` go on.
    pub(crate) fn release(&self) {
        self.release.add_permits(1);
    }

    async fn pass(&self, key: &ChunkKey) {
        if !self.armed.load(Ordering::SeqCst) {
            return;
        }
        let id = key.chunk_id().expect("a chunk key");
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(id);
        self.reached.add_permits(1);
        self.release.acquire().await.unwrap().forget();
    }
}

/// The server's blob store, with chunk `PUT`s that a `Gate` can hold and deletes that fail
/// for the keys in `failing`.
pub(crate) struct TestStore {
    inner: Arc<dyn BlobStore>,
    gate: Arc<Gate>,
    failing: Arc<Mutex<BTreeSet<String>>>,
}

fn injected_failure() -> BlobError {
    BlobError::Storage(object_store::Error::Generic {
        store: "test",
        source: "an injected delete failure".into(),
    })
}

#[async_trait]
impl BlobStore for TestStore {
    async fn put(&self, key: &ChunkKey, bytes: Bytes) -> Result<(), BlobError> {
        self.gate.pass(key).await;
        self.inner.put(key, bytes).await
    }
    async fn get(&self, key: &ChunkKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError> {
        self.inner.get(key, range).await
    }
    async fn head(&self, key: &ChunkKey) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(key).await
    }
    async fn delete_many(&self, keys: &[ChunkKey]) -> Vec<(ChunkKey, Result<(), BlobError>)> {
        let failing = self
            .failing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let (fail, pass): (Vec<ChunkKey>, Vec<ChunkKey>) = keys
            .iter()
            .cloned()
            .partition(|key| failing.contains(key.as_str()));
        let mut results = self.inner.delete_many(&pass).await;
        results.extend(fail.into_iter().map(|key| (key, Err(injected_failure()))));
        results
    }
    fn list(&self, prefix: &str) -> BoxStream<'static, Result<ChunkKey, BlobError>> {
        self.inner.list(prefix)
    }
}

/// An app whose blob store is a `TestStore`, with the handles a test drives it by. It writes
/// one chunk at a time (`upload_chunks_in_flight = 1`), so its pending uploads are exactly
/// the chunks being written.
pub(crate) struct WrappedApp {
    pub(crate) app: TestApp,
    pub(crate) gate: Arc<Gate>,
    failing: Arc<Mutex<BTreeSet<String>>>,
}

impl WrappedApp {
    pub(crate) async fn spawn() -> Self {
        let gate = Arc::new(Gate::default());
        let failing = Arc::new(Mutex::new(BTreeSet::new()));
        let (store_gate, store_failing) = (gate.clone(), failing.clone());
        let app = TestApp::spawn_with_state(move |state: &mut AppState| {
            let mut config = Config::clone(&state.config);
            config.limits.upload.upload_chunks_in_flight = 1;
            state.config = Arc::new(config);
            state.blobs = Arc::new(TestStore {
                inner: state.blobs.clone(),
                gate: store_gate,
                failing: store_failing,
            });
        })
        .await;
        Self { app, gate, failing }
    }

    async fn fail_deletes_of(&self, id: Uuid) {
        let key = crate::chunks::storage::chunk_key(&self.app, id).await;
        self.failing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key);
    }
}

/// Sends a large `PUT` of `fill` bytes at `path` in its own task.
fn spawn_large_put(app: &TestApp, path: &str, fill: u8) -> tokio::task::JoinHandle<u16> {
    let request = app
        .root()
        .request(Method::PUT, &Actor::file_url(path))
        .body(vec![fill; LARGE_FILE_BYTES]);
    tokio::spawn(async move { request.send().await.unwrap().status().as_u16() })
}

async fn finished<T>(task: tokio::task::JoinHandle<T>) -> T {
    tokio::time::timeout(REQUEST_LIMIT, task)
        .await
        .expect("the request finishes")
        .unwrap()
}

/// The ids of the tenant's pending uploads.
pub(crate) async fn pending(app: &TestApp) -> BTreeSet<Uuid> {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT chunk_id FROM object_uploads")
        .fetch_all(&mut *tx)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

async fn heartbeat_at(app: &TestApp, id: Uuid) -> chrono::DateTime<chrono::Utc> {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT heartbeat_at FROM object_uploads WHERE chunk_id = $1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
}

pub(crate) async fn delete_pass(app: &TestApp) -> DeletePass {
    let tenant = app.tenant_id().await;
    run_delete_pass_for_tenant(&app.state, tenant)
        .await
        .unwrap()
}

/// Seconds from now until the queued chunk's next attempt, on the database clock.
async fn seconds_until_attempt(app: &TestApp, id: Uuid) -> (i32, f64) {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_as(
        "SELECT attempts, extract(epoch FROM next_attempt_at - now())::float8
         FROM object_deletes WHERE chunk_id = $1",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .unwrap()
}

async fn delete_failures(app: &TestApp) -> f64 {
    mindmount_server::telemetry::metrics_handle();
    let text = reqwest::get(app.metrics_url("/metrics"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    text.lines()
        .find_map(|line| line.strip_prefix(&format!("{FAILURES_METRIC} ")))
        .map_or(0.0, |value| value.trim().parse().unwrap())
}

/// The one chunk id of the large file at `path`.
async fn only_chunk(app: &TestApp, path: &str) -> Uuid {
    let ids = chunk_ids(app, path).await;
    assert_eq!(ids.len(), 1, "{ids:?}");
    ids.into_iter().next().unwrap()
}

#[tokio::test]
async fn a_large_put_registers_and_adopts_its_upload() {
    let wrapped = WrappedApp::spawn().await;
    let app = &wrapped.app;
    wrapped.gate.arm();
    let put = spawn_large_put(app, "/a.bin", 1);
    let id = wrapped.gate.reached().await;
    assert_eq!(pending(app).await, BTreeSet::from([id]));
    common::bucket::assert_every_chunk_accounted_for(app).await;

    wrapped.gate.release();
    assert_eq!(finished(put).await, 201);
    assert_eq!(chunk_ids(app, "/a.bin").await, BTreeSet::from([id]));
    assert_eq!(pending(app).await, BTreeSet::new(), "the write adopted it");
    assert_eq!(queued(app).await, BTreeSet::new());
    common::bucket::assert_every_chunk_accounted_for(app).await;
}

#[tokio::test]
async fn a_refused_large_put_queues_its_upload() {
    let app = TestApp::spawn().await;
    let first = app.root().put_text("/x.bin", "one").await;
    let stale = first.headers()["etag"].to_str().unwrap().to_owned();
    assert_eq!(app.root().put_text("/x.bin", "two").await.status(), 200);

    let refused = app
        .root()
        .request(Method::PUT, &Actor::file_url("/x.bin"))
        .header("if-match", stale)
        .body(vec![3; LARGE_FILE_BYTES])
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 412);

    let upload = common::wait_until("the refused upload is queued", async || {
        let queued = queued(&app).await;
        (queued.len() == 1).then_some(queued)
    })
    .await;
    assert_eq!(pending(&app).await, BTreeSet::new());
    assert_eq!(
        common::bucket::object_ids(&app).await,
        upload,
        "not yet deleted"
    );
    assert_eq!(
        app.root().get_file("/x.bin").await.text().await.unwrap(),
        "two"
    );
    common::bucket::assert_every_chunk_accounted_for(&app).await;
}

/// The heartbeat refreshes the rows while the write waits, and ends once the write that
/// adopts its uploads commits.
#[tokio::test]
async fn the_heartbeat_runs_until_the_write_ends() {
    let wrapped = WrappedApp::spawn().await;
    let app = &wrapped.app;
    wrapped.gate.arm();
    let put = spawn_large_put(app, "/a.bin", 1);
    let id = wrapped.gate.reached().await;
    let registered = heartbeat_at(app, id).await;

    let tenant = app.tenant_id().await;
    let beats = tokio::spawn(upload::heartbeat(
        app.state.db.clone(),
        tenant,
        Arc::new(Mutex::new(vec![id])),
        TEST_HEARTBEAT,
    ));
    common::wait_until("the heartbeat moves", async || {
        (heartbeat_at(app, id).await > registered).then_some(())
    })
    .await;
    assert!(!beats.is_finished(), "the write has not ended");
    common::bucket::assert_every_chunk_accounted_for(app).await;

    wrapped.gate.release();
    assert_eq!(finished(put).await, 201);
    tokio::time::timeout(REQUEST_LIMIT, beats)
        .await
        .expect("the heartbeat ends with the write")
        .unwrap();
    assert_eq!(chunk_ids(app, "/a.bin").await, BTreeSet::from([id]));
    common::bucket::assert_every_chunk_accounted_for(app).await;
}

#[tokio::test]
async fn a_write_whose_upload_was_queued_fails_and_stores_nothing() {
    let wrapped = WrappedApp::spawn().await;
    let app = &wrapped.app;
    app.root().seed_text("/a.bin", "old").await;
    let before = app.root().get_file("/a.bin").await.headers()["etag"].clone();
    wrapped.gate.arm();
    let put = spawn_large_put(app, "/a.bin", 1);
    let id = wrapped.gate.reached().await;
    app.owner_sql(
        "WITH moved AS (DELETE FROM object_uploads WHERE tenant_id = $1 RETURNING chunk_id)
         INSERT INTO object_deletes (tenant_id, chunk_id, next_attempt_at)
         SELECT $1, chunk_id, now() + interval '1 hour' FROM moved",
    )
    .await;

    wrapped.gate.release();
    assert_eq!(finished(put).await, 503);
    let read = app.root().get_file("/a.bin").await;
    assert_eq!(read.headers()["etag"], before, "the file is unchanged");
    assert_eq!(read.text().await.unwrap(), "old");
    assert!(
        !common::stored_content(app, "/a.bin")
            .await
            .in_object_storage
    );
    common::wait_until("the upload is queued", async || {
        (queued(app).await == BTreeSet::from([id])).then_some(())
    })
    .await;
    assert_eq!(pending(app).await, BTreeSet::new());
    common::bucket::assert_every_chunk_accounted_for(app).await;
}

#[tokio::test]
async fn a_stale_upload_is_queued_by_the_worker() {
    let wrapped = WrappedApp::spawn().await;
    let app = &wrapped.app;
    wrapped.gate.arm();
    let put = spawn_large_put(app, "/a.bin", 1);
    let id = wrapped.gate.reached().await;

    assert_eq!(delete_pass(app).await.stale_uploads, 0, "still fresh");
    common::clock::age(app, PAST_STALE_MINUTES).await;
    let pass = delete_pass(app).await;
    assert_eq!((pass.stale_uploads, pass.deleted), (1, 0), "{pass:?}");
    assert_eq!(pending(app).await, BTreeSet::new());
    assert_eq!(queued(app).await, BTreeSet::from([id]));

    wrapped.gate.release();
    assert_eq!(finished(put).await, 503, "its write cannot adopt it now");
    assert_eq!(app.root().get_file("/a.bin").await.status(), 404);
    common::bucket::assert_every_chunk_accounted_for(app).await;
}

#[tokio::test]
async fn the_worker_waits_for_the_grace_then_deletes() {
    let app = TestApp::spawn().await;
    put_large(&app, "/a.bin", 1).await;
    let id = only_chunk(&app, "/a.bin").await;
    assert!(app.root().delete_file("/a.bin").await.status().is_success());
    assert_eq!(queued(&app).await, BTreeSet::from([id]));

    assert_eq!(delete_pass(&app).await.deleted, 0, "within the grace");
    assert!(common::bucket::object_ids(&app).await.contains(&id));
    common::bucket::assert_every_chunk_accounted_for(&app).await;

    common::clock::age(&app, PAST_THE_GRACE_MINUTES).await;
    let pass = delete_pass(&app).await;
    assert_eq!((pass.deleted, pass.failed), (1, 0), "{pass:?}");
    assert_eq!(common::bucket::objects(&app).await, BTreeSet::new());
    assert_eq!(queued(&app).await, BTreeSet::new());
    common::bucket::assert_every_chunk_accounted_for(&app).await;
}

#[tokio::test]
async fn a_missing_object_counts_as_deleted() {
    let app = TestApp::spawn().await;
    put_large(&app, "/a.bin", 1).await;
    let id = only_chunk(&app, "/a.bin").await;
    assert!(app.root().delete_file("/a.bin").await.status().is_success());
    let tenant = app.tenant_id().await;
    let key = ChunkKey::new(&app.state.config.blobs.prefix, tenant, id);
    let deleted = app.state.blobs.delete_many(&[key]).await;
    assert!(deleted.iter().all(|(_, result)| result.is_ok()));

    common::clock::age(&app, PAST_THE_GRACE_MINUTES).await;
    let pass = delete_pass(&app).await;
    assert_eq!((pass.deleted, pass.failed), (1, 0), "{pass:?}");
    assert_eq!(queued(&app).await, BTreeSet::new());
    common::bucket::assert_every_chunk_accounted_for(&app).await;
}

#[tokio::test]
async fn a_failed_delete_backs_off_and_counts() {
    let wrapped = WrappedApp::spawn().await;
    let app = &wrapped.app;
    put_large(app, "/a.bin", 1).await;
    put_large(app, "/b.bin", 2).await;
    let failing = only_chunk(app, "/a.bin").await;
    let deletable = only_chunk(app, "/b.bin").await;
    wrapped.fail_deletes_of(failing).await;
    assert!(app.root().delete_file("/a.bin").await.status().is_success());
    assert!(app.root().delete_file("/b.bin").await.status().is_success());
    common::clock::age(app, PAST_THE_GRACE_MINUTES).await;

    let failures_before = delete_failures(app).await;
    let pass = delete_pass(app).await;
    assert_eq!((pass.deleted, pass.failed), (1, 1), "{pass:?}");
    assert_eq!(queued(app).await, BTreeSet::from([failing]));
    let objects = common::bucket::object_ids(app).await;
    assert!(
        objects.contains(&failing) && !objects.contains(&deletable),
        "{objects:?}"
    );
    let (attempts, wait) = seconds_until_attempt(app, failing).await;
    assert_eq!(attempts, 1);
    assert!((50.0..=70.0).contains(&wait), "next attempt in {wait} s");
    assert!(delete_failures(app).await >= failures_before + 1.0);
    common::bucket::assert_every_chunk_accounted_for(app).await;
}

#[tokio::test]
async fn a_claimed_batch_is_not_claimed_twice() {
    let app = TestApp::spawn().await;
    put_large(&app, "/a.bin", 1).await;
    put_large(&app, "/b.bin", 2).await;
    let ids = BTreeSet::from([
        only_chunk(&app, "/a.bin").await,
        only_chunk(&app, "/b.bin").await,
    ]);
    assert!(app.root().delete_file("/a.bin").await.status().is_success());
    assert!(app.root().delete_file("/b.bin").await.status().is_success());
    common::clock::age(&app, PAST_THE_GRACE_MINUTES).await;

    let tenant = app.tenant_id().await;
    let claimed: BTreeSet<Uuid> = object_queue::claim_due_deletes(&app.state.db, tenant)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.id)
        .collect();
    assert_eq!(claimed, ids);
    let again = object_queue::claim_due_deletes(&app.state.db, tenant)
        .await
        .unwrap();
    assert!(again.is_empty(), "{again:?}");
    for id in &ids {
        let (attempts, wait) = seconds_until_attempt(&app, *id).await;
        assert_eq!(attempts, 0, "a claim is not an attempt");
        let lease = DELETE_CLAIM_LEASE.as_secs_f64();
        assert!(
            (lease - 10.0..=lease).contains(&wait),
            "leased for {wait} s"
        );
    }
    assert_eq!(delete_pass(&app).await.deleted, 0, "the lease holds them");
    common::bucket::assert_every_chunk_accounted_for(&app).await;
}

/// An inline body registers no upload, so its refusal queues nothing.
#[tokio::test]
async fn an_inline_put_registers_nothing() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "small").await;
    let refused = app
        .root()
        .request(Method::PUT, &Actor::file_url("/a.md"))
        .header("if-none-match", "*")
        .body("other")
        .send()
        .await
        .unwrap();
    common::assert_refused(refused, 412, ErrorCode::VersionConflict).await;
    assert_eq!(pending(&app).await, BTreeSet::new());
    assert_eq!(queued(&app).await, BTreeSet::new());
    common::bucket::assert_every_chunk_accounted_for(&app).await;
}

/// The worker queued and deleted a slow upload before its `PUT` completed, so the `PUT`
/// creates the object after its queue row is gone. The write cannot adopt it and queues it
/// again: no object is left that nothing accounts for.
#[tokio::test]
async fn an_upload_finished_after_its_delete_is_queued_again() {
    let wrapped = WrappedApp::spawn().await;
    let app = &wrapped.app;
    wrapped.gate.arm();
    let put = spawn_large_put(app, "/a.bin", 1);
    let id = wrapped.gate.reached().await;
    app.owner_sql("DELETE FROM object_uploads WHERE tenant_id = $1")
        .await;

    wrapped.gate.release();
    assert_eq!(finished(put).await, 503);
    common::wait_until("the upload is queued again", async || {
        (queued(app).await == BTreeSet::from([id])).then_some(())
    })
    .await;
    assert!(common::bucket::object_ids(app).await.contains(&id));
    common::bucket::assert_every_chunk_accounted_for(app).await;
}
