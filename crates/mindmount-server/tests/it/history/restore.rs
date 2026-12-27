//! File restore (spec 9): the content a file had at a moment is written back as a new
//! `restore` version; history is never rewritten. A deleted file comes back as itself, with
//! its node id; a live file restored elsewhere is a copy with a new node. The restored file
//! reuses the version's S3 key or copies its inline bytes, so a restore never calls S3, and
//! its source version is locked against expiry and purge while it adds the key reference.
//!
//! "spec" names `docs/specs/2026-11-13-file-history.md`; "spec N" is its design section N.

use std::collections::BTreeSet;
use std::time::Duration;

use mindmount_proto::api::{
    ChangesResponse, MoveRequest, RestoreRequest, RestoreResponse, VersionsResponse,
};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{ChangeId, NodeId};
use mindmount_proto::types::{ChangeOp, EntryMeta};
use mindmount_proto::wire::At;
use mindmount_proto::wire::routes::{RESTORE, TENANT_SETTINGS, VERSIONS};
use mindmount_server::expiry::{
    EXPIRED_VERSIONS_SQL, ExpiryPass, LOCK_VERSIONS_SQL, run_expiry_pass,
};
use mindmount_server::store::object_queue::queue_dropped;
use reqwest::Method;

use super::invariant::{self, Model};
use super::policy::{history_off, history_on};
use super::write::{delete, kinds, large, pointer, same_minute, seed, versions_at};
use crate::blobs::{chunk_ids, queued};
use crate::common::{self, Actor, TestApp, assert_refused, bucket, clock, p, stored_content};
use crate::folders::delete_folder;
use crate::object_queue::{PAST_THE_GRACE_MINUTES, delete_pass};

const DAY_MINUTES: i64 = 24 * 60;
/// How long a test waits for a request or a pass it expects to finish.
const FINISH_LIMIT: Duration = Duration::from_secs(20);
/// What a non-admin needs to restore: write, and old content.
const RESTORER: &str = "fs:read fs:write fs:versions";

/// The tenant's newest change: the moment right after the last step.
pub(crate) async fn latest(app: &TestApp) -> i64 {
    let tenant = app.tenant_id().await;
    sqlx::query_scalar("SELECT max(id) FROM changes WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(app.owner_pool().await)
        .await
        .unwrap()
}

/// Two saves a test means as two versions: the next save starts a new minute.
pub(crate) async fn next_minute(app: &TestApp) {
    clock::age(app, 2).await;
    invariant::check(app, None).await;
}

pub(crate) fn request(path: &str, at: i64) -> RestoreRequest {
    RestoreRequest {
        path: p(path),
        at: At::Change(ChangeId::new(at)),
        to: None,
        overwrite: false,
        if_match: None,
        if_unchanged_since: None,
    }
}

async fn post(actor: &Actor<'_>, body: &RestoreRequest) -> reqwest::Response {
    actor
        .request(Method::POST, RESTORE)
        .json(body)
        .send()
        .await
        .unwrap()
}

/// Restores as root; it must succeed. Then checks the invariant.
pub(crate) async fn restore(app: &TestApp, body: &RestoreRequest) -> RestoreResponse {
    let response = post(&app.root(), body).await;
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    invariant::check(app, None).await;
    serde_json::from_str(&text).unwrap()
}

fn paths(list: &[&str]) -> Vec<mindmount_proto::path::FsPath> {
    list.iter().map(|path| p(path)).collect()
}

async fn body(app: &TestApp, path: &str) -> Vec<u8> {
    let response = app.root().get_file(path).await;
    assert_eq!(response.status(), 200, "{path}");
    response.bytes().await.unwrap().to_vec()
}

async fn entry(app: &TestApp, path: &str) -> EntryMeta {
    let response = app.root().stat(path).await;
    assert_eq!(response.status(), 200, "{path}");
    response.json().await.unwrap()
}

async fn node_id(app: &TestApp, path: &str) -> NodeId {
    entry(app, path).await.node_id.unwrap()
}

async fn changes_of(app: &TestApp, path: &str) -> ChangesResponse {
    let response = app
        .root()
        .request(Method::GET, "/v1/changes")
        .query(&[("path", path)])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

async fn versions_of_node(app: &TestApp, node: NodeId) -> VersionsResponse {
    let response = app
        .root()
        .request(Method::GET, VERSIONS)
        .query(&[("node_id", node.to_string())])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

async fn set_inline_limit(app: &TestApp, bytes: usize) {
    let response = app
        .root()
        .request(Method::PUT, TENANT_SETTINGS)
        .json(&serde_json::json!({ "inline_max_bytes": bytes }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

/// Runs one expiry pass, which never waits for a writer, then checks the invariant.
async fn expire(app: &TestApp) -> ExpiryPass {
    let tenant = app.tenant_id().await;
    let pass = tokio::time::timeout(FINISH_LIMIT, run_expiry_pass(&app.state, tenant))
        .await
        .expect("the pass never waits for a writer")
        .unwrap();
    invariant::check(app, None).await;
    pass
}

async fn age_days(app: &TestApp, days: i64) {
    clock::age(app, days * DAY_MINUTES).await;
    invariant::check(app, None).await;
}

/// The start change of the file's version at `path` of `kind`.
pub(crate) async fn version_of_kind(app: &TestApp, path: &str, kind: &str) -> i64 {
    versions_at(app, path)
        .await
        .into_iter()
        .find(|version| version.kind == kind)
        .unwrap_or_else(|| panic!("{path} has no {kind} version"))
        .change_id
}

#[tokio::test]
async fn restoring_an_old_version_makes_a_new_restore_version() {
    let app = TestApp::spawn().await;
    let mut model = Model::default();
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    let first = latest(&app).await;
    next_minute(&app).await;
    seed(&app, "/docs/a.md", "two").await;
    let before = latest(&app).await;

    let answer = restore(&app, &request("/docs/a.md", first)).await;
    assert_eq!(answer.written, paths(&["/docs/a.md"]));
    assert!(answer.returned.is_empty() && answer.deleted.is_empty());
    assert_eq!(body(&app, "/docs/a.md").await, b"one");
    let versions = versions_at(&app, "/docs/a.md").await;
    assert_eq!(kinds(&versions), ["create", "save", "restore"]);
    assert_eq!(
        pointer(&app, "/docs/a.md").await,
        Some(versions[2].change_id)
    );
    assert_eq!(
        changes_of(&app, "/docs/a.md").await.changes[0].op,
        ChangeOp::Restore
    );

    model.holds("/docs/a.md", first, "one");
    model.holds("/docs/a.md", before, "two");
    model.holds("/docs/a.md", latest(&app).await, "one");
    invariant::check(&app, Some(&model)).await;
}

#[tokio::test]
async fn a_save_never_merges_into_a_restore() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    let first = latest(&app).await;
    next_minute(&app).await;
    seed(&app, "/docs/a.md", "two").await;
    same_minute(&app).await;
    restore(&app, &request("/docs/a.md", first)).await;
    seed(&app, "/docs/a.md", "three").await;
    let versions = versions_at(&app, "/docs/a.md").await;
    assert_eq!(kinds(&versions), ["create", "save", "restore", "save"]);
    assert_eq!(versions[2].content.as_deref(), Some(&b"one"[..]));
}

#[tokio::test]
async fn a_restored_inline_version_stays_inline_after_the_limit_shrinks() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "hello world").await;
    let binary = [0u8, 1, 2, 3, 4, 5, 6, 7];
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url("/docs/b.bin"))
        .body(binary.to_vec())
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    invariant::check(&app, None).await;
    let first = latest(&app).await;
    next_minute(&app).await;
    seed(&app, "/docs/a.md", "x").await;
    seed(&app, "/docs/b.bin", "y").await;
    set_inline_limit(&app, 4).await;

    restore(&app, &request("/docs/a.md", first)).await;
    restore(&app, &request("/docs/b.bin", first)).await;
    let text = stored_content(&app, "/docs/a.md").await;
    assert_eq!(text.text.as_deref(), Some("hello world"));
    assert!(!text.in_object_storage);
    let bytes = stored_content(&app, "/docs/b.bin").await;
    assert_eq!(
        bytes.bytes.as_deref(),
        Some(&binary[..]),
        "the upload rule: not text"
    );
    assert!(bytes.text.is_none() && !bytes.in_object_storage);
    assert!(bucket::objects(&app).await.is_empty(), "no S3 call");
}

#[tokio::test]
async fn a_deleted_file_returns_with_its_node_id_and_history_continues() {
    let app = TestApp::spawn().await;
    let mut model = Model::default();
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    let old = entry(&app, "/docs/a.md").await;
    let first = latest(&app).await;
    delete(&app, "/docs/a.md").await;
    let deleted = latest(&app).await;

    let answer = restore(&app, &request("/docs/a.md", first)).await;
    assert_eq!(answer.returned, paths(&["/docs/a.md"]));
    assert!(answer.written.is_empty());
    let back = entry(&app, "/docs/a.md").await;
    assert_eq!(back.node_id, old.node_id, "the same file");
    assert_ne!(
        back.etag, old.etag,
        "an old tag never names the restored file"
    );
    assert_eq!(body(&app, "/docs/a.md").await, b"one");
    let history = versions_of_node(&app, old.node_id.unwrap()).await;
    let ops: Vec<ChangeOp> = history.versions.iter().map(|v| v.op).collect();
    assert_eq!(ops, [ChangeOp::Restore, ChangeOp::Delete, ChangeOp::Create]);

    model.holds("/docs/a.md", first, "one");
    model.ended("/docs/a.md", deleted);
    model.holds("/docs/a.md", latest(&app).await, "one");
    invariant::check(&app, Some(&model)).await;

    seed(&app, "/docs/a.md", "two").await;
    assert_eq!(
        kinds(&versions_at(&app, "/docs/a.md").await),
        ["create", "delete", "restore", "save"]
    );
}

#[tokio::test]
async fn a_restore_to_another_path_of_a_live_file_is_a_copy_with_a_new_node() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    let first = latest(&app).await;
    let source = version_of_kind(&app, "/docs/a.md", "create").await;
    next_minute(&app).await;
    seed(&app, "/docs/a.md", "two").await;

    let mut body_to = request("/docs/a.md", first);
    body_to.to = Some(p("/docs/b.md"));
    let answer = restore(&app, &body_to).await;
    assert_eq!(answer.written, paths(&["/docs/b.md"]));
    assert_eq!(body(&app, "/docs/a.md").await, b"two");
    assert_eq!(body(&app, "/docs/b.md").await, b"one");
    let original = node_id(&app, "/docs/a.md").await;
    assert_ne!(node_id(&app, "/docs/b.md").await, original);
    assert_eq!(kinds(&versions_at(&app, "/docs/b.md").await), ["restore"]);
    let log = changes_of(&app, "/docs/b.md").await;
    assert_eq!(log.changes[0].op, ChangeOp::Restore);
    let context = log.changes[0].context.as_ref().expect("names its source");
    assert_eq!(context["source_node_id"], original.to_string());
    assert_eq!(context["source_change_id"], source);
}

#[tokio::test]
async fn a_taken_path_is_a_conflict_without_to_or_overwrite() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    let old = node_id(&app, "/docs/a.md").await;
    let first = latest(&app).await;
    delete(&app, "/docs/a.md").await;
    seed(&app, "/docs/a.md", "new").await;
    let occupant = node_id(&app, "/docs/a.md").await;

    let refused = post(&app.root(), &request("/docs/a.md", first)).await;
    assert_refused(refused, 409, ErrorCode::AlreadyExists).await;
    invariant::check(&app, None).await;

    let mut overwrite = request("/docs/a.md", first);
    overwrite.overwrite = true;
    let answer = restore(&app, &overwrite).await;
    assert_eq!(answer.written, paths(&["/docs/a.md"]));
    assert_eq!(body(&app, "/docs/a.md").await, b"one");
    assert_eq!(
        node_id(&app, "/docs/a.md").await,
        occupant,
        "the occupant is written"
    );

    let mut elsewhere = request("/docs/a.md", first);
    elsewhere.to = Some(p("/docs/c.md"));
    let answer = restore(&app, &elsewhere).await;
    assert_eq!(answer.returned, paths(&["/docs/c.md"]));
    assert_eq!(
        node_id(&app, "/docs/c.md").await,
        old,
        "the deleted file comes back"
    );
}

#[tokio::test]
async fn if_match_guards_the_destination() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    let stale = app
        .root()
        .seed_text("/docs/a.md", "one")
        .await
        .etag
        .unwrap();
    invariant::check(&app, None).await;
    let first = latest(&app).await;
    next_minute(&app).await;
    let current = app
        .root()
        .seed_text("/docs/a.md", "two")
        .await
        .etag
        .unwrap();
    invariant::check(&app, None).await;

    let mut guarded = request("/docs/a.md", first);
    guarded.if_match = Some(stale);
    let refused = post(&app.root(), &guarded).await;
    assert_refused(refused, 412, ErrorCode::VersionConflict).await;
    assert_eq!(body(&app, "/docs/a.md").await, b"two");

    let mut both = request("/docs/a.md", first);
    both.if_match = Some(current.clone());
    both.if_unchanged_since = Some(ChangeId::new(first));
    assert_refused(
        post(&app.root(), &both).await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;

    let mut since = request("/docs/a.md", first);
    since.if_unchanged_since = Some(ChangeId::new(first));
    let refused = post(&app.root(), &since).await;
    assert_refused(refused, 412, ErrorCode::VersionConflict).await;

    guarded.if_match = Some(current);
    restore(&app, &guarded).await;
    assert_eq!(body(&app, "/docs/a.md").await, b"one");

    let mut unchanged = request("/docs/a.md", first);
    unchanged.if_unchanged_since = Some(ChangeId::new(latest(&app).await));
    restore(&app, &unchanged).await;
}

#[tokio::test]
async fn restoring_a_deleted_large_file_reuses_the_versions_chunks() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 1).await;
    large(&app, "/docs/big.bin", 1).await;
    let ids = chunk_ids(&app, "/docs/big.bin").await;
    let first = latest(&app).await;
    delete(&app, "/docs/big.bin").await;
    let objects = bucket::objects(&app).await;

    restore(&app, &request("/docs/big.bin", first)).await;
    assert_eq!(
        chunk_ids(&app, "/docs/big.bin").await,
        ids,
        "the same chunks"
    );
    assert_eq!(bucket::objects(&app).await, objects, "no copy");
    let restored = versions_at(&app, "/docs/big.bin").await;
    assert_eq!(restored.last().unwrap().chunk_set(), Some(ids.clone()));

    age_days(&app, 2).await;
    let pass = expire(&app).await;
    assert_eq!(pass.removed, 2, "the create and the delete version");
    assert_eq!(
        kinds(&versions_at(&app, "/docs/big.bin").await),
        ["restore"]
    );
    assert_worker_keeps(&app, &ids).await;
    assert_eq!(body(&app, "/docs/big.bin").await.first(), Some(&1));
}

/// The delete worker, run once the queue is past its grace, deletes none of `ids`: a row
/// holds each of them.
async fn assert_worker_keeps(app: &TestApp, ids: &BTreeSet<uuid::Uuid>) {
    clock::age(app, PAST_THE_GRACE_MINUTES).await;
    delete_pass(app).await;
    assert!(queued(app).await.is_disjoint(ids));
    assert!(bucket::object_ids(app).await.is_superset(ids));
    bucket::assert_every_chunk_accounted_for(app).await;
}

#[tokio::test]
async fn a_restore_to_another_path_shares_the_chunks_between_two_files() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    large(&app, "/docs/a.bin", 1).await;
    let ids = chunk_ids(&app, "/docs/a.bin").await;
    let first = latest(&app).await;

    for to in ["/docs/b.bin", "/plain/c.bin"] {
        let mut copy = request("/docs/a.bin", first);
        copy.to = Some(p(to));
        restore(&app, &copy).await;
        assert_eq!(chunk_ids(&app, to).await, ids);
    }
    delete(&app, "/plain/c.bin").await;
    assert_eq!(
        queued(&app).await,
        ids,
        "queued, though a.bin and its versions hold them"
    );
    assert_worker_keeps(&app, &ids).await;
    delete(&app, "/docs/b.bin").await;
    assert_worker_keeps(&app, &ids).await;
    assert_eq!(body(&app, "/docs/a.bin").await.first(), Some(&1));
}

/// An expiry of the source holds its row and queues its chunks; the restore waits for the
/// row, then finds the source gone. (A restore that holds its source first is in
/// `chunks::races`.)
#[tokio::test]
async fn a_restore_whose_source_expires_first_is_not_found() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    history_on(&app, "/docs", 1).await;
    large(&app, "/docs/big.bin", 1).await;
    let ids = chunk_ids(&app, "/docs/big.bin").await;
    let source = version_of_kind(&app, "/docs/big.bin", "create").await;
    delete(&app, "/docs/big.bin").await;
    let gone_at = latest(&app).await;

    let mut owner = app.state.db.tenant_tx(tenant).await.unwrap();
    let owner_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *owner)
        .await
        .unwrap();
    let dropped: Option<Vec<uuid::Uuid>> = sqlx::query_scalar(
        "DELETE FROM versions WHERE tenant_id = $1 AND change_id = $2 RETURNING chunk_ids",
    )
    .bind(tenant)
    .bind(source)
    .fetch_one(&mut *owner)
    .await
    .unwrap();
    queue_dropped(&mut owner, tenant, &dropped.unwrap_or_default())
        .await
        .unwrap();
    let waiting = tokio::spawn(
        app.root()
            .request(Method::POST, RESTORE)
            .json(&request("/docs/big.bin", gone_at - 1))
            .send(),
    );
    common::wait_until_blocked_by(&app, owner_pid).await;
    assert!(
        !waiting.is_finished(),
        "the restore waits for the source row"
    );
    owner.commit().await.unwrap();
    let response = tokio::time::timeout(FINISH_LIMIT, waiting)
        .await
        .expect("the restore finishes once the source row is free")
        .unwrap()
        .unwrap();
    assert_refused(response, 404, ErrorCode::NotFound).await;
    assert_eq!(queued(&app).await, ids);
    assert_eq!(app.root().get_file("/docs/big.bin").await.status(), 404);
    invariant::check(&app, None).await;
}

#[tokio::test]
async fn an_undelete_between_expirys_read_and_its_lock_keeps_the_files_versions() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    history_on(&app, "/docs", 1).await;
    seed(&app, "/docs/a.md", "one").await;
    let first = latest(&app).await;
    delete(&app, "/docs/a.md").await;
    age_days(&app, 2).await;

    // Expiry reads its batch while the file is gone: no node lock is needed for it.
    let mut pass = app.state.db.tenant_tx(tenant).await.unwrap();
    let candidates: Vec<(i64, uuid::Uuid, bool)> = sqlx::query_as(EXPIRED_VERSIONS_SQL)
        .bind(tenant)
        .bind(1_000_i64)
        .fetch_all(&mut *pass)
        .await
        .unwrap();
    assert_eq!(candidates.len(), 2);
    assert!(candidates.iter().all(|(_, _, live)| !live));

    // The file comes back before the pass locks the versions.
    restore(&app, &request("/docs/a.md", first)).await;
    let ids: Vec<i64> = candidates.iter().map(|(id, _, _)| *id).collect();
    let no_locked_nodes: Vec<uuid::Uuid> = Vec::new();
    let held: Vec<i64> = sqlx::query_scalar(LOCK_VERSIONS_SQL)
        .bind(tenant)
        .bind(&ids)
        .bind(&no_locked_nodes)
        .fetch_all(&mut *pass)
        .await
        .unwrap();
    assert!(
        held.is_empty(),
        "a file that exists again needs its node lock first"
    );
    pass.rollback().await.unwrap();

    let removed = expire(&app).await;
    assert_eq!(
        removed.removed, 2,
        "the next pass takes them under the node lock"
    );
    assert_eq!(kinds(&versions_at(&app, "/docs/a.md").await), ["restore"]);
    assert_eq!(body(&app, "/docs/a.md").await, b"one");
}

#[tokio::test]
async fn a_restore_with_the_live_hash_makes_no_version() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    let first = latest(&app).await;
    next_minute(&app).await;
    seed(&app, "/docs/a.md", "two").await;
    next_minute(&app).await;
    seed(&app, "/docs/a.md", "one").await;
    let before = versions_at(&app, "/docs/a.md").await.len();

    restore(&app, &request("/docs/a.md", first)).await;
    assert_eq!(versions_at(&app, "/docs/a.md").await.len(), before);
    assert_eq!(body(&app, "/docs/a.md").await, b"one");
}

#[tokio::test]
async fn restore_needs_fs_versions_fs_write_and_read_on_the_source() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    app.restrict("/secret", "bob").await;
    seed(&app, "/secret/s.md", "hidden").await;
    app.db_make_carrier("/ro", &[("user", "alice", true, false)])
        .await;
    let first = latest(&app).await;

    for scope in [
        "fs:read fs:write",
        "fs:read fs:versions",
        "fs:read fs:history fs:write",
    ] {
        let actor = app.user("alice").scope(scope);
        let refused = post(&actor, &request("/docs/a.md", first)).await;
        assert_refused(refused, 403, ErrorCode::Forbidden).await;
    }
    let alice = app.user("alice").scope(RESTORER);
    let mut hidden = request("/secret/s.md", first);
    hidden.to = Some(p("/docs/s.md"));
    assert_refused(post(&alice, &hidden).await, 404, ErrorCode::NotFound).await;

    let mut read_only = request("/docs/a.md", first);
    read_only.to = Some(p("/ro/a.md"));
    let refused = post(&alice, &read_only).await.status();
    let put = alice.put_text("/ro/a.md", "x").await.status();
    assert!(refused.is_client_error());
    assert_eq!(refused, put, "a restore needs write access as a write does");

    let answer = post(&alice, &request("/docs/a.md", first)).await;
    assert_eq!(answer.status(), 200);
    invariant::check(&app, None).await;
}

#[tokio::test]
async fn nothing_at_that_moment_is_not_found() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    let before = latest(&app).await;
    seed(&app, "/docs/a.md", "one").await;

    let refused = post(&app.root(), &request("/docs/a.md", before)).await;
    let error = assert_refused(refused, 404, ErrorCode::NotFound).await;
    assert!(
        error.message.contains("at that moment"),
        "{}",
        error.message
    );
    let never = post(&app.root(), &request("/docs/never.md", latest(&app).await)).await;
    assert_refused(never, 404, ErrorCode::NotFound).await;
    invariant::check(&app, None).await;
}

#[tokio::test]
async fn if_unchanged_since_sees_a_move_away_from_the_destination() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    let first = latest(&app).await;
    let moved = app
        .root()
        .move_path(&MoveRequest {
            from: p("/docs/a.md"),
            to: p("/docs/z.md"),
            overwrite: false,
            target_if_match: None,
            executable: None,
        })
        .await;
    assert_eq!(moved.status(), 200);
    invariant::check(&app, None).await;

    let mut since = request("/docs/a.md", first);
    since.if_unchanged_since = Some(ChangeId::new(first));
    let refused = post(&app.root(), &since).await;
    assert_refused(refused, 412, ErrorCode::VersionConflict).await;
    invariant::check(&app, None).await;
}

/// How many statements wait on a lock `blocker_pid` holds.
async fn blocked_by(app: &TestApp, blocker_pid: i32) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
    )
    .bind(blocker_pid)
    .fetch_one(app.state.db.pool())
    .await
    .unwrap()
}

/// A save of the live source holds its node row, then updates the version a copy restores.
/// The restore locks the source's row first, so it waits rather than holding the version the
/// save then waits for.
#[tokio::test]
async fn a_copy_restore_waits_for_a_save_of_its_live_source() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    history_on(&app, "/docs", 30).await;
    large(&app, "/docs/a.bin", 1).await;
    let ids = chunk_ids(&app, "/docs/a.bin").await;
    let first = latest(&app).await;
    let source = version_of_kind(&app, "/docs/a.bin", "create").await;
    let node = node_id(&app, "/docs/a.bin").await;

    let mut saver = app.state.db.tenant_tx(tenant).await.unwrap();
    let saver_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *saver)
        .await
        .unwrap();
    sqlx::query("SELECT 1 FROM nodes WHERE tenant_id = $1 AND id = $2 FOR UPDATE")
        .bind(tenant)
        .bind(node)
        .execute(&mut *saver)
        .await
        .unwrap();
    let mut copy = request("/docs/a.bin", first);
    copy.to = Some(p("/docs/b.bin"));
    let waiting = tokio::spawn(app.root().request(Method::POST, RESTORE).json(&copy).send());
    common::wait_until_blocked_by(&app, saver_pid).await;
    let updated = tokio::time::timeout(
        FINISH_LIMIT,
        sqlx::query(
            "UPDATE versions SET updated_at = now() WHERE tenant_id = $1 AND change_id = $2",
        )
        .bind(tenant)
        .bind(source)
        .execute(&mut *saver),
    )
    .await
    .expect("the save's version update does not wait for the restore");
    updated.expect("no deadlock");
    saver.commit().await.unwrap();

    let response = tokio::time::timeout(FINISH_LIMIT, waiting)
        .await
        .expect("the restore finishes once the save commits")
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    invariant::check(&app, None).await;
    assert_eq!(chunk_ids(&app, "/docs/b.bin").await, ids);
}

/// Two restores bring one deleted file back at two paths at once: one returns it, the other
/// finds its id taken and answers `already_exists`.
#[tokio::test]
async fn two_concurrent_undeletes_of_one_file_return_it_once() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    history_on(&app, "/docs", 30).await;
    large(&app, "/docs/a.bin", 1).await;
    let first = latest(&app).await;
    let source = version_of_kind(&app, "/docs/a.bin", "create").await;
    delete(&app, "/docs/a.bin").await;

    // Both decide on an undelete, then wait for their source version, which the holder has.
    let mut holder = app.state.db.tenant_tx(tenant).await.unwrap();
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    sqlx::query("SELECT 1 FROM versions WHERE tenant_id = $1 AND change_id = $2 FOR UPDATE")
        .bind(tenant)
        .bind(source)
        .execute(&mut *holder)
        .await
        .unwrap();
    let send = |to: &str| {
        let mut body = request("/docs/a.bin", first);
        body.to = Some(p(to));
        tokio::spawn(app.root().request(Method::POST, RESTORE).json(&body).send())
    };
    let x = send("/docs/x.bin");
    let y = send("/docs/y.bin");
    common::wait_until("both restores waiting", async || {
        (blocked_by(&app, holder_pid).await >= 2).then_some(())
    })
    .await;
    holder.rollback().await.unwrap();

    let mut statuses = Vec::new();
    for task in [x, y] {
        let response = tokio::time::timeout(FINISH_LIMIT, task)
            .await
            .expect("each restore finishes")
            .unwrap()
            .unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        if status == 409 {
            assert!(text.contains("already_exists"), "{text}");
        }
        statuses.push(status);
    }
    statuses.sort();
    assert_eq!(statuses, [200, 409]);
    invariant::check(&app, None).await;
}

// Folder restore (spec 9, "Folder"): one transaction, all or nothing, back to the folder's
// point-in-time view; nothing without a version is replaced or deleted.

/// A restore of `body` refused with `status` and `code`; then checks the invariant.
async fn refused(app: &TestApp, body: &RestoreRequest, status: u16, code: ErrorCode) -> String {
    let error = assert_refused(post(&app.root(), body).await, status, code).await;
    invariant::check(app, None).await;
    error.message
}

/// Moves `from` to `to` as root, then checks the invariant.
async fn move_file(app: &TestApp, from: &str, to: &str) {
    let body = MoveRequest {
        from: p(from),
        to: p(to),
        overwrite: false,
        target_if_match: None,
        executable: None,
    };
    assert_eq!(app.root().move_path(&body).await.status(), 200);
    invariant::check(app, None).await;
}

async fn missing(app: &TestApp, path: &str) {
    let response = app.root().stat(path).await;
    assert_eq!(response.status(), 404, "{path}");
}

#[tokio::test]
async fn a_folder_returns_to_its_view_exactly() {
    let app = TestApp::spawn().await;
    let mut model = Model::default();
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "a1").await;
    seed(&app, "/docs/same.md", "same").await;
    seed(&app, "/docs/sub/b.md", "b1").await;
    seed(&app, "/docs/c.md", "c1").await;
    seed(&app, "/docs/m.md", "m1").await;
    let moved = node_id(&app, "/docs/m.md").await;
    let deleted_b = node_id(&app, "/docs/sub/b.md").await;
    let then = latest(&app).await;
    next_minute(&app).await;
    seed(&app, "/docs/a.md", "a2").await;
    delete(&app, "/docs/sub/b.md").await;
    move_file(&app, "/docs/c.md", "/elsewhere/c.md").await;
    move_file(&app, "/docs/m.md", "/docs/sub2/m.md").await;
    seed(&app, "/docs/new.md", "new").await;

    let answer = restore(&app, &request("/docs", then)).await;
    assert_eq!(answer.written, paths(&["/docs/a.md"]));
    assert_eq!(
        answer.returned,
        paths(&["/docs/c.md", "/docs/m.md", "/docs/sub/b.md"])
    );
    assert_eq!(answer.deleted, paths(&["/docs/new.md", "/docs/sub2/m.md"]));
    for (path, content) in [
        ("/docs/a.md", "a1"),
        ("/docs/same.md", "same"),
        ("/docs/sub/b.md", "b1"),
        ("/docs/c.md", "c1"),
        ("/docs/m.md", "m1"),
        ("/elsewhere/c.md", "c1"),
    ] {
        assert_eq!(body(&app, path).await, content.as_bytes(), "{path}");
    }
    missing(&app, "/docs/new.md").await;
    missing(&app, "/docs/sub2/m.md").await;
    assert_eq!(
        node_id(&app, "/docs/m.md").await,
        moved,
        "moved back as itself"
    );
    assert_eq!(
        node_id(&app, "/docs/sub/b.md").await,
        deleted_b,
        "undeleted"
    );
    assert_eq!(
        kinds(&versions_at(&app, "/docs/same.md").await),
        ["create"],
        "an unchanged file is not written"
    );
    assert_eq!(
        kinds(&versions_at(&app, "/docs/new.md").await),
        ["create", "delete"],
        "a delete version keeps it recoverable"
    );
    let restored = changes_of(&app, "/docs/a.md").await;
    assert_eq!(restored.changes[0].op, ChangeOp::Restore);

    let now = latest(&app).await;
    for (path, content) in [
        ("/docs/a.md", "a1"),
        ("/docs/same.md", "same"),
        ("/docs/sub/b.md", "b1"),
        ("/docs/c.md", "c1"),
        ("/docs/m.md", "m1"),
    ] {
        model.holds(path, then, content);
        model.holds(path, now, content);
    }
    model.ended("/docs/new.md", now);
    model.ended("/docs/sub2/m.md", now);
    invariant::check(&app, Some(&model)).await;
}

#[tokio::test]
async fn an_unversioned_subfolder_only_gets_files_back_on_free_paths() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/raw/x.md", "x1").await;
    seed(&app, "/docs/raw/y.md", "y1").await;
    let then = latest(&app).await;
    history_off(&app, "/docs/raw").await;
    invariant::check(&app, None).await;
    delete(&app, "/docs/raw/y.md").await;
    seed(&app, "/docs/raw/z.md", "z1").await;

    let answer = restore(&app, &request("/docs", then)).await;
    assert_eq!(answer.returned, paths(&["/docs/raw/y.md"]));
    assert!(answer.written.is_empty() && answer.deleted.is_empty());
    assert_eq!(body(&app, "/docs/raw/y.md").await, b"y1");
    assert_eq!(
        body(&app, "/docs/raw/z.md").await,
        b"z1",
        "a file without a version is never deleted"
    );
}

#[tokio::test]
async fn a_link_anchor_folder_or_unversioned_file_on_a_needed_path_refuses_the_whole_restore() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/x.md", "x").await;
    for name in ["a", "b", "c", "hid", "gone"] {
        seed(&app, &format!("/docs/{name}.md"), name).await;
    }
    seed(&app, "/docs/raw/d.md", "d1").await;
    let then = latest(&app).await;
    for name in ["a", "b", "c", "hid", "gone"] {
        delete(&app, &format!("/docs/{name}.md")).await;
    }
    app.link("/docs/a.md", "/x.md", false).await;
    invariant::check(&app, None).await;
    app.anchor("/docs/b.md", None).await;
    invariant::check(&app, None).await;
    app.link("/docs/c.md/inner", "/x.md", false).await;
    invariant::check(&app, None).await;
    history_off(&app, "/docs/raw").await;
    seed(&app, "/docs/raw/d.md", "d2").await;
    seed(&app, "/docs/hid.md", "secret").await;
    app.restrict("/docs/hid.md", "bob").await;
    invariant::check(&app, None).await;

    let alice = app.user("alice").scope(RESTORER);
    let error = assert_refused(
        post(&alice, &request("/docs", then)).await,
        409,
        ErrorCode::AlreadyExists,
    )
    .await;
    invariant::check(&app, None).await;
    for named in ["/docs/a.md", "/docs/b.md", "/docs/c.md", "/docs/raw/d.md"] {
        assert!(error.message.contains(named), "{named}: {}", error.message);
    }
    assert!(!error.message.contains("hid"), "{}", error.message);
    assert!(error.message.contains("--to"), "{}", error.message);
    missing(&app, "/docs/gone.md").await;
    assert_eq!(body(&app, "/docs/raw/d.md").await, b"d2");
}

#[tokio::test]
async fn over_the_cap_is_too_large() {
    let app = TestApp::spawn_with(|config| config.limits.history.max_restore_files = 2).await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/one/keep.md", "keep").await;
    seed(&app, "/docs/two/keep.md", "keep").await;
    let then = latest(&app).await;
    for path in ["/docs/one/a.md", "/docs/two/b.md", "/docs/two/c.md"] {
        seed(&app, path, "new").await;
    }
    let message = refused(&app, &request("/docs", then), 413, ErrorCode::TooLarge).await;
    assert!(message.contains("subfolder"), "{message}");
    assert_eq!(body(&app, "/docs/one/a.md").await, b"new");

    let one = restore(&app, &request("/docs/one", then)).await;
    assert_eq!(one.deleted, paths(&["/docs/one/a.md"]));
    let two = restore(&app, &request("/docs/two", then)).await;
    assert_eq!(two.deleted, paths(&["/docs/two/b.md", "/docs/two/c.md"]));
}

#[tokio::test]
async fn if_unchanged_since_refuses_after_a_change() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/sub/a.md", "one").await;
    let then = latest(&app).await;
    next_minute(&app).await;
    seed(&app, "/docs/sub/a.md", "two").await;

    let mut guarded = request("/docs", then);
    guarded.if_unchanged_since = Some(ChangeId::new(then));
    refused(&app, &guarded, 412, ErrorCode::VersionConflict).await;
    assert_eq!(body(&app, "/docs/sub/a.md").await, b"two");

    let mut elsewhere = request("/docs", then);
    elsewhere.to = Some(p("/other"));
    let message = refused(&app, &elsewhere, 400, ErrorCode::InvalidRequest).await;
    assert!(message.contains("for a file"), "{message}");

    guarded.if_unchanged_since = Some(ChangeId::new(latest(&app).await));
    let answer = restore(&app, &guarded).await;
    assert_eq!(answer.written, paths(&["/docs/sub/a.md"]));
    assert_eq!(body(&app, "/docs/sub/a.md").await, b"one");
}

#[tokio::test]
async fn a_folder_restore_reuses_manifests_and_deletes_no_held_chunk() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    large(&app, "/docs/big.bin", 1).await;
    large(&app, "/docs/gone.bin", 2).await;
    let big = chunk_ids(&app, "/docs/big.bin").await;
    let gone = chunk_ids(&app, "/docs/gone.bin").await;
    let then = latest(&app).await;
    next_minute(&app).await;
    large(&app, "/docs/big.bin", 3).await;
    delete(&app, "/docs/gone.bin").await;
    large(&app, "/docs/new.bin", 4).await;
    let objects = bucket::objects(&app).await;

    let answer = restore(&app, &request("/docs", then)).await;
    assert_eq!(answer.written, paths(&["/docs/big.bin"]));
    assert_eq!(answer.returned, paths(&["/docs/gone.bin"]));
    assert_eq!(answer.deleted, paths(&["/docs/new.bin"]));
    assert_eq!(chunk_ids(&app, "/docs/big.bin").await, big);
    assert_eq!(chunk_ids(&app, "/docs/gone.bin").await, gone);
    assert_eq!(bucket::objects(&app).await, objects, "no copy, no upload");
    clock::age(&app, PAST_THE_GRACE_MINUTES).await;
    let pass = delete_pass(&app).await;
    assert_eq!(
        pass.deleted, 0,
        "every replaced or deleted chunk is still in a version: {pass:?}"
    );
    bucket::assert_every_chunk_accounted_for(&app).await;
    assert_eq!(body(&app, "/docs/big.bin").await.first(), Some(&1));
}

#[tokio::test]
async fn a_view_refused_for_history_start_refuses_the_restore() {
    let app = TestApp::spawn().await;
    seed(&app, "/docs/a.md", "one").await;
    let then = latest(&app).await;
    history_on(&app, "/docs", 30).await;
    invariant::check(&app, None).await;
    seed(&app, "/docs/b.md", "two").await;
    let message = refused(
        &app,
        &request("/docs", then),
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    assert!(message.contains("history starts at"), "{message}");
    assert_eq!(body(&app, "/docs/b.md").await, b"two");
}

#[tokio::test]
async fn links_and_anchors_are_never_touched() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/x.md", "x").await;
    seed(&app, "/docs/a.md", "a").await;
    app.link("/docs/old", "/x.md", false).await;
    invariant::check(&app, None).await;
    let then = latest(&app).await;
    let removed = app
        .root()
        .request(Method::DELETE, "/v1/links")
        .query(&[("path", "/docs/old")])
        .send()
        .await
        .unwrap();
    assert!(removed.status().is_success(), "{}", removed.status());
    invariant::check(&app, None).await;
    app.link("/docs/l", "/x.md", false).await;
    invariant::check(&app, None).await;
    app.anchor("/docs/anchored", None).await;
    invariant::check(&app, None).await;
    app.restrict("/docs/team", "alice").await;
    invariant::check(&app, None).await;
    seed(&app, "/docs/n.md", "n").await;

    let answer = restore(&app, &request("/docs", then)).await;
    assert_eq!(answer.deleted, paths(&["/docs/n.md"]));
    assert!(answer.written.is_empty() && answer.returned.is_empty());
    for kept in ["/docs/l", "/docs/anchored", "/docs/team"] {
        assert_eq!(app.root().stat(kept).await.status(), 200, "{kept}");
    }
    missing(&app, "/docs/old").await;
    assert_eq!(body(&app, "/docs/a.md").await, b"a");
}

#[tokio::test]
async fn a_file_with_incoming_links_refuses_the_restore() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "a").await;
    let then = latest(&app).await;
    seed(&app, "/docs/new.md", "new").await;
    app.link("/pub/l", "/docs/new.md", false).await;
    invariant::check(&app, None).await;
    app.restrict("/secret", "bob").await;
    invariant::check(&app, None).await;
    app.link("/secret/l2", "/docs/new.md", false).await;
    invariant::check(&app, None).await;

    let alice = app.user("alice").scope(RESTORER);
    let error = assert_refused(
        post(&alice, &request("/docs", then)).await,
        409,
        ErrorCode::AlreadyExists,
    )
    .await;
    invariant::check(&app, None).await;
    assert!(error.message.contains("/pub/l"), "{}", error.message);
    assert!(!error.message.contains("secret"), "{}", error.message);
    assert!(
        error.message.contains("remove or retarget"),
        "{}",
        error.message
    );
    assert_eq!(body(&app, "/docs/new.md").await, b"new");
    for link in ["/pub/l", "/secret/l2"] {
        assert_eq!(app.root().stat(link).await.status(), 200, "{link}");
    }
}

#[tokio::test]
async fn a_live_file_without_a_version_then_is_not_a_folder() {
    let app = TestApp::spawn().await;
    seed(&app, "/plain/f.md", "one").await;
    let then = latest(&app).await;
    seed(&app, "/plain/f.md", "two").await;
    refused(
        &app,
        &request("/plain/f.md", then),
        404,
        ErrorCode::NotFound,
    )
    .await;
}

/// A restricted folder whose last file moved out to an open folder and whose anchor was then
/// deleted: the folder is gone, ended with a carrier no node has, so only admins see it and
/// get the file back there. A gone folder whose recorded carrier still exists returns its
/// file to whoever reads that carrier.
#[tokio::test]
async fn a_gone_folder_hides_its_files_from_all_but_whoever_reads_its_carrier() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    app.restrict("/docs/team", "bob").await;
    invariant::check(&app, None).await;
    seed(&app, "/docs/team/plan.md", "plan").await;
    app.restrict("/docs/open", "bob").await;
    invariant::check(&app, None).await;
    seed(&app, "/docs/open/sub/f.md", "f").await;
    seed(&app, "/docs/a.md", "a").await;
    let then = latest(&app).await;
    move_file(&app, "/docs/team/plan.md", "/pub/plan.md").await;
    let removed = delete_folder(app.root(), "/docs/team").await;
    assert_eq!(removed.status(), 200);
    invariant::check(&app, None).await;
    move_file(&app, "/docs/open/sub/f.md", "/pub/f.md").await;
    delete(&app, "/docs/a.md").await;

    let alice = app.user("alice").scope(RESTORER);
    let answer = post(&alice, &request("/docs", then)).await;
    assert_eq!(answer.status(), 200);
    let answer: RestoreResponse = answer.json().await.unwrap();
    invariant::check(&app, None).await;
    assert_eq!(
        answer.returned,
        paths(&["/docs/a.md"]),
        "nothing of team or open"
    );
    missing(&app, "/docs/team/plan.md").await;
    missing(&app, "/docs/open/sub/f.md").await;

    let bob = app.user("bob").scope(RESTORER);
    let answer = post(&bob, &request("/docs", then)).await;
    assert_eq!(answer.status(), 200);
    let answer: RestoreResponse = answer.json().await.unwrap();
    invariant::check(&app, None).await;
    assert_eq!(
        answer.returned,
        paths(&["/docs/open/sub/f.md"]),
        "bob reads open's carrier, not team's gone one"
    );

    let answer = restore(&app, &request("/docs", then)).await;
    assert_eq!(answer.returned, paths(&["/docs/team/plan.md"]));
    assert_eq!(body(&app, "/docs/team/plan.md").await, b"plan");
    assert_eq!(body(&app, "/pub/plan.md").await, b"plan", "a copy");
}

#[tokio::test]
async fn a_file_or_link_above_a_needed_path_inside_the_folder_takes_it() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/x.md", "x").await;
    seed(&app, "/docs/d/x.md", "dx").await;
    seed(&app, "/docs/raw/e/y.md", "y").await;
    let then = latest(&app).await;
    delete(&app, "/docs/d/x.md").await;
    delete(&app, "/docs/raw/e/y.md").await;
    app.link("/docs/d", "/x.md", false).await;
    invariant::check(&app, None).await;
    history_off(&app, "/docs/raw").await;
    invariant::check(&app, None).await;
    seed(&app, "/docs/raw/e", "a file now").await;

    let message = refused(&app, &request("/docs", then), 409, ErrorCode::AlreadyExists).await;
    for named in ["/docs/d/x.md", "/docs/raw/e/y.md"] {
        assert!(message.contains(named), "{named}: {message}");
    }
}

#[tokio::test]
async fn a_restore_needs_write_access_on_every_carrier_it_touches() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    app.db_make_carrier("/docs/ro", &[("user", "alice", true, false)])
        .await;
    invariant::check(&app, None).await;
    seed(&app, "/docs/ro/f.md", "f").await;
    seed(&app, "/docs/a.md", "a").await;
    let then = latest(&app).await;
    delete(&app, "/docs/ro/f.md").await;
    seed(&app, "/docs/a.md", "a2").await;

    let alice = app.user("alice").scope(RESTORER);
    let refused_write = post(&alice, &request("/docs", then)).await;
    assert_refused(refused_write, 403, ErrorCode::Forbidden).await;
    invariant::check(&app, None).await;
    assert_eq!(body(&app, "/docs/a.md").await, b"a2", "all or nothing");
}

#[tokio::test]
async fn if_unchanged_since_sees_a_move_out_of_the_folder() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "a").await;
    let then = latest(&app).await;
    move_file(&app, "/docs/a.md", "/out/a.md").await;

    let mut guarded = request("/docs", then);
    guarded.if_unchanged_since = Some(ChangeId::new(then));
    refused(&app, &guarded, 412, ErrorCode::VersionConflict).await;
    missing(&app, "/docs/a.md").await;
}

/// Alice may write `/wide/f`, which has its own ACL. She saves it by rename, then restores the
/// folder to the moment before: the file is still the same one, so it gets its old content back
/// rather than being deleted as one that did not exist then.
#[tokio::test]
async fn a_folder_restore_undoes_a_save_by_rename_of_a_file_with_its_own_acl() {
    let app = TestApp::spawn().await;
    history_on(&app, "/wide", 30).await;
    seed(&app, "/wide/f", "old").await;
    seed(&app, "/wide/tmp", "new").await;
    app.db_make_carrier("/wide/f", &[crate::folders::ALICE_WRITES])
        .await;
    next_minute(&app).await;
    let before = latest(&app).await;
    let alice = app.user("alice").scope(RESTORER);
    let save = MoveRequest {
        from: p("/wide/tmp"),
        to: p("/wide/f"),
        overwrite: true,
        target_if_match: None,
        executable: None,
    };
    assert_eq!(alice.move_path(&save).await.status(), 200);

    let restored = post(&alice, &request("/wide", before)).await;
    assert_eq!(restored.status(), 200, "{}", restored.text().await.unwrap());
    let read = alice.get_file("/wide/f").await;
    assert_eq!(read.text().await.unwrap(), "old");
    invariant::check(&app, None).await;
}

/// Bob may read Alice's draft, but not `/team`. The draft renamed over a file of `/team` gives
/// him neither the file nor what it held before.
#[tokio::test]
async fn a_rename_over_a_file_opens_it_to_no_reader_of_the_moved_file() {
    let app = TestApp::spawn().await;
    history_on(&app, "/team", 30).await;
    seed(&app, "/team/report.md", "for the team only").await;
    seed(&app, "/share/draft.md", "for bob too").await;
    app.db_make_carrier("/team", &[("user", "alice", true, true)])
        .await;
    app.db_make_carrier(
        "/share/draft.md",
        &[("user", "alice", true, true), ("user", "bob", true, false)],
    )
    .await;
    next_minute(&app).await;
    let before = latest(&app).await;
    let save = MoveRequest {
        from: p("/share/draft.md"),
        to: p("/team/report.md"),
        overwrite: true,
        target_if_match: None,
        executable: None,
    };
    let saved = app.user("alice").scope(RESTORER).move_path(&save).await;
    assert_eq!(saved.status(), 200);

    let bob = app.user("bob").scope("fs:read fs:versions");
    assert_eq!(bob.get_file("/team/report.md").await.status(), 404);
    let old = bob
        .request(Method::GET, &Actor::file_url("/team/report.md"))
        .query(&[("at", before.to_string())])
        .send()
        .await
        .unwrap();
    assert_eq!(old.status(), 404, "{}", old.text().await.unwrap());
}
