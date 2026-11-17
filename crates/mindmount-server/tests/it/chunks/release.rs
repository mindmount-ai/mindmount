//! Release (spec §2): every remover queues the chunk ids it drops, with no lock; the delete
//! worker claims due rows, checks them (`mindmount_unused_chunks` and the claimed time, in
//! one snapshot), deletes the objects of the unused ones and settles the rows. The tests that
//! re-queue drive the worker's three steps themselves.

use crate::blobs::{chunk_ids, queued};
use crate::common;
use crate::object_queue::{PAST_THE_GRACE_MINUTES, delete_pass};

use std::collections::{BTreeSet, HashMap};

use common::{TestApp, clock};
use mindmount_server::chunks::release::{check_claimed, check_claimed_on};
use mindmount_server::store::object_queue::{
    Claimed, OBJECT_DELETE_GRACE, claim_due_deletes, settle_claimed,
};
use uuid::Uuid;

use super::storage::{CHUNK, pattern, put_bytes};

/// A file of three chunks at `path`; answers its ids.
async fn three_chunk_file(app: &TestApp, path: &str) -> BTreeSet<Uuid> {
    put_bytes(app, path, pattern(2 * CHUNK + 1)).await;
    let ids = chunk_ids(app, path).await;
    assert_eq!(ids.len(), 3);
    ids
}

async fn delete(app: &TestApp, path: &str) {
    assert!(
        app.root().delete_file(path).await.status().is_success(),
        "{path}"
    );
}

/// Restores `path` to another path `to` as of `at`, so the two files hold the same chunks.
async fn copy_by_restore(app: &TestApp, path: &str, at: i64, to: &str) {
    let mut copy = crate::history::restore::request(path, at);
    copy.to = Some(common::p(to));
    crate::history::restore::restore(app, &copy).await;
}

/// The queue row of `id`: when it is due next.
async fn next_attempt(app: &TestApp, id: Uuid) -> chrono::DateTime<chrono::Utc> {
    let tenant = app.tenant_id().await;
    sqlx::query_scalar(
        "SELECT next_attempt_at FROM object_deletes WHERE tenant_id = $1 AND chunk_id = $2",
    )
    .bind(tenant)
    .bind(id)
    .fetch_one(app.owner_pool().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_save_queues_only_the_ids_it_dropped() {
    let app = TestApp::spawn().await;
    let old = three_chunk_file(&app, "/a.bin").await;
    let other = three_chunk_file(&app, "/b.bin").await;
    put_bytes(&app, "/a.bin", pattern(CHUNK + 1)).await;
    let new = chunk_ids(&app, "/a.bin").await;
    assert_eq!(
        queued(&app).await,
        old,
        "the old chunks, not {new:?} nor {other:?}"
    );
}

#[tokio::test]
async fn a_delete_without_history_queues_every_id() {
    let app = TestApp::spawn().await;
    let ids = three_chunk_file(&app, "/plain/a.bin").await;
    delete(&app, "/plain/a.bin").await;
    assert_eq!(queued(&app).await, ids);
    let tenant = app.tenant_id().await;
    let graced: bool = sqlx::query_scalar(
        "SELECT bool_and(next_attempt_at >= queued_at + make_interval(secs => $2))
         FROM object_deletes WHERE tenant_id = $1",
    )
    .bind(tenant)
    .bind(OBJECT_DELETE_GRACE.as_secs_f64() - 1.0)
    .fetch_one(app.owner_pool().await)
    .await
    .unwrap();
    assert!(graced, "each waits the grace");
}

#[tokio::test]
async fn the_worker_deletes_unused_ids_and_drops_rows_of_held_ones() {
    let app = TestApp::spawn().await;
    crate::history::policy::history_on(&app, "/docs", 30).await;
    let held = three_chunk_file(&app, "/docs/a.bin").await;
    put_bytes(&app, "/docs/a.bin", pattern(CHUNK + 1)).await;
    let unused = three_chunk_file(&app, "/plain/b.bin").await;
    delete(&app, "/plain/b.bin").await;
    let all: BTreeSet<Uuid> = held.union(&unused).copied().collect();
    assert_eq!(
        queued(&app).await,
        all,
        "the save and the delete queued theirs"
    );

    clock::age(&app, PAST_THE_GRACE_MINUTES).await;
    let pass = delete_pass(&app).await;
    assert_eq!(
        (pass.deleted, pass.held, pass.failed),
        (unused.len(), held.len(), 0),
        "{pass:?}"
    );
    assert_eq!(queued(&app).await, BTreeSet::new(), "every row settled");
    let objects = common::bucket::object_ids(&app).await;
    assert!(objects.is_superset(&held), "the version holds them");
    assert!(objects.is_disjoint(&unused), "no row holds them");
    common::bucket::assert_every_chunk_accounted_for(&app).await;
}

/// Two files share chunks; the first one's delete queued them. The worker claims them, then
/// the second file's delete (the last holder) re-queues them before the check: the check
/// finds them unused but their rows moved, so nothing is deleted and the rows stay, due
/// after the full grace for any read of the second file that started before its delete.
#[tokio::test]
async fn a_requeue_between_claim_and_check_keeps_the_object() {
    let app = TestApp::spawn().await;
    crate::history::policy::history_on(&app, "/docs", 30).await;
    let shared = three_chunk_file(&app, "/docs/a.bin").await;
    let at = crate::history::restore::latest(&app).await;
    copy_by_restore(&app, "/docs/a.bin", at, "/plain/b.bin").await;
    delete(&app, "/docs/a.bin").await;
    purge_history(&app, "/docs").await;
    clock::age(&app, PAST_THE_GRACE_MINUTES).await;
    let tenant = app.tenant_id().await;

    let claimed = claim_due_deletes(&app.state.db, tenant).await.unwrap();
    assert_eq!(ids_of(&claimed), shared);
    delete(&app, "/plain/b.bin").await;
    let unused = check_claimed(&app.state.db, tenant, &claimed)
        .await
        .unwrap();
    assert!(unused.is_empty(), "re-queued: {unused:?}");
    settle_claimed(&app.state.db, tenant, &claimed, &unused, HashMap::new())
        .await
        .unwrap();

    assert_eq!(queued(&app).await, shared, "the rows stay");
    assert!(common::bucket::object_ids(&app).await.is_superset(&shared));
    for id in &shared {
        let due_in = next_attempt(&app, *id).await - chrono::Utc::now();
        assert!(due_in.num_minutes() >= 55, "{id} due in {due_in}");
    }
    clock::age(&app, PAST_THE_GRACE_MINUTES).await;
    assert_eq!(delete_pass(&app).await.deleted, shared.len());
    common::bucket::assert_every_chunk_accounted_for(&app).await;
}

/// The check finds the claimed chunks held by the second file; that file's delete then
/// re-queues them before the settle: the settle drops only rows still at their claimed
/// time, so the re-queued rows stay and the objects are deleted after the grace.
#[tokio::test]
async fn a_requeue_between_check_and_settle_keeps_the_row() {
    let app = TestApp::spawn().await;
    crate::history::policy::history_on(&app, "/docs", 30).await;
    let shared = three_chunk_file(&app, "/docs/a.bin").await;
    let at = crate::history::restore::latest(&app).await;
    copy_by_restore(&app, "/docs/a.bin", at, "/plain/b.bin").await;
    delete(&app, "/docs/a.bin").await;
    purge_history(&app, "/docs").await;
    clock::age(&app, PAST_THE_GRACE_MINUTES).await;
    let tenant = app.tenant_id().await;

    let claimed = claim_due_deletes(&app.state.db, tenant).await.unwrap();
    assert_eq!(ids_of(&claimed), shared);
    let unused = check_claimed(&app.state.db, tenant, &claimed)
        .await
        .unwrap();
    assert!(unused.is_empty(), "/plain/b.bin holds them: {unused:?}");
    delete(&app, "/plain/b.bin").await;
    settle_claimed(&app.state.db, tenant, &claimed, &unused, HashMap::new())
        .await
        .unwrap();

    assert_eq!(queued(&app).await, shared, "the re-queued rows stay");
    assert!(common::bucket::object_ids(&app).await.is_superset(&shared));
    clock::age(&app, PAST_THE_GRACE_MINUTES).await;
    assert_eq!(delete_pass(&app).await.deleted, shared.len());
    assert!(common::bucket::object_ids(&app).await.is_disjoint(&shared));
    common::bucket::assert_every_chunk_accounted_for(&app).await;
}

#[tokio::test]
async fn the_check_with_no_tenant_set_deletes_nothing_and_logs_an_error() {
    let app = TestApp::spawn().await;
    let mut plain = app.state.db.pool().begin().await.unwrap();
    let claimed = [Claimed {
        id: Uuid::new_v4(),
        next_attempt_at: chrono::Utc::now(),
    }];
    let (_guard, logs) = common::logs::capture();
    let checked = check_claimed_on(&mut plain, &claimed).await;
    assert!(checked.is_err(), "{checked:?}");
    let text = logs.text();
    assert!(
        text.lines()
            .any(|line| line.contains("ERROR") && line.contains("no tenant set")),
        "{text}"
    );
}

fn ids_of(claimed: &[Claimed]) -> BTreeSet<Uuid> {
    claimed.iter().map(|row| row.id).collect()
}

/// Purges every version under `path`, so no version holds what the files there held.
async fn purge_history(app: &TestApp, path: &str) {
    let response = app
        .root()
        .request(
            reqwest::Method::POST,
            mindmount_proto::wire::routes::HISTORY_PURGE,
        )
        .json(&mindmount_proto::api::PurgeRequest {
            path: common::p(path),
            before: None,
            dry_run: false,
        })
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
}
