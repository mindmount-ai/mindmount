use crate::common;

use agent_fs_proto::wire::IDEMPOTENCY_KEY_HEADER;
use std::time::Duration;

use agent_fs_proto::api::TenantSettings;
use agent_fs_server::db::Db;
use agent_fs_server::error::{AppError, AppResult};
use agent_fs_server::jobs::{
    PassOutcome, lead_pass, prune_idempotency_keys, prune_versions, release_lead, run_once,
    try_lead,
};
use common::{Actor, TestApp, count};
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
