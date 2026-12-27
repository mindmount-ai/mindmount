//! Expiry (spec 6): the maintenance pass removes versions and folder rows whose window
//! passed, in the writers' lock order, skipping what a writer holds; each removed key is
//! queued only when no node and no version references it any more. Also the two history
//! gauges.
//!
//! "spec" names `docs/specs/2026-11-13-file-history.md`; "spec N" is its design section N.

use std::collections::BTreeSet;
use std::time::Duration;

use mindmount_proto::api::MoveRequest;
use mindmount_server::expiry::{ExpiryPass, run_expiry_pass};
use mindmount_server::jobs::run_for_tenant;

use mindmount_proto::wire::IDEMPOTENCY_KEY_HEADER;
use reqwest::Method;

use super::invariant;
use super::policy::{folder_rows, history_on, version_count};
use super::write::{contents, delete, kinds, large, pointer, seed, versions_at};
use crate::blobs::{chunk_ids, queued};
use crate::common::{self, Actor, TestApp, clock, count, p};
use crate::faults::Fault;
use crate::object_queue::delete_pass;

const DAY_MINUTES: i64 = 24 * 60;
/// How long a pass may take while a writer holds rows: it skips them, never waits.
const PASS_LIMIT: Duration = Duration::from_secs(20);

/// Moves the tenant's recorded times `days` into the past, then checks the invariant.
async fn age_days(app: &TestApp, days: i64) {
    clock::age(app, days * DAY_MINUTES).await;
    invariant::check(app, None).await;
}

/// Runs one expiry pass for the app's tenant, then checks the invariant.
async fn expire(app: &TestApp) -> ExpiryPass {
    let tenant = app.tenant_id().await;
    let pass = tokio::time::timeout(PASS_LIMIT, run_expiry_pass(&app.state, tenant))
        .await
        .expect("the pass never waits for a writer")
        .unwrap();
    invariant::check(app, None).await;
    pass
}

/// Moves `from` to `to` as root, then checks the invariant.
async fn move_to(app: &TestApp, from: &str, to: &str) {
    let request = MoveRequest {
        from: p(from),
        to: p(to),
        overwrite: false,
        target_if_match: None,
        executable: None,
    };
    let response = app.root().move_path(&request).await;
    assert!(response.status().is_success(), "{}", response.status());
    invariant::check(app, None).await;
}

/// Moves the queue past its grace (an expiry's re-queue gives a chunk the full grace again),
/// then runs the delete worker.
async fn past_the_grace_delete_pass(
    app: &TestApp,
) -> mindmount_server::store::object_queue::DeletePass {
    clock::age(app, crate::object_queue::PAST_THE_GRACE_MINUTES).await;
    delete_pass(app).await
}

fn chunk_sets(versions: &[super::write::VersionRow]) -> Vec<Option<BTreeSet<uuid::Uuid>>> {
    versions
        .iter()
        .map(super::write::VersionRow::chunk_set)
        .collect()
}

/// The delete worker runs once every queued row is past its grace: it deletes nothing a row
/// holds.
async fn assert_worker_keeps_what_rows_hold(app: &TestApp) {
    past_the_grace_delete_pass(app).await;
    common::bucket::assert_every_chunk_accounted_for(app).await;
}

#[tokio::test]
async fn expired_versions_go_and_their_chunks_are_queued() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 1).await;
    large(&app, "/docs/big.bin", 1).await;
    let old = chunk_ids(&app, "/docs/big.bin").await;
    large(&app, "/docs/big.bin", 2).await;
    let new = chunk_ids(&app, "/docs/big.bin").await;
    seed(&app, "/docs/a.md", "one").await;
    seed(&app, "/docs/a.md", "two").await;
    age_days(&app, 2).await;

    let pass = expire(&app).await;
    assert_eq!(pass.removed, 2, "the two ended versions");
    let big = versions_at(&app, "/docs/big.bin").await;
    assert_eq!(chunk_sets(&big), [Some(new)]);
    assert_eq!(
        contents(&versions_at(&app, "/docs/a.md").await),
        [Some(&b"two"[..])]
    );
    assert_eq!(queued(&app).await, old);
    let deleted = past_the_grace_delete_pass(&app).await;
    assert_eq!(
        (deleted.deleted, deleted.held),
        (old.len(), 0),
        "{deleted:?}"
    );
    common::bucket::assert_every_chunk_accounted_for(&app).await;

    let again = expire(&app).await;
    assert_eq!(again.removed, 0, "nothing else has expired");
}

#[tokio::test]
async fn the_version_current_at_the_window_start_is_kept() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "old").await;
    age_days(&app, 40).await;
    seed(&app, "/docs/a.md", "new").await;
    age_days(&app, 20).await;

    expire(&app).await;
    assert_eq!(
        contents(&versions_at(&app, "/docs/a.md").await),
        [Some(&b"old"[..]), Some(&b"new"[..])],
        "\"old\" was current 30 days ago: it ended 20 days ago"
    );

    age_days(&app, 11).await;
    expire(&app).await;
    assert_eq!(
        contents(&versions_at(&app, "/docs/a.md").await),
        [Some(&b"new"[..])],
        "the current version never expires"
    );
}

#[tokio::test]
async fn a_newer_version_expiring_first_leaves_the_older_versions_their_content() {
    let app = TestApp::spawn().await;
    history_on(&app, "/a", 90).await;
    history_on(&app, "/b", 1).await;
    seed(&app, "/a/f.md", "one").await;
    large(&app, "/a/big.bin", 1).await;
    let shared = chunk_ids(&app, "/a/big.bin").await;
    move_to(&app, "/a/f.md", "/b/f.md").await;
    move_to(&app, "/a/big.bin", "/b/big.bin").await;
    seed(&app, "/b/f.md", "two").await;
    large(&app, "/b/big.bin", 2).await;
    assert_eq!(
        chunk_sets(&versions_at(&app, "/b/big.bin").await)[0],
        Some(shared.clone()),
        "the move version shares the chunks with the version at /a"
    );
    age_days(&app, 2).await;

    let pass = expire(&app).await;
    assert_eq!(pass.removed, 2, "the two move versions in /b");
    assert_eq!(kinds(&versions_at(&app, "/b/f.md").await), ["save"]);
    assert_eq!(kinds(&versions_at(&app, "/b/big.bin").await), ["save"]);
    let older_text = versions_at(&app, "/a/f.md").await;
    assert_eq!(contents(&older_text), [Some(&b"one"[..])]);
    let older_large = versions_at(&app, "/a/big.bin").await;
    assert_eq!(chunk_sets(&older_large), [Some(shared.clone())]);
    assert!(
        queued(&app).await.is_superset(&shared),
        "queued, though an older version holds them"
    );
    assert_worker_keeps_what_rows_hold(&app).await;
    assert!(common::bucket::object_ids(&app).await.is_superset(&shared));
}

#[tokio::test]
async fn expiry_keeps_the_chunks_the_live_file_still_holds() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 1).await;
    large(&app, "/docs/big.bin", 1).await;
    let ids = chunk_ids(&app, "/docs/big.bin").await;
    move_to(&app, "/docs/big.bin", "/plain/big.bin").await;
    age_days(&app, 2).await;

    let pass = expire(&app).await;
    assert_eq!(pass.removed, 2, "the create and the move-out version");
    assert_eq!(version_count(&app).await, 0);
    assert_eq!(chunk_ids(&app, "/plain/big.bin").await, ids);
    assert_eq!(
        queued(&app).await,
        ids,
        "queued, though the live file holds them"
    );
    let pass = past_the_grace_delete_pass(&app).await;
    assert_eq!((pass.deleted, pass.held), (0, ids.len()), "{pass:?}");
    assert!(common::bucket::object_ids(&app).await.is_superset(&ids));
    common::bucket::assert_every_chunk_accounted_for(&app).await;
}

#[tokio::test]
async fn a_moved_out_files_pointer_is_cleared_when_its_version_expires() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 1).await;
    seed(&app, "/docs/a.md", "one").await;
    move_to(&app, "/docs/a.md", "/plain/a.md").await;
    let out = versions_at(&app, "/plain/a.md").await;
    assert_eq!(pointer(&app, "/plain/a.md").await, Some(out[0].change_id));
    age_days(&app, 2).await;

    expire(&app).await;
    assert_eq!(pointer(&app, "/plain/a.md").await, None);
    assert_eq!(version_count(&app).await, 0);

    history_on(&app, "/plain", 1).await;
    assert_eq!(
        kinds(&versions_at(&app, "/plain/a.md").await),
        ["baseline"],
        "nothing to resume: a new baseline"
    );
}

#[tokio::test]
async fn expired_folder_rows_go() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 1).await;
    seed(&app, "/docs/gone/a.md", "a").await;
    seed(&app, "/docs/kept/b.md", "b").await;
    delete(&app, "/docs/gone/a.md").await;
    assert_eq!(folder_rows(&app, "/docs/gone").await.len(), 1);
    age_days(&app, 2).await;

    expire(&app).await;
    assert!(folder_rows(&app, "/docs/gone").await.is_empty());
    let open = folder_rows(&app, "/docs/kept").await;
    assert_eq!(open.len(), 1);
    assert!(!open[0].1, "an open folder row stays");
}

#[tokio::test]
async fn expiry_removes_a_deleted_files_versions_and_queues_its_chunks() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 1).await;
    large(&app, "/docs/big.bin", 1).await;
    let ids = chunk_ids(&app, "/docs/big.bin").await;
    delete(&app, "/docs/big.bin").await;
    assert_eq!(
        kinds(&versions_at(&app, "/docs/big.bin").await),
        ["create", "delete"]
    );
    assert_eq!(queued(&app).await, ids, "the delete queued them");
    age_days(&app, 2).await;

    let pass = expire(&app).await;
    assert_eq!(pass.removed, 2);
    assert_eq!(version_count(&app).await, 0);
    assert_eq!(queued(&app).await, ids);
    let deleted = past_the_grace_delete_pass(&app).await;
    assert_eq!(deleted.deleted, ids.len(), "{deleted:?}");
}

#[tokio::test]
async fn expiry_skips_a_node_or_version_a_writer_holds() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    history_on(&app, "/docs", 1).await;
    seed(&app, "/docs/a.md", "one").await;
    seed(&app, "/docs/a.md", "two").await;
    seed(&app, "/docs/b.md", "b").await;
    delete(&app, "/docs/b.md").await;
    age_days(&app, 2).await;

    // A writer holds a.md's node row; a restore holds b.md's versions (its file is gone).
    let mut owner = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("SELECT 1 FROM nodes WHERE tenant_id = $1 AND path = '/docs/a.md' FOR UPDATE")
        .bind(tenant)
        .execute(&mut *owner)
        .await
        .unwrap();
    sqlx::query("SELECT 1 FROM versions WHERE tenant_id = $1 AND path = '/docs/b.md' FOR SHARE")
        .bind(tenant)
        .execute(&mut *owner)
        .await
        .unwrap();
    let pass = expire(&app).await;
    assert_eq!(pass.removed, 0, "every expired row is held");
    assert_eq!(versions_at(&app, "/docs/a.md").await.len(), 2);
    assert_eq!(versions_at(&app, "/docs/b.md").await.len(), 2);

    owner.rollback().await.unwrap();
    let pass = expire(&app).await;
    assert_eq!(pass.removed, 3, "a.md's first version and both of b.md's");
    assert_eq!(
        contents(&versions_at(&app, "/docs/a.md").await),
        [Some(&b"two"[..])]
    );
    assert!(versions_at(&app, "/docs/b.md").await.is_empty());
}

#[tokio::test]
async fn shrinking_the_window_applies_at_the_next_pass() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    seed(&app, "/docs/a.md", "two").await;
    age_days(&app, 2).await;
    assert_eq!(expire(&app).await.removed, 0, "inside the 30-day window");

    history_on(&app, "/docs", 1).await;
    assert_eq!(
        versions_at(&app, "/docs/a.md").await.len(),
        2,
        "the window change removes nothing itself"
    );
    assert_eq!(expire(&app).await.removed, 1);
    assert_eq!(
        contents(&versions_at(&app, "/docs/a.md").await),
        [Some(&b"two"[..])]
    );
}

#[tokio::test]
async fn growing_keeps_what_is_left() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 1).await;
    seed(&app, "/docs/a.md", "one").await;
    seed(&app, "/docs/a.md", "two").await;
    age_days(&app, 2).await;
    assert_eq!(expire(&app).await.removed, 1);
    seed(&app, "/docs/a.md", "three").await;

    history_on(&app, "/docs", 30).await;
    age_days(&app, 2).await;
    assert_eq!(expire(&app).await.removed, 0);
    assert_eq!(
        contents(&versions_at(&app, "/docs/a.md").await),
        [Some(&b"two"[..]), Some(&b"three"[..])],
        "what was left stays under the longer window; what went does not come back"
    );
}

/// The gauge `name` for `tenant` as the metrics endpoint renders it.
async fn gauge(app: &TestApp, name: &str, tenant: &str) -> Option<f64> {
    mindmount_server::telemetry::metrics_handle();
    let text = reqwest::get(app.metrics_url("/metrics"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let prefix = format!("{name}{{tenant=\"{tenant}\"}} ");
    text.lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .map(|value| value.trim().parse().unwrap())
}

#[tokio::test]
async fn the_gauges_report_versions_and_bytes_per_tenant() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    seed(&app, "/docs/a.md", "two!").await;
    large(&app, "/docs/big.bin", 1).await;
    let tenant = app.tenant_id().await;
    let large_bytes: i64 = sqlx::query_scalar(
        "SELECT size_bytes FROM versions WHERE tenant_id = $1 AND chunk_ids IS NOT NULL",
    )
    .bind(tenant)
    .fetch_one(app.owner_pool().await)
    .await
    .unwrap();

    run_for_tenant(&app.state, tenant).await.unwrap();
    invariant::check(&app, None).await;
    let label = tenant.to_string();
    assert_eq!(
        gauge(&app, "mindmount_history_versions", &label).await,
        Some(3.0)
    );
    let expected = (3 + 4 + large_bytes) as f64;
    assert_eq!(
        gauge(&app, "mindmount_history_bytes", &label).await,
        Some(expected),
        "inline copies plus the object's size"
    );

    let other = TestApp::spawn().await;
    let other_tenant = other.tenant_id().await;
    run_for_tenant(&other.state, other_tenant).await.unwrap();
    invariant::check(&other, None).await;
    assert_eq!(
        gauge(
            &other,
            "mindmount_history_versions",
            &other_tenant.to_string()
        )
        .await,
        Some(0.0),
        "each tenant has its own series"
    );
}

/// SQLSTATE `raise_exception`: an error no retry fixes.
const RAISED: &str = "P0001";

/// A failed expiry pass does not skip the idempotency-key prune: the tenant's run answers
/// the expiry's error, and the old keys are gone all the same.
#[tokio::test]
async fn a_failed_expiry_still_prunes_the_idempotency_keys() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 1).await;
    seed(&app, "/docs/a.md", "one").await;
    seed(&app, "/docs/a.md", "two").await;
    let keyed = app
        .root()
        .request(Method::PUT, &Actor::file_url("/k.md"))
        .header(IDEMPOTENCY_KEY_HEADER, uuid::Uuid::new_v4().to_string())
        .body("x")
        .send()
        .await
        .unwrap();
    assert!(keyed.status().is_success(), "{}", keyed.status());
    invariant::check(&app, None).await;
    age_days(&app, 2).await;
    app.owner_sql(
        "UPDATE idempotency_keys SET created_at = now() - interval '2 days' WHERE tenant_id = $1",
    )
    .await;
    let versions = version_count(&app).await;

    let fault = Fault::install(&app, "versions", "DELETE", RAISED, u32::MAX).await;
    let tenant = app.tenant_id().await;
    let ran = run_for_tenant(&app.state, tenant).await;
    fault.remove(&app).await;
    invariant::check(&app, None).await;

    let error = ran.expect_err("the expiry's error");
    assert!(
        error.report().contains("raised by test"),
        "{}",
        error.report()
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM idempotency_keys").await,
        0,
        "the prune ran"
    );
    assert_eq!(
        version_count(&app).await,
        versions,
        "the expiry removed nothing"
    );
    assert_eq!(expire(&app).await.removed, 1, "the next pass removes it");
}
