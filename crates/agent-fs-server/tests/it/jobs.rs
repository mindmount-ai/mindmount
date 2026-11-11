use crate::common;

use agent_fs_proto::wire::IDEMPOTENCY_KEY_HEADER;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use agent_fs_proto::api::TenantSettings;
use agent_fs_server::blobs::{
    BlobError, BlobKey, BlobKeyStream, BlobMeta, BlobStore, BlobUpload, ByteRange, ByteStream,
};
use agent_fs_server::db::Db;
use agent_fs_server::error::{AppError, AppResult};
use agent_fs_server::jobs::{
    PassOutcome, lead_pass, prune_idempotency_keys, prune_snapshots, release_lead, run_once,
    sweep_orphan_objects, sweep_unreferenced_blobs, try_lead,
};
use agent_fs_server::store::blob_rows::claim_blob;
use agent_fs_server::store::history::touch_snapshot_blob;
use agent_fs_server::store::ids::Sha256;
use async_trait::async_trait;
use bytes::Bytes;
use common::{Actor, TestApp, count};
use futures::{StreamExt, stream};
use reqwest::Method;
use sqlx::Postgres;
use sqlx::pool::PoolConnection;
use tracing::Instrument;

const BLOB_SIZE: usize = 300_000;

async fn put_blob(app: &TestApp, path: &str, fill: u8) {
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url(path))
        .body(vec![fill; BLOB_SIZE])
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
}

async fn blob_keys(app: &TestApp) -> Vec<String> {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT object_key FROM blobs")
        .fetch_all(&mut *tx)
        .await
        .unwrap()
}

async fn object_exists(app: &TestApp, key: &str) -> bool {
    app.state
        .blobs
        .head(&BlobKey::from_stored(key.to_owned()))
        .await
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn unreferenced_blobs_are_swept_rows_first_then_objects() {
    let app = TestApp::spawn().await;
    put_blob(&app, "/keep.bin", 1).await;
    put_blob(&app, "/drop.bin", 2).await;
    let before = blob_keys(&app).await;
    app.root().delete_file("/drop.bin").await;

    let tenant = app.tenant_id().await;
    assert_eq!(
        sweep_unreferenced_blobs(&app.state, tenant, Duration::ZERO)
            .await
            .unwrap(),
        1
    );
    let after = blob_keys(&app).await;
    assert_eq!(after.len(), 1);
    let dropped = before.iter().find(|k| !after.contains(k)).unwrap();
    assert!(!object_exists(&app, dropped).await);
    assert_eq!(app.root().get_file("/keep.bin").await.status(), 200);
}

#[tokio::test]
async fn blobs_inside_the_grace_period_are_kept() {
    let app = TestApp::spawn().await;
    put_blob(&app, "/drop.bin", 7).await;
    app.root().delete_file("/drop.bin").await;
    let tenant = app.tenant_id().await;
    let grace = app.state.config.jobs.unreferenced_grace;

    assert_eq!(
        sweep_unreferenced_blobs(&app.state, tenant, grace)
            .await
            .unwrap(),
        0
    );
    assert_eq!(count(&app, "SELECT count(*) FROM blobs").await, 1);
}

#[tokio::test]
async fn a_blob_being_reclaimed_by_a_writer_is_skipped() {
    let app = TestApp::spawn().await;
    put_blob(&app, "/f.bin", 3).await;
    let tenant = app.tenant_id().await;
    let (sha, key): (Sha256, String) = {
        let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
        sqlx::query_as("SELECT sha256, object_key FROM blobs")
            .fetch_one(&mut *tx)
            .await
            .unwrap()
    };
    app.root().delete_file("/f.bin").await;

    let mut writer = app.state.db.tenant_tx(tenant).await.unwrap();
    claim_blob(
        &mut writer,
        tenant,
        &sha,
        &BlobKey::from_stored("unused".into()),
        i64::try_from(BLOB_SIZE).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        sweep_unreferenced_blobs(&app.state, tenant, Duration::ZERO)
            .await
            .unwrap(),
        0,
        "locked row skipped"
    );
    writer.commit().await.unwrap();
    assert!(object_exists(&app, &key).await);
    assert_eq!(count(&app, "SELECT count(*) FROM blobs").await, 1);
}

#[tokio::test]
async fn orphan_objects_without_rows_are_deleted() {
    let app = TestApp::spawn().await;
    put_blob(&app, "/kept.bin", 4).await;
    let tenant = app.tenant_id().await;
    let orphan = BlobKey::for_new_blob(&app.state.config.blobs.prefix, tenant);
    let mut upload = app.state.blobs.start_upload(&orphan).await.unwrap();
    upload.write(Bytes::from_static(b"orphan")).await.unwrap();
    upload.finish().await.unwrap();

    assert_eq!(
        sweep_orphan_objects(&app.state, tenant, Duration::ZERO)
            .await
            .unwrap(),
        1
    );
    assert!(app.state.blobs.head(&orphan).await.unwrap().is_none());
    assert_eq!(app.root().get_file("/kept.bin").await.status(), 200);
}

#[tokio::test]
async fn retention_keeps_the_last_n_snapshots() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    let settings = TenantSettings {
        inline_text_max_bytes: None,
        snapshot_retention_days: Some(0),
        snapshot_keep_last: Some(2),
    };
    app.root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&settings)
        .send()
        .await
        .unwrap();
    for i in 0..5 {
        app.root().seed_text("/kept/a.md", &format!("v{i}")).await;
    }
    let changes_before = count(&app, "SELECT count(*) FROM changes").await;
    let tenant = app.tenant_id().await;

    assert_eq!(prune_snapshots(&app.state, tenant).await.unwrap(), 3);
    assert_eq!(count(&app, "SELECT count(*) FROM snapshots").await, 2);
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes").await,
        changes_before,
        "the change log is never pruned"
    );
}

#[tokio::test]
async fn retention_keeps_recent_snapshots_beyond_the_last_n() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    let settings = TenantSettings {
        inline_text_max_bytes: None,
        snapshot_retention_days: Some(1),
        snapshot_keep_last: Some(1),
    };
    app.root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&settings)
        .send()
        .await
        .unwrap();
    for i in 0..3 {
        app.root().seed_text("/kept/a.md", &format!("v{i}")).await;
    }
    let tenant = app.tenant_id().await;
    assert_eq!(prune_snapshots(&app.state, tenant).await.unwrap(), 0);

    app.owner_sql(
        "UPDATE snapshots SET created_at = now() - interval '2 days' WHERE tenant_id = $1",
    )
    .await;
    assert_eq!(prune_snapshots(&app.state, tenant).await.unwrap(), 2);
}

/// Restore's window: its first transaction touched the snapshot's blob, then retention
/// pruned the snapshot before `commit_write` ran. The sweep must keep the blob.
#[tokio::test]
async fn a_blob_touched_by_restore_survives_pruning_and_the_sweep() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    put_blob(&app, "/kept/r.bin", 5).await;
    put_blob(&app, "/kept/r.bin", 6).await;
    let tenant = app.tenant_id().await;
    let (sha, key): (Sha256, String) = {
        let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
        sqlx::query_as(
            "SELECT b.sha256, b.object_key FROM blobs b
             WHERE NOT EXISTS (SELECT 1 FROM nodes n
                               WHERE n.tenant_id = b.tenant_id AND n.blob_sha256 = b.sha256)",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap()
    };
    let age_blobs =
        "UPDATE blobs SET last_used_at = now() - interval '2 hours' WHERE tenant_id = $1";
    let grace = app.state.config.jobs.unreferenced_grace;

    app.owner_sql(age_blobs).await;
    let mut restoring = app.state.db.tenant_tx(tenant).await.unwrap();
    touch_snapshot_blob(&mut restoring, tenant, &sha)
        .await
        .unwrap();
    restoring.commit().await.unwrap();
    app.owner_sql("DELETE FROM snapshots WHERE tenant_id = $1")
        .await;
    assert_eq!(
        sweep_unreferenced_blobs(&app.state, tenant, grace)
            .await
            .unwrap(),
        0
    );
    assert!(object_exists(&app, &key).await);

    app.owner_sql(age_blobs).await;
    assert_eq!(
        sweep_unreferenced_blobs(&app.state, tenant, grace)
            .await
            .unwrap(),
        1,
        "control: an untouched blob is swept"
    );
    assert!(!object_exists(&app, &key).await);
}

/// The leader lock key is global to the database, so tests that take it run one at a time.
static LEADER_LOCK_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The leader lock, taken through `other_instance`, once it is free. A separate pool stands
/// for another instance: a pooled connection that still held the session lock would get it
/// again (session advisory locks are reentrant). A closed connection's lock is released when
/// its backend exits, which can trail the close by a moment.
async fn wait_to_lead(other_instance: &Db) -> PoolConnection<Postgres> {
    common::wait_until("the leader lock to be released", async || {
        try_lead(other_instance).await.unwrap()
    })
    .await
}

fn panicking_pass() -> AppResult<()> {
    panic!("a background pass panicked")
}

/// A pass that panics or fails ends that pass only: `lead_pass` returns, and the leader
/// connection is closed rather than returned to the pool still holding the session lock.
#[tokio::test]
async fn a_failed_or_panicking_pass_gives_up_the_lead() {
    let _serial = LEADER_LOCK_TESTS.lock().await;
    let app = TestApp::spawn().await;
    let other_instance = Db::connect(&common::env().app_db_url, 1).await.unwrap();
    let panicked = lead_pass(&app.state.db, async { panicking_pass() }).await;
    assert_eq!(panicked, PassOutcome::Failed);
    release_lead(wait_to_lead(&other_instance).await)
        .await
        .unwrap();

    let failed = lead_pass(&app.state.db, async {
        Err(AppError::internal("a background pass failed"))
    })
    .await;
    assert_eq!(failed, PassOutcome::Failed);
    release_lead(wait_to_lead(&other_instance).await)
        .await
        .unwrap();

    let completed = lead_pass(&app.state.db, async { Ok(()) }).await;
    assert_eq!(completed, PassOutcome::Completed);
    release_lead(wait_to_lead(&other_instance).await)
        .await
        .unwrap();
}

/// Fails `delete` for one key and passes everything else to the real store.
struct FailingDelete {
    inner: Arc<dyn BlobStore>,
    failing: BlobKey,
}

#[async_trait]
impl BlobStore for FailingDelete {
    async fn start_upload(&self, key: &BlobKey) -> Result<Box<dyn BlobUpload>, BlobError> {
        self.inner.start_upload(key).await
    }
    async fn get(&self, key: &BlobKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError> {
        self.inner.get(key, range).await
    }
    async fn head(&self, key: &BlobKey) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(key).await
    }
    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
        if *key == self.failing {
            return Err(BlobError::Storage(object_store::Error::Generic {
                store: "test",
                source: "injected delete failure".into(),
            }));
        }
        self.inner.delete(key).await
    }
    async fn delete_many(&self, keys: &[BlobKey]) -> Result<Vec<Result<(), BlobError>>, BlobError> {
        self.inner.delete_many(keys).await
    }
    async fn copy(&self, from: &BlobKey, to: &BlobKey) -> Result<(), BlobError> {
        self.inner.copy(from, to).await
    }
    async fn presign_get(&self, key: &BlobKey, ttl: Duration) -> Result<String, BlobError> {
        self.inner.presign_get(key, ttl).await
    }
    fn list_older_than(&self, prefix: &str, older_than: SystemTime) -> BlobKeyStream {
        self.inner.list_older_than(prefix, older_than)
    }
}

/// Lists `first`, then fails, and passes everything else to the real store.
struct ListingFailsAfter {
    inner: Arc<dyn BlobStore>,
    first: BlobKey,
}

#[async_trait]
impl BlobStore for ListingFailsAfter {
    async fn start_upload(&self, key: &BlobKey) -> Result<Box<dyn BlobUpload>, BlobError> {
        self.inner.start_upload(key).await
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
    async fn delete_many(&self, keys: &[BlobKey]) -> Result<Vec<Result<(), BlobError>>, BlobError> {
        self.inner.delete_many(keys).await
    }
    async fn copy(&self, from: &BlobKey, to: &BlobKey) -> Result<(), BlobError> {
        self.inner.copy(from, to).await
    }
    async fn presign_get(&self, key: &BlobKey, ttl: Duration) -> Result<String, BlobError> {
        self.inner.presign_get(key, ttl).await
    }
    fn list_older_than(&self, _prefix: &str, _older_than: SystemTime) -> BlobKeyStream {
        stream::iter([
            Ok(self.first.clone()),
            Err(BlobError::Storage(object_store::Error::Generic {
                store: "test",
                source: "injected listing failure".into(),
            })),
        ])
        .boxed()
    }
}

async fn upload_orphan(app: &TestApp) -> BlobKey {
    let tenant = app.tenant_id().await;
    let orphan = BlobKey::for_new_blob(&app.state.config.blobs.prefix, tenant);
    let mut upload = app.state.blobs.start_upload(&orphan).await.unwrap();
    upload.write(Bytes::from_static(b"orphan")).await.unwrap();
    upload.finish().await.unwrap();
    orphan
}

#[tokio::test]
async fn a_failed_orphan_delete_does_not_stop_the_sweep() {
    let app = TestApp::spawn().await;
    put_blob(&app, "/kept.bin", 4).await;
    let stuck = upload_orphan(&app).await;
    let other = upload_orphan(&app).await;
    let mut state = app.state.clone();
    state.blobs = Arc::new(FailingDelete {
        inner: app.state.blobs.clone(),
        failing: stuck.clone(),
    });

    let tenant = app.tenant_id().await;
    let deleted = sweep_orphan_objects(&state, tenant, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(deleted, 1);
    assert!(app.state.blobs.head(&other).await.unwrap().is_none());
    assert!(app.state.blobs.head(&stuck).await.unwrap().is_some());
}

/// The listing fails after its first key: what arrived is still checked and swept, and
/// the error is returned for the next pass to retry.
#[tokio::test]
async fn an_orphan_listing_that_fails_midway_still_sweeps_what_arrived() {
    let app = TestApp::spawn().await;
    let orphan = upload_orphan(&app).await;
    let mut state = app.state.clone();
    state.blobs = Arc::new(ListingFailsAfter {
        inner: app.state.blobs.clone(),
        first: orphan.clone(),
    });
    let tenant = app.tenant_id().await;
    assert!(
        sweep_orphan_objects(&state, tenant, Duration::ZERO)
            .await
            .is_err()
    );
    assert!(
        app.state.blobs.head(&orphan).await.unwrap().is_none(),
        "the listed orphan was swept"
    );
}

#[tokio::test]
async fn only_one_instance_leads() {
    let _serial = LEADER_LOCK_TESTS.lock().await;
    let app = TestApp::spawn().await;
    let leader = try_lead(&app.state.db)
        .await
        .unwrap()
        .expect("first caller leads");
    assert!(try_lead(&app.state.db).await.unwrap().is_none());
    release_lead(leader).await.unwrap();
    let again = try_lead(&app.state.db)
        .await
        .unwrap()
        .expect("lock released");
    release_lead(again).await.unwrap();
}

#[tokio::test]
async fn a_job_pass_logs_inside_its_pass_and_tenant_spans() {
    let _serial = LEADER_LOCK_TESTS.lock().await;
    let app = TestApp::spawn().await;
    app.root()
        .request(Method::PUT, &Actor::file_url("/k.md"))
        .header(IDEMPOTENCY_KEY_HEADER, uuid::Uuid::new_v4().to_string())
        .body("x")
        .send()
        .await
        .unwrap();
    app.owner_sql(
        "UPDATE idempotency_keys SET created_at = now() - interval '2 days' WHERE tenant_id = $1",
    )
    .await;

    let (_guard, logs) = common::logs::capture();
    let state = app.state.clone();
    let outcome = lead_pass(
        &app.state.db,
        async move { run_once(&state).await }.instrument(tracing::info_span!("jobs_pass")),
    )
    .await;

    assert_eq!(outcome, PassOutcome::Completed);
    let log = logs.text();
    assert!(
        log.contains("jobs_pass:run_for_tenant{tenant=") && log.contains("background jobs"),
        "{log}"
    );
}

#[tokio::test]
async fn old_idempotency_keys_are_pruned() {
    let app = TestApp::spawn().await;
    app.root()
        .request(Method::PUT, &Actor::file_url("/k.md"))
        .header(IDEMPOTENCY_KEY_HEADER, uuid::Uuid::new_v4().to_string())
        .body("x")
        .send()
        .await
        .unwrap();
    app.owner_sql(
        "UPDATE idempotency_keys SET created_at = now() - interval '2 days' WHERE tenant_id = $1",
    )
    .await;
    let tenant = app.tenant_id().await;
    let pruned = prune_idempotency_keys(&app.state, tenant, Duration::from_secs(86_400))
        .await
        .unwrap();
    assert_eq!(pruned, 1);
    assert_eq!(
        count(&app, "SELECT count(*) FROM idempotency_keys").await,
        0
    );
}

#[tokio::test]
async fn stopping_the_jobs_loop_ends_it() {
    let _serial = LEADER_LOCK_TESTS.lock().await;
    let app = TestApp::spawn_with(|config| {
        config.jobs.enabled = true;
        config.jobs.interval = Duration::from_secs(3600);
    })
    .await;
    let jobs = agent_fs_server::jobs::spawn(app.state.clone()).expect("jobs are enabled");

    tokio::time::timeout(Duration::from_secs(10), jobs.stop())
        .await
        .expect("the loop stops while idle");
}

#[tokio::test]
async fn disabled_jobs_start_nothing() {
    let app = TestApp::spawn().await;
    assert!(agent_fs_server::jobs::spawn(app.state.clone()).is_none());
}
