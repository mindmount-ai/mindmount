//! Pending uploads and the delete queue (spec "Content storage without history"): every
//! upload is registered before its first byte, adopted by the write that stores it, and
//! otherwise queued; the delete worker empties the queue after the grace.
//!
//! "spec" names `docs/specs/2026-11-13-file-history.md`; "spec N" is its design section N.

use crate::blobs::{object_key, put_large, queued};
use crate::common;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use common::{Actor, TestApp};
use mindmount_proto::error::ErrorCode;
use mindmount_server::app::AppState;
use mindmount_server::blobs::{
    BlobError, BlobKey, BlobMeta, BlobStore, BlobUpload, ByteRange, ByteStream, ComposedUpload,
};
use mindmount_server::store::object_queue::{
    self, DELETE_CLAIM_LEASE, DeletePass, run_delete_pass_for_tenant,
};
use reqwest::Method;
use tokio::sync::Semaphore;

/// One byte over the default inline limit, so the body always goes to S3.
const LARGE_FILE_BYTES: usize = mindmount_proto::DEFAULT_INLINE_MAX_BYTES + 1;
/// How long a test waits for a request it expects to finish.
const REQUEST_LIMIT: Duration = Duration::from_secs(20);
/// A heartbeat fast enough for a test to see it.
const TEST_HEARTBEAT: Duration = Duration::from_millis(100);
/// Ages past `OBJECT_DELETE_GRACE` (60 minutes).
const PAST_THE_GRACE_MINUTES: i64 = 61;
/// Ages past `UPLOAD_STALE_AFTER` (15 minutes).
const PAST_STALE_MINUTES: i64 = 16;
const FAILURES_METRIC: &str = "mindmount_object_delete_failures_total";

/// Holds an armed upload at `finish` until the test releases it.
pub(crate) struct Gate {
    armed: AtomicBool,
    reached: Semaphore,
    release: Semaphore,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            armed: AtomicBool::new(false),
            reached: Semaphore::new(0),
            release: Semaphore::new(0),
        }
    }
}

impl Gate {
    /// From now on, every upload waits at `finish`.
    pub(crate) fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    /// Waits until an upload waits at `finish`.
    pub(crate) async fn reached(&self) {
        tokio::time::timeout(REQUEST_LIMIT, self.reached.acquire())
            .await
            .expect("an upload reaches finish")
            .unwrap()
            .forget();
    }

    /// Lets one waiting upload finish.
    pub(crate) fn release(&self) {
        self.release.add_permits(1);
    }
}

/// The server's blob store, with uploads that a `Gate` can hold and deletes that fail for
/// the keys in `failing`.
pub(crate) struct TestStore {
    inner: Arc<dyn BlobStore>,
    gate: Arc<Gate>,
    failing: Arc<Mutex<BTreeSet<String>>>,
}

struct GatedUpload {
    inner: Box<dyn BlobUpload>,
    gate: Arc<Gate>,
}

#[async_trait]
impl BlobUpload for GatedUpload {
    async fn write(&mut self, chunk: Bytes) -> Result<(), BlobError> {
        self.inner.write(chunk).await
    }

    async fn finish(self: Box<Self>) -> Result<(), BlobError> {
        if self.gate.armed.load(Ordering::SeqCst) {
            self.gate.reached.add_permits(1);
            self.gate.release.acquire().await.unwrap().forget();
        }
        self.inner.finish().await
    }

    async fn abort(self: Box<Self>) -> Result<(), BlobError> {
        self.inner.abort().await
    }
}

fn injected_failure() -> BlobError {
    BlobError::Storage(object_store::Error::Generic {
        store: "test",
        source: "an injected delete failure".into(),
    })
}

#[async_trait]
impl BlobStore for TestStore {
    async fn start_upload(&self, key: &BlobKey) -> Result<Box<dyn BlobUpload>, BlobError> {
        Ok(Box::new(GatedUpload {
            inner: self.inner.start_upload(key).await?,
            gate: self.gate.clone(),
        }))
    }
    async fn compose_upload(&self, key: &BlobKey) -> Result<Box<dyn ComposedUpload>, BlobError> {
        self.inner.compose_upload(key).await
    }
    async fn get(&self, key: &BlobKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError> {
        self.inner.get(key, range).await
    }
    async fn head(&self, key: &BlobKey) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(key).await
    }
    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
        self.inner.delete(key).await
    }
    async fn delete_many(&self, keys: &[BlobKey]) -> Vec<(BlobKey, Result<(), BlobError>)> {
        let failing = self
            .failing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let (fail, pass): (Vec<BlobKey>, Vec<BlobKey>) = keys
            .iter()
            .cloned()
            .partition(|key| failing.contains(key.as_str()));
        let mut results = self.inner.delete_many(&pass).await;
        results.extend(fail.into_iter().map(|key| (key, Err(injected_failure()))));
        results
    }
    async fn presign_get(&self, key: &BlobKey, ttl: Duration) -> Result<String, BlobError> {
        self.inner.presign_get(key, ttl).await
    }
}

/// An app whose blob store is a `TestStore`, with the handles a test drives it by.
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
            state.blobs = Arc::new(TestStore {
                inner: state.blobs.clone(),
                gate: store_gate,
                failing: store_failing,
            });
        })
        .await;
        Self { app, gate, failing }
    }

    fn fail_deletes_of(&self, key: &str) {
        self.failing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.to_owned());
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

/// The keys of the tenant's pending uploads.
pub(crate) async fn pending(app: &TestApp) -> BTreeSet<String> {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT object_key FROM object_uploads")
        .fetch_all(&mut *tx)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

/// The one pending upload of the tenant.
async fn only_pending(app: &TestApp) -> String {
    let keys = pending(app).await;
    assert_eq!(keys.len(), 1, "{keys:?}");
    keys.into_iter().next().unwrap()
}

async fn heartbeat_at(app: &TestApp, key: &str) -> chrono::DateTime<chrono::Utc> {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT heartbeat_at FROM object_uploads WHERE object_key = $1")
        .bind(key)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
}

async fn delete_pass(app: &TestApp) -> DeletePass {
    let tenant = app.tenant_id().await;
    run_delete_pass_for_tenant(&app.state, tenant)
        .await
        .unwrap()
}

/// Seconds from now until the queued key's next attempt, on the database clock.
async fn seconds_until_attempt(app: &TestApp, key: &str) -> (i32, f64) {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_as(
        "SELECT attempts, extract(epoch FROM next_attempt_at - now())::float8
         FROM object_deletes WHERE object_key = $1",
    )
    .bind(key)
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

fn set_of(keys: &[&String]) -> BTreeSet<String> {
    keys.iter().map(|key| (*key).clone()).collect()
}

#[tokio::test]
async fn a_large_put_registers_and_adopts_its_upload() {
    let wrapped = WrappedApp::spawn().await;
    let app = &wrapped.app;
    wrapped.gate.arm();
    let put = spawn_large_put(app, "/a.bin", 1);
    wrapped.gate.reached().await;
    let key = only_pending(app).await;
    common::bucket::assert_every_object_has_one_owner(app).await;

    wrapped.gate.release();
    assert_eq!(finished(put).await, 201);
    assert_eq!(object_key(app, "/a.bin").await, key);
    assert_eq!(pending(app).await, BTreeSet::new(), "the write adopted it");
    assert_eq!(queued(app).await, BTreeSet::new());
    common::bucket::assert_every_object_has_one_owner(app).await;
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
        common::bucket::objects(&app).await,
        upload,
        "not yet deleted"
    );
    assert_eq!(
        app.root().get_file("/x.bin").await.text().await.unwrap(),
        "two"
    );
    common::bucket::assert_every_object_has_one_owner(&app).await;
}

/// The heartbeat refreshes the row while the write waits, and ends once the write that
/// adopts its upload commits.
#[tokio::test]
async fn the_heartbeat_runs_until_the_write_ends() {
    let wrapped = WrappedApp::spawn().await;
    let app = &wrapped.app;
    wrapped.gate.arm();
    let put = spawn_large_put(app, "/a.bin", 1);
    wrapped.gate.reached().await;
    let key = only_pending(app).await;
    let registered = heartbeat_at(app, &key).await;

    let tenant = app.tenant_id().await;
    let beats = tokio::spawn(object_queue::heartbeat(
        app.state.db.clone(),
        tenant,
        BlobKey::from_stored(key.clone()),
        TEST_HEARTBEAT,
    ));
    common::wait_until("the heartbeat moves", async || {
        (heartbeat_at(app, &key).await > registered).then_some(())
    })
    .await;
    assert!(!beats.is_finished(), "the write has not ended");
    common::bucket::assert_every_object_has_one_owner(app).await;

    wrapped.gate.release();
    assert_eq!(finished(put).await, 201);
    tokio::time::timeout(REQUEST_LIMIT, beats)
        .await
        .expect("the heartbeat ends with the write")
        .unwrap();
    assert_eq!(object_key(app, "/a.bin").await, key);
    common::bucket::assert_every_object_has_one_owner(app).await;
}

#[tokio::test]
async fn a_write_whose_upload_was_queued_fails_and_stores_nothing() {
    let wrapped = WrappedApp::spawn().await;
    let app = &wrapped.app;
    app.root().seed_text("/a.bin", "old").await;
    let before = app.root().get_file("/a.bin").await.headers()["etag"].clone();
    wrapped.gate.arm();
    let put = spawn_large_put(app, "/a.bin", 1);
    wrapped.gate.reached().await;
    let key = only_pending(app).await;
    app.owner_sql(
        "WITH moved AS (DELETE FROM object_uploads WHERE tenant_id = $1 RETURNING object_key)
         INSERT INTO object_deletes (tenant_id, object_key, next_attempt_at)
         SELECT $1, object_key, now() + interval '1 hour' FROM moved",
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
    assert_eq!(queued(app).await, set_of(&[&key]));
    assert_eq!(pending(app).await, BTreeSet::new());
    common::bucket::assert_every_object_has_one_owner(app).await;
}

#[tokio::test]
async fn a_stale_upload_is_queued_by_the_worker() {
    let wrapped = WrappedApp::spawn().await;
    let app = &wrapped.app;
    wrapped.gate.arm();
    let put = spawn_large_put(app, "/a.bin", 1);
    wrapped.gate.reached().await;
    let key = only_pending(app).await;

    assert_eq!(delete_pass(app).await.stale_uploads, 0, "still fresh");
    common::clock::age(app, PAST_STALE_MINUTES).await;
    let pass = delete_pass(app).await;
    assert_eq!((pass.stale_uploads, pass.deleted), (1, 0), "{pass:?}");
    assert_eq!(pending(app).await, BTreeSet::new());
    assert_eq!(queued(app).await, set_of(&[&key]));

    wrapped.gate.release();
    assert_eq!(finished(put).await, 503, "its write cannot adopt it now");
    assert_eq!(app.root().get_file("/a.bin").await.status(), 404);
    common::bucket::assert_every_object_has_one_owner(app).await;
}

#[tokio::test]
async fn the_worker_waits_for_the_grace_then_deletes() {
    let app = TestApp::spawn().await;
    put_large(&app, "/a.bin", 1).await;
    let key = object_key(&app, "/a.bin").await;
    assert!(app.root().delete_file("/a.bin").await.status().is_success());
    assert_eq!(queued(&app).await, set_of(&[&key]));

    assert_eq!(delete_pass(&app).await.deleted, 0, "within the grace");
    assert!(common::bucket::objects(&app).await.contains(&key));
    common::bucket::assert_every_object_has_one_owner(&app).await;

    common::clock::age(&app, PAST_THE_GRACE_MINUTES).await;
    let pass = delete_pass(&app).await;
    assert_eq!((pass.deleted, pass.failed), (1, 0), "{pass:?}");
    assert_eq!(common::bucket::objects(&app).await, BTreeSet::new());
    assert_eq!(queued(&app).await, BTreeSet::new());
    common::bucket::assert_every_object_has_one_owner(&app).await;
}

#[tokio::test]
async fn a_missing_object_counts_as_deleted() {
    let app = TestApp::spawn().await;
    put_large(&app, "/a.bin", 1).await;
    let key = object_key(&app, "/a.bin").await;
    assert!(app.root().delete_file("/a.bin").await.status().is_success());
    app.state
        .blobs
        .delete(&BlobKey::from_stored(key.clone()))
        .await
        .unwrap();

    common::clock::age(&app, PAST_THE_GRACE_MINUTES).await;
    let pass = delete_pass(&app).await;
    assert_eq!((pass.deleted, pass.failed), (1, 0), "{pass:?}");
    assert_eq!(queued(&app).await, BTreeSet::new());
    common::bucket::assert_every_object_has_one_owner(&app).await;
}

#[tokio::test]
async fn a_failed_delete_backs_off_and_counts() {
    let wrapped = WrappedApp::spawn().await;
    let app = &wrapped.app;
    put_large(app, "/a.bin", 1).await;
    put_large(app, "/b.bin", 2).await;
    let failing = object_key(app, "/a.bin").await;
    let deletable = object_key(app, "/b.bin").await;
    wrapped.fail_deletes_of(&failing);
    assert!(app.root().delete_file("/a.bin").await.status().is_success());
    assert!(app.root().delete_file("/b.bin").await.status().is_success());
    common::clock::age(app, PAST_THE_GRACE_MINUTES).await;

    let failures_before = delete_failures(app).await;
    let pass = delete_pass(app).await;
    assert_eq!((pass.deleted, pass.failed), (1, 1), "{pass:?}");
    assert_eq!(queued(app).await, set_of(&[&failing]));
    let objects = common::bucket::objects(app).await;
    assert!(
        objects.contains(&failing) && !objects.contains(&deletable),
        "{objects:?}"
    );
    let (attempts, wait) = seconds_until_attempt(app, &failing).await;
    assert_eq!(attempts, 1);
    assert!((50.0..=70.0).contains(&wait), "next attempt in {wait} s");
    assert_eq!(delete_failures(app).await, failures_before + 1.0);
    common::bucket::assert_every_object_has_one_owner(app).await;
}

#[tokio::test]
async fn a_claimed_batch_is_not_claimed_twice() {
    let app = TestApp::spawn().await;
    put_large(&app, "/a.bin", 1).await;
    put_large(&app, "/b.bin", 2).await;
    let keys = set_of(&[
        &object_key(&app, "/a.bin").await,
        &object_key(&app, "/b.bin").await,
    ]);
    assert!(app.root().delete_file("/a.bin").await.status().is_success());
    assert!(app.root().delete_file("/b.bin").await.status().is_success());
    common::clock::age(&app, PAST_THE_GRACE_MINUTES).await;

    let tenant = app.tenant_id().await;
    let claimed: BTreeSet<String> = object_queue::claim_due_deletes(&app.state.db, tenant)
        .await
        .unwrap()
        .into_iter()
        .map(|key| key.as_str().to_owned())
        .collect();
    assert_eq!(claimed, keys);
    let again = object_queue::claim_due_deletes(&app.state.db, tenant)
        .await
        .unwrap();
    assert!(again.is_empty(), "{again:?}");
    for key in &keys {
        let (attempts, wait) = seconds_until_attempt(&app, key).await;
        assert_eq!(attempts, 0, "a claim is not an attempt");
        let lease = DELETE_CLAIM_LEASE.as_secs_f64();
        assert!(
            (lease - 10.0..=lease).contains(&wait),
            "leased for {wait} s"
        );
    }
    assert_eq!(delete_pass(&app).await.deleted, 0, "the lease holds them");
    common::bucket::assert_every_object_has_one_owner(&app).await;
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
    common::bucket::assert_every_object_has_one_owner(&app).await;
}

/// The worker queued and deleted a slow upload before its `finish` completed, so `finish`
/// creates the object after its queue row is gone. The write cannot adopt it and queues it
/// again: no object is left without an owner row.
#[tokio::test]
async fn an_upload_finished_after_its_delete_is_queued_again() {
    let wrapped = WrappedApp::spawn().await;
    let app = &wrapped.app;
    wrapped.gate.arm();
    let put = spawn_large_put(app, "/a.bin", 1);
    wrapped.gate.reached().await;
    let key = only_pending(app).await;
    app.owner_sql("DELETE FROM object_uploads WHERE tenant_id = $1")
        .await;

    wrapped.gate.release();
    assert_eq!(finished(put).await, 503);
    common::wait_until("the upload is queued again", async || {
        (queued(app).await == set_of(&[&key])).then_some(())
    })
    .await;
    assert!(common::bucket::objects(app).await.contains(&key));
    common::bucket::assert_every_object_has_one_owner(app).await;
}
