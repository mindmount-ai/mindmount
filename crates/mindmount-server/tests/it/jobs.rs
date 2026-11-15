use crate::common;

use mindmount_proto::wire::IDEMPOTENCY_KEY_HEADER;
use std::sync::Arc;
use std::time::Duration;

use crate::instances::{finish_recorded, job, job_lock_holder, test_job_name};
use common::{Actor, TestApp, count};
use futures::FutureExt;
use mindmount_server::config::JobsConfig;
use mindmount_server::jobs::{
    JOBS_STOP_GRACE, Job, JobOutcome, default_jobs, prune_idempotency_keys, run_for_tenant,
    run_if_due, spawn_jobs,
};
use reqwest::Method;
use std::sync::atomic::Ordering;

#[tokio::test]
async fn a_job_run_logs_inside_its_job_and_tenant_spans() {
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
    let job = Job {
        name: test_job_name(),
        interval: Duration::from_secs(3600),
        run: Arc::new(move |state| async move { run_for_tenant(&state, tenant).await }.boxed()),
    };

    let (_guard, logs) = common::logs::capture();
    let outcome = run_if_due(&app.state, &job).await.unwrap();

    assert_eq!(outcome, JobOutcome::Finished);
    let log = logs.text();
    assert!(
        log.contains(&format!("job{{job={}}}:run_for_tenant{{tenant=", job.name))
            && log.contains("background jobs"),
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

/// The job's run panics: the panic ends the run's task only, so the loop is still there to
/// stop, and it ends normally.
#[tokio::test]
async fn stopping_the_job_loops_ends_them() {
    let app = TestApp::spawn().await;
    let name = test_job_name();
    let (job, calls) = job(&name, |_| async { panic!("a job run panicked") }.boxed());
    let (_guard, logs) = common::logs::capture();
    let jobs = spawn_jobs(app.state.clone(), vec![job]);
    common::wait_until("the first run to panic and free the lock", async || {
        let ran = calls.load(Ordering::SeqCst) == 1;
        (ran && job_lock_holder(&app, &name).await.is_none()).then_some(())
    })
    .await;

    tokio::time::timeout(Duration::from_secs(10), jobs.stop())
        .await
        .expect("the loops stop while idle");
    let log = logs.text();
    assert!(log.contains("the job run panicked"), "{log}");
    assert!(!log.contains("ended abnormally"), "{log}");
}

/// Shutdown aborts a run that outlives `JOBS_STOP_GRACE`; the aborted run records no finish,
/// and its lock transaction is dropped, so another instance can run the job.
#[tokio::test]
async fn stopping_ends_a_long_run_without_recording_it() {
    let app = TestApp::spawn().await;
    let name = test_job_name();
    let (endless, _calls) = job(&name, |_| std::future::pending().boxed());
    let jobs = spawn_jobs(app.state.clone(), vec![endless]);
    common::wait_until("the run to hold the job lock", async || {
        job_lock_holder(&app, &name).await
    })
    .await;

    tokio::time::timeout(JOBS_STOP_GRACE + Duration::from_secs(5), jobs.stop())
        .await
        .expect("stop returns once the grace is over");
    assert!(!finish_recorded(&app, &name).await);

    let other = app.spawn_instance().await;
    let (quick, _calls) = job(&name, |_| async { Ok(()) }.boxed());
    common::wait_until("the aborted run's lock to be dropped", async || {
        let outcome = run_if_due(&other.state, &quick).await.unwrap();
        (outcome == JobOutcome::Finished).then_some(())
    })
    .await;
}

#[tokio::test]
async fn disabled_jobs_start_nothing() {
    let app = TestApp::spawn().await;
    assert!(mindmount_server::jobs::spawn(app.state.clone()).is_none());
}

#[test]
fn the_delete_worker_is_scheduled_and_no_sweep_is() {
    let config = JobsConfig::default();
    let jobs = default_jobs(&config);
    let names: Vec<&str> = jobs.iter().map(|job| job.name.as_str()).collect();
    assert_eq!(names, ["maintenance", "object_deletes"]);
    let deletes = jobs
        .iter()
        .find(|job| job.name == "object_deletes")
        .unwrap();
    assert_eq!(deletes.interval, config.object_delete_interval);
    assert_eq!(config.object_delete_interval, Duration::from_secs(60));
}
