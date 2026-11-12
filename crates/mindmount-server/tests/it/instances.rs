//! Several server instances on one database: a change made through one is seen by the next
//! request on another, and a background job runs on one instance at a time.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::common::{self, TestApp};
use chrono::{DateTime, Utc};
use futures::FutureExt;
use futures::future::BoxFuture;
use mindmount_server::error::{AppError, AppResult};
use mindmount_server::jobs::{Job, JobOutcome, prune_snapshots, run_if_due};
use reqwest::Method;
use serde_json::json;
use tokio::sync::Notify;
use uuid::Uuid;

/// The backend holding a job's lock: the key is split over `classid` (high half) and `objid`
/// (low half) of a bigint advisory lock.
const JOB_LOCK_HOLDER_SQL: &str = "SELECT pid FROM pg_locks
     WHERE locktype = 'advisory' AND objsubid = 1
       AND ((classid::bigint << 32) | objid::bigint) = hashtextextended('mindmount.job:' || $1, 0)";

/// Tests share one database, so each job has its own name, never a real job's.
pub(crate) fn test_job_name() -> String {
    format!("test-{}", Uuid::new_v4())
}

/// A job due every hour whose run gets its call index (0 for the first call), and the shared
/// call count.
pub(crate) fn job(
    name: &str,
    run: impl Fn(usize) -> BoxFuture<'static, AppResult<()>> + Send + Sync + 'static,
) -> (Job, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let job = Job {
        name: name.to_owned(),
        interval: Duration::from_secs(3600),
        run: Arc::new(move |_state| run(counted.fetch_add(1, Ordering::SeqCst))),
    };
    (job, calls)
}

pub(crate) async fn job_lock_holder(app: &TestApp, name: &str) -> Option<i32> {
    sqlx::query_scalar(JOB_LOCK_HOLDER_SQL)
        .bind(name)
        .fetch_optional(app.state.db.pool())
        .await
        .unwrap()
}

async fn last_finished_at(app: &TestApp, name: &str) -> Option<DateTime<Utc>> {
    sqlx::query_scalar("SELECT last_finished_at FROM job_runs WHERE job = $1")
        .bind(name)
        .fetch_optional(app.state.db.pool())
        .await
        .unwrap()
}

pub(crate) async fn finish_recorded(app: &TestApp, name: &str) -> bool {
    last_finished_at(app, name).await.is_some()
}

async fn put_settings(app: &TestApp, settings: serde_json::Value) {
    let response = app
        .root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&settings)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn a_settings_change_on_one_instance_is_used_by_the_next_write_on_another() {
    let a = TestApp::spawn().await;
    let b = a.spawn_instance().await;
    b.root().put_text("/warm.md", "warm").await; // B reads the settings before the change
    put_settings(&a, json!({ "inline_max_bytes": 16 })).await; // via A
    b.root().put_text("/big.md", &"x".repeat(32)).await;
    assert!(
        common::stored_content(&b, "/big.md")
            .await
            .in_object_storage,
        "B used A's new inline limit at once"
    );
}

#[tokio::test]
async fn a_retention_change_on_one_instance_is_used_by_a_run_on_another() {
    let a = TestApp::spawn().await;
    let b = a.spawn_instance().await;
    a.anchor("/kept", Some(true)).await;
    for i in 0..3 {
        a.root().seed_text("/kept/a.md", &format!("v{i}")).await;
    }
    let tenant = a.tenant_id().await;
    assert_eq!(prune_snapshots(&b.state, tenant).await.unwrap(), 0);

    put_settings(
        &a,
        json!({ "snapshot_keep_last": 1, "snapshot_retention_days": 0 }),
    )
    .await;

    assert_eq!(prune_snapshots(&b.state, tenant).await.unwrap(), 2);
}

#[tokio::test]
async fn two_instances_run_a_due_job_once() {
    let a = TestApp::spawn().await;
    let b = a.spawn_instance().await;
    let name = test_job_name();
    let (job, calls) = job(&name, |_| {
        async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            Ok(())
        }
        .boxed()
    });

    let (on_a, on_b) = tokio::join!(run_if_due(&a.state, &job), run_if_due(&b.state, &job));

    let mut outcomes = [on_a.unwrap(), on_b.unwrap()];
    outcomes.sort_by_key(|outcome| *outcome == JobOutcome::Finished);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(outcomes[1], JobOutcome::Finished, "{outcomes:?}");
    assert!(
        matches!(outcomes[0], JobOutcome::Busy | JobOutcome::NotDue),
        "{outcomes:?}"
    );
    assert!(finish_recorded(&a, &name).await);
}

#[tokio::test]
async fn a_job_that_just_finished_is_not_due_on_any_instance() {
    let a = TestApp::spawn().await;
    let name = test_job_name();
    let (job, calls) = job(&name, |_| async { Ok(()) }.boxed());
    assert_eq!(
        run_if_due(&a.state, &job).await.unwrap(),
        JobOutcome::Finished
    );

    let restarted = a.spawn_instance().await;
    assert_eq!(
        run_if_due(&a.state, &job).await.unwrap(),
        JobOutcome::NotDue
    );
    assert_eq!(
        run_if_due(&restarted.state, &job).await.unwrap(),
        JobOutcome::NotDue
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// The spec's "Lost lock": the run goes on after its lock connection ends, another instance
/// may run the job meanwhile, and the first run still records its finish.
#[tokio::test]
async fn a_run_whose_lock_connection_is_killed_still_records_its_finish() {
    let a = TestApp::spawn().await;
    let b = a.spawn_instance().await;
    let name = test_job_name();
    let release = Arc::new(Notify::new());
    let waiting = release.clone();
    let (job, calls) = job(&name, move |call| {
        let waiting = waiting.clone();
        async move {
            if call == 0 {
                waiting.notified().await;
            }
            Ok(())
        }
        .boxed()
    });
    let on_a = tokio::spawn({
        let state = a.state.clone();
        let job = job.clone();
        async move { run_if_due(&state, &job).await }
    });
    // The run has started, so the due check is past and a is not about to return early.
    common::wait_until("a's run to start", async || {
        (calls.load(Ordering::SeqCst) == 1).then_some(())
    })
    .await;
    let pid = common::wait_until("a to hold the job lock", async || {
        job_lock_holder(&a, &name).await
    })
    .await;

    let terminated: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
        .bind(pid)
        .fetch_one(a.state.db.pool())
        .await
        .unwrap();
    assert!(terminated);
    assert_eq!(
        run_if_due(&b.state, &job).await.unwrap(),
        JobOutcome::Finished,
        "the lost lock lets another instance run the job"
    );
    let b_finished = last_finished_at(&a, &name).await.unwrap();
    release.notify_one();

    assert_eq!(on_a.await.unwrap().unwrap(), JobOutcome::Finished);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(
        last_finished_at(&a, &name).await.unwrap() > b_finished,
        "a's run recorded its own finish"
    );
}

/// An `Err` and a panic take different paths in `run_if_due` (the run's error, the task's
/// join error), so both are here. a winning the lock after b's failure shows b freed it; the
/// working run after a's panic shows the same instance runs the job again.
#[tokio::test]
async fn a_failed_or_panicking_run_leaves_the_job_due_and_frees_the_lock() {
    let a = TestApp::spawn().await;
    let b = a.spawn_instance().await;
    let name = test_job_name();
    let (job, _calls) = job(&name, |call| {
        async move {
            match call {
                0 => Err(AppError::internal("a job run failed")),
                1 => panic!("a job run panicked"),
                _ => Ok(()),
            }
        }
        .boxed()
    });

    assert_eq!(
        run_if_due(&b.state, &job).await.unwrap(),
        JobOutcome::Failed
    );
    assert!(!finish_recorded(&a, &name).await);
    assert_eq!(
        run_if_due(&a.state, &job).await.unwrap(),
        JobOutcome::Failed
    );
    assert!(!finish_recorded(&a, &name).await);
    assert_eq!(
        run_if_due(&a.state, &job).await.unwrap(),
        JobOutcome::Finished
    );
    assert!(finish_recorded(&a, &name).await);
}

/// Long enough that the instance still listens when the test ends; nothing waits for it.
const LONG_DRAIN: Duration = Duration::from_secs(60);

async fn ready(app: &TestApp) -> reqwest::Response {
    app.root()
        .request(Method::GET, "/ready")
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn ready_turns_503_when_shutdown_starts_and_health_stays_200() {
    let a = TestApp::spawn_with(|config| config.shutdown_drain = LONG_DRAIN).await;
    let b = a.spawn_instance().await;
    let response = ready(&a).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap(),
        json!({ "status": "ready" })
    );

    a.server.shut_down();
    common::wait_until("A's shutdown flag", async || {
        a.state.is_shutting_down().then_some(())
    })
    .await;

    let response = ready(&a).await;
    assert_eq!(response.status(), 503);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap(),
        json!({ "status": "shutting_down" })
    );
    let health = a
        .root()
        .request(Method::GET, "/health")
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);
    assert_eq!(ready(&b).await.status(), 200);
}

#[tokio::test]
async fn a_request_during_the_drain_succeeds_and_closes_the_connection() {
    let a = TestApp::spawn_with(|config| config.shutdown_drain = LONG_DRAIN).await;
    a.server.shut_down();
    common::wait_until("the shutdown flag", async || {
        a.state.is_shutting_down().then_some(())
    })
    .await;

    let response = a.root().put_text("/drain.md", "still served").await;
    assert!(response.status().is_success(), "{}", response.status());
    assert_eq!(response.headers()["connection"], "close");
}
