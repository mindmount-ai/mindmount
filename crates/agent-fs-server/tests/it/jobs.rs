use crate::common;

use agent_fs_proto::wire::{IDEMPOTENCY_KEY_HEADER, TENANT_HEADER};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_fs_proto::api::TenantSettings;
use agent_fs_proto::error::ErrorCode;
use agent_fs_server::app::AppState;
use agent_fs_server::blobs::{
    BlobError, BlobKey, BlobMeta, BlobStore, BlobUpload, ByteRange, ByteStream,
};
use agent_fs_server::db::Db;
use agent_fs_server::error::{AppError, AppResult};
use agent_fs_server::jobs::{
    PassOutcome, lead_pass, prune_idempotency_keys, prune_versions, release_lead, run_once,
    try_lead,
};
use agent_fs_server::object_deletes::{
    DELETE_BATCH, DeletePass, FAILING_AFTER_ATTEMPTS, FAILING_GAUGE, OLDEST_DUE_GAUGE,
    PENDING_GAUGE, delete_due_objects, queue_stats, release_stale_uploads,
};
use agent_fs_server::store::objects::{claim_upload, register_upload};
use async_trait::async_trait;
use common::{Actor, TestApp, assert_references_intact, count, object_owner};
use reqwest::Method;
use sqlx::Postgres;
use sqlx::pool::PoolConnection;
use tracing::Instrument;

#[tokio::test]
async fn retention_keeps_the_last_n_kept_versions() {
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

    assert_eq!(
        prune_versions(&app.state, tenant).await.unwrap(),
        2,
        "four kept versions, two stay"
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM versions").await,
        3,
        "two kept versions and the current one"
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes").await,
        changes_before,
        "the change log is never pruned"
    );
}

#[tokio::test]
async fn retention_keeps_recent_versions_beyond_the_last_n() {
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
    assert_eq!(prune_versions(&app.state, tenant).await.unwrap(), 0);

    app.owner_sql(
        "UPDATE versions SET created_at = now() - interval '2 days' WHERE tenant_id = $1",
    )
    .await;
    assert_eq!(
        prune_versions(&app.state, tenant).await.unwrap(),
        1,
        "two kept versions, one stays; the current one is never pruned"
    );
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

    let _whole_pass = WHOLE_PASS.write().await;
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
    // The loop's first tick runs a real pass over every tenant.
    let _whole_pass = WHOLE_PASS.write().await;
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

/// `run_once` works on every tenant of the shared database, so it would delete, with the
/// real store, the rows a worker test made due for its own wrapper store. Worker tests share
/// the read side; a test that runs `run_once` takes the write side.
static WHOLE_PASS: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// Above the default inline limit (256 KiB), so the content is stored as an object.
const BLOB_BYTES: usize = 300_000;
const BLOB_FILL: u8 = 0x5a;
/// How much earlier than its backoff a row may read as due: time passes between the pass and
/// the query that reads it, more on a slow box. The time left only shrinks.
const BACKOFF_EARLY_TOLERANCE_SECS: f64 = 2.0;
/// Clock rounding only: a row is never due later than its backoff.
const BACKOFF_LATE_TOLERANCE_SECS: f64 = 0.25;
const MAX_BACKOFF_SECS: f64 = 3_600.0;

const MAKE_QUEUE_DUE: &str =
    "UPDATE object_deletes SET next_attempt_at = now() - interval '1 second' WHERE tenant_id = $1";

/// Writes a blob to `path` and returns its object key.
async fn put_blob(app: &TestApp, path: &str) -> BlobKey {
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url(path))
        .header("content-type", "application/octet-stream")
        .body(vec![BLOB_FILL; BLOB_BYTES])
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "writing {path}");
    let keys = app
        .owner_texts(
            "SELECT object_key FROM versions WHERE tenant_id = $1 AND object_key IS NOT NULL",
        )
        .await;
    BlobKey::from_stored(keys.into_iter().next().expect("the blob's version"))
}

/// Queues `keys` as owner SQL, due a second ago, as if their versions were deleted one grace
/// ago.
async fn queue_due(app: &TestApp, keys: &str) {
    app.owner_sql(&format!(
        "INSERT INTO object_deletes (tenant_id, object_key, delete_after, next_attempt_at)
         SELECT $1, k, now() - interval '1 second', now() - interval '1 second'
         FROM ({keys}) AS queued(k)"
    ))
    .await;
}

/// Seconds until `key` is due again, read on the database clock.
async fn seconds_until_due(app: &TestApp, key: &str) -> f64 {
    let left = app
        .owner_texts(&format!(
            "SELECT extract(epoch FROM next_attempt_at - now())::text FROM object_deletes
             WHERE tenant_id = $1 AND object_key = '{key}'"
        ))
        .await;
    left[0].parse().unwrap()
}

async fn attempts_of(app: &TestApp, key: &str) -> i32 {
    let attempts = app
        .owner_texts(&format!(
            "SELECT attempts::text FROM object_deletes
             WHERE tenant_id = $1 AND object_key = '{key}'"
        ))
        .await;
    attempts[0].parse().unwrap()
}

fn assert_due_in(left: f64, expected: f64) {
    assert!(
        (expected - BACKOFF_EARLY_TOLERANCE_SECS..=expected + BACKOFF_LATE_TOLERANCE_SECS)
            .contains(&left),
        "due in {left} s, expected {expected} s"
    );
}

fn storage_error() -> BlobError {
    BlobError::Storage(object_store::Error::Generic {
        store: "S3",
        source: "injected delete failure".into(),
    })
}

/// How the scripted store answers `delete_many`.
enum DeleteScript {
    /// Every key is deleted (nothing is sent to storage).
    Succeed,
    /// This key fails; every other key is deleted.
    FailKey(&'static str),
    /// The whole call fails.
    FailCall,
}

/// A store whose `delete_many` follows a script and records the size of each call; the
/// other operations go to the real store.
struct ScriptedDeletes {
    inner: Arc<dyn BlobStore>,
    script: DeleteScript,
    calls: Mutex<Vec<usize>>,
}

impl ScriptedDeletes {
    fn new(app: &TestApp, script: DeleteScript) -> Arc<Self> {
        Arc::new(Self {
            inner: app.state.blobs.clone(),
            script,
            calls: Mutex::new(Vec::new()),
        })
    }

    fn call_sizes(&self) -> Vec<usize> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl BlobStore for ScriptedDeletes {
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
        self.calls.lock().unwrap().push(keys.len());
        match self.script {
            DeleteScript::Succeed => Ok(keys.iter().map(|_| Ok(())).collect()),
            DeleteScript::FailKey(failing) => Ok(keys
                .iter()
                .map(|key| {
                    if key.as_str() == failing {
                        Err(storage_error())
                    } else {
                        Ok(())
                    }
                })
                .collect()),
            DeleteScript::FailCall => Err(storage_error()),
        }
    }
    async fn copy(&self, from: &BlobKey, to: &BlobKey) -> Result<(), BlobError> {
        self.inner.copy(from, to).await
    }
    async fn presign_get(&self, key: &BlobKey, ttl: Duration) -> Result<String, BlobError> {
        self.inner.presign_get(key, ttl).await
    }
}

/// `app`'s state with `blobs` in place of its store.
fn state_with(app: &TestApp, blobs: Arc<dyn BlobStore>) -> AppState {
    AppState {
        blobs,
        ..app.state.clone()
    }
}

#[tokio::test]
async fn due_objects_are_deleted_and_their_rows_go() {
    let _worker = WHOLE_PASS.read().await;
    let app = TestApp::spawn().await;
    let key = put_blob(&app, "/a.bin").await;
    app.root().delete_file("/a.bin").await;
    app.owner_sql(MAKE_QUEUE_DUE).await;
    let tenant = app.tenant_id().await;

    let pass = delete_due_objects(&app.state, tenant).await.unwrap();

    assert_eq!(
        pass,
        DeletePass {
            deleted: 1,
            failed: 0
        }
    );
    assert!(app.state.blobs.head(&key).await.unwrap().is_none());
    assert_eq!(count(&app, "SELECT count(*) FROM object_deletes").await, 0);
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn objects_inside_the_grace_are_kept() {
    let _worker = WHOLE_PASS.read().await;
    let app = TestApp::spawn().await;
    let key = put_blob(&app, "/a.bin").await;
    app.root().delete_file("/a.bin").await;
    let tenant = app.tenant_id().await;

    let pass = delete_due_objects(&app.state, tenant).await.unwrap();

    assert_eq!(pass, DeletePass::default());
    assert!(app.state.blobs.head(&key).await.unwrap().is_some());
    assert_eq!(
        object_owner(&app, key.as_str()).await,
        Some("object_deletes")
    );
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn one_delete_call_per_thousand_due_keys() {
    let _worker = WHOLE_PASS.read().await;
    let app = TestApp::spawn().await;
    queue_due(&app, "SELECT 'fake/' || i FROM generate_series(1, 1001) i").await;
    let store = ScriptedDeletes::new(&app, DeleteScript::Succeed);
    let tenant = app.tenant_id().await;

    let pass = delete_due_objects(&state_with(&app, store.clone()), tenant)
        .await
        .unwrap();

    assert_eq!(store.call_sizes(), vec![DELETE_BATCH, 1]);
    assert_eq!(
        pass,
        DeletePass {
            deleted: 1001,
            failed: 0
        }
    );
    assert_eq!(count(&app, "SELECT count(*) FROM object_deletes").await, 0);
}

/// Backoff is `min(1 s × 2^attempts, 1 h)` with the count before this failure, and the row is
/// never dropped.
#[tokio::test]
async fn a_failed_key_backs_off_and_stays() {
    let _worker = WHOLE_PASS.read().await;
    let app = TestApp::spawn().await;
    queue_due(&app, "VALUES ('fake/a'), ('fake/failing'), ('fake/c')").await;
    let store = ScriptedDeletes::new(&app, DeleteScript::FailKey("fake/failing"));
    let state = state_with(&app, store);
    let tenant = app.tenant_id().await;

    let first = delete_due_objects(&state, tenant).await.unwrap();
    assert_eq!(
        first,
        DeletePass {
            deleted: 2,
            failed: 1
        }
    );
    assert_eq!(attempts_of(&app, "fake/failing").await, 1);
    assert_due_in(seconds_until_due(&app, "fake/failing").await, 1.0);
    let errors = app
        .owner_texts("SELECT last_error FROM object_deletes WHERE tenant_id = $1")
        .await;
    assert!(errors[0].contains("injected delete failure"), "{errors:?}");

    app.owner_sql(MAKE_QUEUE_DUE).await;
    delete_due_objects(&state, tenant).await.unwrap();
    assert_eq!(attempts_of(&app, "fake/failing").await, 2);
    assert_due_in(seconds_until_due(&app, "fake/failing").await, 2.0);

    app.owner_sql("UPDATE object_deletes SET attempts = 20 WHERE tenant_id = $1")
        .await;
    app.owner_sql(MAKE_QUEUE_DUE).await;
    delete_due_objects(&state, tenant).await.unwrap();
    assert_due_in(
        seconds_until_due(&app, "fake/failing").await,
        MAX_BACKOFF_SECS,
    );
    let left = app
        .owner_texts("SELECT object_key FROM object_deletes WHERE tenant_id = $1")
        .await;
    assert_eq!(left, vec!["fake/failing".to_owned()]);
}

/// The warning fires once, on the attempt that takes a row past `FAILING_AFTER_ATTEMPTS`;
/// after that only the failing gauge counts it.
#[tokio::test]
async fn a_key_failing_past_ten_attempts_is_logged_once() {
    let _worker = WHOLE_PASS.read().await;
    let app = TestApp::spawn().await;
    queue_due(&app, "VALUES ('fake/failing')").await;
    app.owner_sql(&format!(
        "UPDATE object_deletes SET attempts = {FAILING_AFTER_ATTEMPTS} WHERE tenant_id = $1"
    ))
    .await;
    let store = ScriptedDeletes::new(&app, DeleteScript::FailKey("fake/failing"));
    let state = state_with(&app, store);
    let tenant = app.tenant_id().await;

    let (guard, logs) = common::logs::capture();
    delete_due_objects(&state, tenant).await.unwrap();
    drop(guard);
    let log = logs.text();
    assert!(
        log.contains("WARN") && log.contains("keeps failing") && log.contains("fake/failing"),
        "{log}"
    );

    app.owner_sql(MAKE_QUEUE_DUE).await;
    let (_guard, logs) = common::logs::capture();
    delete_due_objects(&state, tenant).await.unwrap();
    assert!(!logs.text().contains("keeps failing"), "{}", logs.text());
}

#[tokio::test]
async fn a_failed_call_backs_off_every_locked_row() {
    let _worker = WHOLE_PASS.read().await;
    let app = TestApp::spawn().await;
    queue_due(&app, "VALUES ('fake/a'), ('fake/b')").await;
    let store = ScriptedDeletes::new(&app, DeleteScript::FailCall);
    let tenant = app.tenant_id().await;

    let pass = delete_due_objects(&state_with(&app, store), tenant)
        .await
        .unwrap();

    assert_eq!(
        pass,
        DeletePass {
            deleted: 0,
            failed: 2
        }
    );
    for key in ["fake/a", "fake/b"] {
        assert_eq!(attempts_of(&app, key).await, 1);
        assert_due_in(seconds_until_due(&app, key).await, 1.0);
    }
}

#[tokio::test]
async fn stale_uploads_are_queued_fresh_ones_kept() {
    let _worker = WHOLE_PASS.read().await;
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    let stale = BlobKey::from_stored("fake/stale".to_owned());
    let fresh = BlobKey::from_stored("fake/fresh".to_owned());
    register_upload(&app.state.db, tenant, &stale)
        .await
        .unwrap();
    register_upload(&app.state.db, tenant, &fresh)
        .await
        .unwrap();
    app.owner_sql(
        "UPDATE object_uploads SET heartbeat_at = now() - interval '16 minutes'
         WHERE tenant_id = $1 AND object_key = 'fake/stale'",
    )
    .await;

    let released = release_stale_uploads(&app.state, tenant).await.unwrap();

    assert_eq!(released, 1);
    assert_eq!(
        object_owner(&app, stale.as_str()).await,
        Some("object_deletes")
    );
    assert_eq!(
        object_owner(&app, fresh.as_str()).await,
        Some("object_uploads")
    );
    let grace = app.state.config.jobs.object_delete_grace.as_secs_f64();
    assert_due_in(seconds_until_due(&app, stale.as_str()).await, grace);
}

/// A commit claims its pending row while the stale pass runs: the pass skips the locked row,
/// and whichever side wins, the key ends in exactly one table.
#[tokio::test]
async fn a_claim_in_flight_and_the_stale_pass_never_both_win() {
    let _worker = WHOLE_PASS.read().await;
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    let key = BlobKey::from_stored("fake/racing".to_owned());
    register_upload(&app.state.db, tenant, &key).await.unwrap();
    app.owner_sql(
        "UPDATE object_uploads SET heartbeat_at = now() - interval '16 minutes'
         WHERE tenant_id = $1",
    )
    .await;

    let mut write = app.state.db.tenant_tx(tenant).await.unwrap();
    claim_upload(&mut write, tenant, &key).await.unwrap();
    assert_eq!(
        release_stale_uploads(&app.state, tenant).await.unwrap(),
        0,
        "the claimed row is locked, so the pass skips it"
    );
    write.rollback().await.unwrap();
    assert_eq!(
        object_owner(&app, key.as_str()).await,
        Some("object_uploads")
    );

    assert_eq!(release_stale_uploads(&app.state, tenant).await.unwrap(), 1);
    let mut late = app.state.db.tenant_tx(tenant).await.unwrap();
    let refused = claim_upload(&mut late, tenant, &key).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::Unavailable);
    late.rollback().await.unwrap();
    assert_eq!(
        object_owner(&app, key.as_str()).await,
        Some("object_deletes")
    );
}

#[tokio::test]
async fn queue_stats_count_pending_due_and_failing() {
    let _worker = WHOLE_PASS.read().await;
    let app = TestApp::spawn().await;
    app.owner_sql(
        "INSERT INTO object_deletes (tenant_id, object_key, delete_after, attempts, next_attempt_at)
         VALUES ($1, 'fake/failing', now() - interval '1 hour', 11, now() - interval '1 minute'),
                ($1, 'fake/waiting', now() + interval '1 hour', 0, now() + interval '1 hour')",
    )
    .await;
    let tenant = app.tenant_id().await;

    let stats = queue_stats(&app.state, tenant).await.unwrap();

    assert_eq!(stats.pending, 2);
    assert_eq!(stats.failing, 1);
    assert!(stats.oldest_due_seconds > 0.0, "{stats:?}");
}

/// Names only: the recorder is process-wide, and other passes may set the values.
#[tokio::test]
async fn the_queue_gauges_are_published() {
    let _whole_pass = WHOLE_PASS.write().await;
    let app = TestApp::spawn().await;

    run_once(&app.state).await.unwrap();

    let scraped = app
        .client
        .get(app.metrics_url("/metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for gauge in [PENDING_GAUGE, OLDEST_DUE_GAUGE, FAILING_GAUGE] {
        assert!(scraped.contains(gauge), "{gauge} missing:\n{scraped}");
    }
}

/// Spec "The delete queue", grace (H-1): a presigned URL handed out before the release keeps
/// working after the worker ran, because the object waits out the grace.
#[tokio::test]
async fn a_presigned_url_outlives_the_delete_for_the_grace() {
    let _worker = WHOLE_PASS.read().await;
    let app = TestApp::spawn().await;
    put_blob(&app, "/a.bin").await;
    let no_redirect = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let redirect = no_redirect
        .get(app.url(&format!("{}?redirect=presigned", Actor::file_url("/a.bin"))))
        .header(TENANT_HEADER, &app.tenant)
        .send()
        .await
        .unwrap();
    assert_eq!(redirect.status(), 302);
    let presigned = redirect.headers()["location"].to_str().unwrap().to_owned();
    app.root().delete_file("/a.bin").await;
    let tenant = app.tenant_id().await;

    delete_due_objects(&app.state, tenant).await.unwrap();

    let fetched = reqwest::get(&presigned).await.unwrap();
    assert_eq!(fetched.status(), 200);
    let body = fetched.bytes().await.unwrap();
    assert!(body.len() == BLOB_BYTES && body.iter().all(|byte| *byte == BLOB_FILL));
    assert_references_intact(&app).await;
}
