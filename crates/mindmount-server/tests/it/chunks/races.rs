//! Races between the writers that copy chunk ids, the removers that drop them, and the delete
//! worker (spec §2, "Done when": races). Each holds one transaction at a chosen point with a
//! lock a real writer takes, runs the other side, then lets go; every wait on another task
//! is bounded. Each ends with the chunks check finding nothing: no orphan, nothing missing.

use crate::blobs::{chunk_ids, queued};
use crate::common;
use crate::history::policy::history_on;
use crate::history::restore::{latest, request};
use crate::object_queue::{PAST_THE_GRACE_MINUTES, delete_pass};

use std::collections::BTreeSet;
use std::time::Duration;

use common::{Actor, TestApp, clock};
use mindmount_proto::api::{MoveRequest, RestoreResponse};
use mindmount_proto::wire::routes::RESTORE;
use mindmount_server::expiry::{ExpiryPass, run_expiry_pass};
use mindmount_server::store::advisory_locks::{LockClass, lock_class};
use reqwest::Method;
use uuid::Uuid;

use super::storage::{CHUNK, pattern, put_bytes};

/// How long a test waits for another task.
const WAIT: Duration = Duration::from_secs(20);
const DAY_MINUTES: i64 = 24 * 60;

async fn expire(app: &TestApp) -> ExpiryPass {
    let tenant = app.tenant_id().await;
    tokio::time::timeout(WAIT, run_expiry_pass(&app.state, tenant))
        .await
        .expect("an expiry pass never waits for a writer")
        .unwrap()
}

async fn read(app: &TestApp, path: &str) -> Vec<u8> {
    let response = app.root().get_file(path).await;
    assert_eq!(response.status(), 200, "{path}");
    response.bytes().await.unwrap().to_vec()
}

/// After the grace, the delete worker deletes no chunk a row holds.
async fn assert_worker_deletes_no_held_chunk(app: &TestApp) {
    clock::age(app, PAST_THE_GRACE_MINUTES).await;
    tokio::time::timeout(WAIT, delete_pass(app))
        .await
        .expect("a delete pass finishes");
    super::check::assert_check_finds_nothing(app).await;
}

/// A transaction of the app's tenant holding the lock of `folder`'s history rows, which a
/// write that starts or ends that folder's row takes after its node and version rows.
async fn hold_folder_lock(
    app: &TestApp,
    folder: &str,
) -> (sqlx::Transaction<'static, sqlx::Postgres>, i32) {
    let tenant = app.tenant_id().await;
    let mut holder = app.state.db.tenant_tx(tenant).await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    lock_class(&mut holder, LockClass::Folder, tenant, &[folder])
        .await
        .unwrap();
    (holder, pid)
}

async fn finished(
    task: tokio::task::JoinHandle<reqwest::Result<reqwest::Response>>,
) -> reqwest::Response {
    tokio::time::timeout(WAIT, task)
        .await
        .expect("the request finishes once the holder lets go")
        .unwrap()
        .unwrap()
}

/// An undelete holds its source version `FOR SHARE` and waits for a folder lock; expiry skips
/// that version, so the restore commits, and the version's later expiry queues chunks the
/// file now holds, which the worker keeps.
#[tokio::test]
async fn a_restore_racing_expiry_of_its_version_keeps_its_chunks() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 1).await;
    let body = pattern(2 * CHUNK + 5);
    put_bytes(&app, "/docs/sub/big.bin", body.clone()).await;
    let ids = chunk_ids(&app, "/docs/sub/big.bin").await;
    let first = latest(&app).await;
    assert!(
        app.root()
            .delete_file("/docs/sub/big.bin")
            .await
            .status()
            .is_success()
    );
    clock::age(&app, 2 * DAY_MINUTES).await;

    let (holder, pid) = hold_folder_lock(&app, "/docs/sub").await;
    let restore = tokio::spawn(
        app.root()
            .request(Method::POST, RESTORE)
            .json(&request("/docs/sub/big.bin", first))
            .send(),
    );
    tokio::time::timeout(WAIT, common::wait_until_blocked_by(&app, pid))
        .await
        .expect("the restore reaches the folder lock");
    let pass = expire(&app).await;
    assert_eq!(
        pass.removed, 1,
        "the delete version only: the restore holds its source"
    );
    holder.rollback().await.unwrap();
    let response = finished(restore).await;
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());

    assert_eq!(chunk_ids(&app, "/docs/sub/big.bin").await, ids);
    expire(&app).await;
    assert!(
        queued(&app).await.is_superset(&ids),
        "the source's expiry queued them"
    );
    assert_worker_deletes_no_held_chunk(&app).await;
    assert_eq!(read(&app, "/docs/sub/big.bin").await, body);
}

/// A folder restore holds its source versions `FOR SHARE` while it waits for a folder lock;
/// expiry skips them and the restored files keep their chunks.
#[tokio::test]
async fn a_folder_restore_racing_expiry_of_its_versions_keeps_their_chunks() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 1).await;
    let body = pattern(CHUNK + 3);
    put_bytes(&app, "/docs/f/sub/x.bin", body.clone()).await;
    let ids = chunk_ids(&app, "/docs/f/sub/x.bin").await;
    let then = latest(&app).await;
    assert!(
        app.root()
            .delete_file("/docs/f/sub/x.bin")
            .await
            .status()
            .is_success()
    );
    clock::age(&app, 2 * DAY_MINUTES).await;

    let (holder, pid) = hold_folder_lock(&app, "/docs/f/sub").await;
    let restore = tokio::spawn(
        app.root()
            .request(Method::POST, RESTORE)
            .json(&request("/docs/f", then))
            .send(),
    );
    tokio::time::timeout(WAIT, common::wait_until_blocked_by(&app, pid))
        .await
        .expect("the folder restore reaches the folder lock");
    let pass = expire(&app).await;
    assert_eq!(
        pass.removed, 1,
        "the delete version only: the restore holds its source"
    );
    holder.rollback().await.unwrap();
    let response = finished(restore).await;
    assert_eq!(response.status(), 200);
    let answer: RestoreResponse = response.json().await.unwrap();
    assert_eq!(answer.returned, [common::p("/docs/f/sub/x.bin")]);

    assert_eq!(chunk_ids(&app, "/docs/f/sub/x.bin").await, ids);
    expire(&app).await;
    assert_worker_deletes_no_held_chunk(&app).await;
    assert_eq!(read(&app, "/docs/f/sub/x.bin").await, body);
}

/// A file at `/plain/a.bin` whose only versions (its create and its move out of `/docs`)
/// hold its chunks and have expired, not yet removed; answers the chunk ids.
async fn file_with_expired_versions(app: &TestApp) -> BTreeSet<Uuid> {
    history_on(app, "/docs", 1).await;
    put_bytes(app, "/docs/a.bin", pattern(2 * CHUNK + 1)).await;
    let old = chunk_ids(app, "/docs/a.bin").await;
    let moved = MoveRequest {
        from: common::p("/docs/a.bin"),
        to: common::p("/plain/a.bin"),
        overwrite: false,
        target_if_match: None,
        executable: None,
    };
    assert!(app.root().move_path(&moved).await.status().is_success());
    clock::age(app, 2 * DAY_MINUTES).await;
    old
}

/// New content for `/plain/a.bin`, saved as a full upload: it drops every old chunk.
async fn save(app: &TestApp) -> Vec<u8> {
    let new: Vec<u8> = pattern(CHUNK + 7).into_iter().rev().collect();
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url("/plain/a.bin"))
        .body(new.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    new
}

/// Once nothing holds the old chunks, the worker deletes them, and nothing else.
async fn assert_old_chunks_go(app: &TestApp, old: &BTreeSet<Uuid>) {
    expire(app).await;
    assert_worker_deletes_no_held_chunk(app).await;
    assert!(
        common::bucket::object_ids(app).await.is_disjoint(old),
        "nothing holds the old chunks any more"
    );
    common::bucket::assert_every_chunk_accounted_for(app).await;
}

/// Expiry first: it removes the versions and queues their chunks, which the live file still
/// holds; a worker pass then keeps them (the file holds them), drops their rows, and the save
/// after it queues them again.
#[tokio::test]
async fn expiry_before_a_save_deletes_no_held_chunk() {
    let app = TestApp::spawn().await;
    let old = file_with_expired_versions(&app).await;
    assert_eq!(expire(&app).await.removed, 2);
    assert_eq!(
        queued(&app).await,
        old,
        "queued while the live file holds them"
    );
    clock::age(&app, PAST_THE_GRACE_MINUTES).await;
    let pass = tokio::time::timeout(WAIT, delete_pass(&app))
        .await
        .expect("a delete pass finishes");
    assert_eq!((pass.deleted, pass.held), (0, old.len()), "{pass:?}");
    assert!(common::bucket::object_ids(&app).await.is_superset(&old));

    let new = save(&app).await;
    assert_eq!(read(&app, "/plain/a.bin").await, new);
    assert_old_chunks_go(&app, &old).await;
}

/// The save first: it queues the old chunks, which the expired versions still hold; a worker
/// pass then keeps them, and the expiry after it queues them again.
#[tokio::test]
async fn a_save_before_expiry_deletes_no_held_chunk() {
    let app = TestApp::spawn().await;
    let old = file_with_expired_versions(&app).await;
    let new = save(&app).await;
    assert_eq!(
        queued(&app).await,
        old,
        "queued while the versions hold them"
    );
    clock::age(&app, PAST_THE_GRACE_MINUTES).await;
    let pass = tokio::time::timeout(WAIT, delete_pass(&app))
        .await
        .expect("a delete pass finishes");
    assert_eq!((pass.deleted, pass.held), (0, old.len()), "{pass:?}");
    assert!(common::bucket::object_ids(&app).await.is_superset(&old));

    assert_eq!(expire(&app).await.removed, 2);
    assert_eq!(read(&app, "/plain/a.bin").await, new);
    assert_old_chunks_go(&app, &old).await;
}

/// Expiry while a save holds the file's row (a side transaction holds it `FOR UPDATE`, as the
/// save's own transaction does): expiry skips the file's versions rather than wait, the save
/// then runs, and the next expiry removes them; the worker deletes no chunk a row holds.
#[tokio::test]
async fn expiry_racing_a_save_deletes_no_held_chunk() {
    let app = TestApp::spawn().await;
    let old = file_with_expired_versions(&app).await;
    let tenant = app.tenant_id().await;
    let mut saver = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("SELECT 1 FROM nodes WHERE tenant_id = $1 AND path = '/plain/a.bin' FOR UPDATE")
        .bind(tenant)
        .execute(&mut *saver)
        .await
        .unwrap();
    assert_eq!(
        expire(&app).await.removed,
        0,
        "the held file's versions are skipped"
    );
    saver.rollback().await.unwrap();

    let new = save(&app).await;
    assert_worker_deletes_no_held_chunk(&app).await;
    assert!(
        common::bucket::object_ids(&app).await.is_superset(&old),
        "the versions hold them"
    );
    assert_eq!(read(&app, "/plain/a.bin").await, new);
    assert_old_chunks_go(&app, &old).await;
}

/// A save queues the chunks the file dropped, which its version still holds; a restore of
/// that version right after copies them back, with no guard against queued chunks, and the
/// worker keeps them.
#[tokio::test]
async fn a_restore_right_after_a_save_succeeds() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    let first = pattern(2 * CHUNK + 9);
    put_bytes(&app, "/docs/a.bin", first.clone()).await;
    let ids = chunk_ids(&app, "/docs/a.bin").await;
    let created = latest(&app).await;
    put_bytes(&app, "/docs/a.bin", pattern(CHUNK)).await;
    assert_eq!(
        queued(&app).await,
        ids,
        "the save queued the chunks its version holds"
    );

    let response = app
        .root()
        .request(Method::POST, RESTORE)
        .json(&request("/docs/a.bin", created))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    assert_eq!(chunk_ids(&app, "/docs/a.bin").await, ids);
    assert_worker_deletes_no_held_chunk(&app).await;
    assert!(common::bucket::object_ids(&app).await.is_superset(&ids));
    assert_eq!(read(&app, "/docs/a.bin").await, first);
}

/// A download of a version streams after its read's snapshot ended; the version expires and
/// its chunks are queued meanwhile, and the grace keeps them until the download completes.
#[tokio::test]
async fn a_download_started_before_its_version_expires_completes() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 1).await;
    let old = pattern(2 * CHUNK + 11);
    put_bytes(&app, "/docs/big.bin", old.clone()).await;
    let ids = chunk_ids(&app, "/docs/big.bin").await;
    let first = latest(&app).await;
    put_bytes(&app, "/docs/big.bin", pattern(CHUNK)).await;

    let mut download = app
        .root()
        .request(Method::GET, &Actor::file_url("/docs/big.bin"))
        .query(&[("at", first.to_string())])
        .send()
        .await
        .unwrap();
    assert_eq!(download.status(), 200);
    let mut received = tokio::time::timeout(WAIT, download.chunk())
        .await
        .expect("the first bytes arrive")
        .unwrap()
        .expect("the body has bytes")
        .to_vec();

    clock::age(&app, 2 * DAY_MINUTES).await;
    assert_eq!(
        expire(&app).await.removed,
        1,
        "the version the download reads"
    );
    assert!(queued(&app).await.is_superset(&ids));
    let pass = tokio::time::timeout(WAIT, delete_pass(&app))
        .await
        .expect("a delete pass finishes");
    assert_eq!(pass.deleted, 0, "within the grace: {pass:?}");

    while let Some(bytes) = tokio::time::timeout(WAIT, download.chunk())
        .await
        .expect("the download goes on")
        .unwrap()
    {
        received.extend_from_slice(&bytes);
    }
    assert_eq!(received, old, "the download completes");
    super::check::assert_check_finds_nothing(&app).await;
}
