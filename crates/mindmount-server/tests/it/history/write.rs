//! Versions on single-file writes (spec 5): content per version, the merge, ending the newest
//! version, delete versions, and the shared-key rules.
//!
//! "spec" names `docs/specs/2026-11-13-file-history.md`; "spec N" is its design section N.

use std::collections::BTreeSet;
use std::time::Duration;

use mindmount_proto::api::{MoveRequest, SetMetadataRequest};
use mindmount_proto::wire::routes::{ANCHORS, METADATA};
use mindmount_server::blobs::BlobKey;
use mindmount_server::store::object_queue::{self, OBJECT_DELETE_GRACE};
use reqwest::Method;
use serde_json::json;

use super::invariant;
use super::policy::{history_off, history_on};
use crate::blobs::{object_key, put_large, queued};
use crate::common::{self, TestApp, p};

/// A versions row as the tests read it, as the table owner.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct VersionRow {
    pub change_id: i64,
    pub kind: String,
    pub content: Option<Vec<u8>>,
    pub object_key: Option<String>,
    pub window_days: i32,
    pub superseded_by: Option<i64>,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// The versions whose path is `path`, oldest first.
pub(crate) async fn versions_at(app: &TestApp, path: &str) -> Vec<VersionRow> {
    let tenant = app.tenant_id().await;
    sqlx::query_as(
        "SELECT change_id, kind, content, object_key, window_days, superseded_by,
                expires_at
         FROM versions WHERE tenant_id = $1 AND path = $2 ORDER BY change_id",
    )
    .bind(tenant)
    .bind(path)
    .fetch_all(app.owner_pool().await)
    .await
    .unwrap()
}

/// The newest version the file at `path` points at.
pub(crate) async fn pointer(app: &TestApp, path: &str) -> Option<i64> {
    let tenant = app.tenant_id().await;
    sqlx::query_scalar("SELECT history_change_id FROM nodes WHERE tenant_id = $1 AND path = $2")
        .bind(tenant)
        .bind(path)
        .fetch_one(app.owner_pool().await)
        .await
        .unwrap()
}

/// The database clock's seconds past the minute at which a test waits for the next minute,
/// so two saves it means to land in one minute do.
const LATEST_SAFE_SECOND: f64 = 55.0;

/// Waits for the next minute when the database clock is in the last seconds of one: at most
/// about 5 s, never a whole minute. Call before every pair of saves that must share a minute.
pub(crate) async fn same_minute(app: &TestApp) {
    let second: f64 = sqlx::query_scalar("SELECT extract(second FROM clock_timestamp())::float8")
        .fetch_one(app.owner_pool().await)
        .await
        .unwrap();
    if second >= LATEST_SAFE_SECOND {
        tokio::time::sleep(Duration::from_secs_f64(60.0 - second + 0.2)).await;
    }
}

pub(crate) fn contents(versions: &[VersionRow]) -> Vec<Option<&[u8]>> {
    versions
        .iter()
        .map(|version| version.content.as_deref())
        .collect()
}

pub(crate) fn kinds(versions: &[VersionRow]) -> Vec<&str> {
    versions
        .iter()
        .map(|version| version.kind.as_str())
        .collect()
}

/// Writes `body` at `path` as `principal`, then checks the invariant. As the second save of
/// a same-minute pair it is still checked only after the pair is done.
async fn put_as(app: &TestApp, principal: &str, path: &str, body: &str) {
    let response = app
        .user(principal)
        .scope(common::ADMIN_SCOPES)
        .put_text(path, body)
        .await;
    assert!(response.status().is_success(), "{}", response.status());
    invariant::check(app, None).await;
}

/// Writes `body` at `path` as root, then checks the invariant.
pub(crate) async fn seed(app: &TestApp, path: &str, body: &str) {
    app.root().seed_text(path, body).await;
    invariant::check(app, None).await;
}

/// Writes a large file of `fill` at `path`, then checks the invariant.
pub(crate) async fn large(app: &TestApp, path: &str, fill: u8) {
    put_large(app, path, fill).await;
    invariant::check(app, None).await;
}

/// Deletes the file at `path` as root, then checks the invariant.
pub(crate) async fn delete(app: &TestApp, path: &str) {
    let response = app.root().delete_file(path).await;
    assert!(response.status().is_success(), "{}", response.status());
    invariant::check(app, None).await;
}

#[tokio::test]
async fn a_save_keeps_the_old_content_in_the_previous_version() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    seed(&app, "/docs/a.md", "two").await;
    let inline = versions_at(&app, "/docs/a.md").await;
    assert_eq!(contents(&inline), [Some(&b"one"[..]), Some(&b"two"[..])]);
    assert_eq!(inline[0].superseded_by, Some(inline[1].change_id));
    assert_eq!(pointer(&app, "/docs/a.md").await, Some(inline[1].change_id));

    large(&app, "/docs/big.bin", 1).await;
    let old = object_key(&app, "/docs/big.bin").await;
    large(&app, "/docs/big.bin", 2).await;
    let new = object_key(&app, "/docs/big.bin").await;
    assert_ne!(old, new, "the live file has a new key");
    let large_versions = versions_at(&app, "/docs/big.bin").await;
    let keys: Vec<Option<&str>> = large_versions
        .iter()
        .map(|v| v.object_key.as_deref())
        .collect();
    assert_eq!(keys, [Some(old.as_str()), Some(new.as_str())]);
    assert_eq!(
        queued(&app).await,
        BTreeSet::new(),
        "the old key stays with its version"
    );
}

#[tokio::test]
async fn every_version_keeps_its_own_copy_of_inline_content() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    put_as(&app, "alice", "/docs/a.md", "two").await;
    seed(&app, "/docs/a.md", "three").await;
    let versions = versions_at(&app, "/docs/a.md").await;
    assert_eq!(
        contents(&versions),
        [Some(&b"one"[..]), Some(&b"two"[..]), Some(&b"three"[..])]
    );
    let tenant = app.tenant_id().await;
    sqlx::query("DELETE FROM versions WHERE tenant_id = $1 AND change_id = $2")
        .bind(tenant)
        .bind(versions[1].change_id)
        .execute(app.owner_pool().await)
        .await
        .unwrap();
    invariant::check(&app, None).await;
    let left = versions_at(&app, "/docs/a.md").await;
    assert_eq!(
        contents(&left),
        [Some(&b"one"[..]), Some(&b"three"[..])],
        "removing one version leaves the others whole"
    );
}

#[tokio::test]
async fn saves_by_one_actor_in_one_minute_merge() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    same_minute(&app).await;
    // The pair must share a minute: the invariant is checked after it, not between.
    app.root().seed_text("/docs/a.md", "two").await;
    app.root().seed_text("/docs/a.md", "three").await;
    invariant::check(&app, None).await;
    let versions = versions_at(&app, "/docs/a.md").await;
    assert_eq!(kinds(&versions), ["create", "save"]);
    assert_eq!(
        contents(&versions),
        [Some(&b"one"[..]), Some(&b"three"[..])]
    );
    let tenant = app.tenant_id().await;
    let changes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM changes WHERE tenant_id = $1 AND path = '/docs/a.md'",
    )
    .bind(tenant)
    .fetch_one(app.owner_pool().await)
    .await
    .unwrap();
    assert_eq!(changes, 3, "the audit log keeps every save");
}

#[tokio::test]
async fn a_merged_large_save_queues_the_replaced_object() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    large(&app, "/docs/big.bin", 1).await;
    same_minute(&app).await;
    // The pair must share a minute: the invariant is checked after it, not between.
    put_large(&app, "/docs/big.bin", 2).await;
    let merged_away = object_key(&app, "/docs/big.bin").await;
    put_large(&app, "/docs/big.bin", 3).await;
    invariant::check(&app, None).await;
    let versions = versions_at(&app, "/docs/big.bin").await;
    assert_eq!(kinds(&versions), ["create", "save"]);
    assert_eq!(
        versions[1].object_key,
        Some(object_key(&app, "/docs/big.bin").await),
        "the merge takes the node's new key"
    );
    assert_eq!(queued(&app).await, BTreeSet::from([merged_away]));
}

#[tokio::test]
async fn another_actor_or_the_next_minute_starts_a_version() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    same_minute(&app).await;
    // The pair must share a minute: the invariant is checked after it, not between.
    app.root().seed_text("/docs/a.md", "two").await;
    put_as(&app, "alice", "/docs/a.md", "three").await;
    assert_eq!(
        versions_at(&app, "/docs/a.md").await.len(),
        3,
        "another actor"
    );
    common::clock::age(&app, 1).await;
    invariant::check(&app, None).await;
    put_as(&app, "alice", "/docs/a.md", "four").await;
    let versions = versions_at(&app, "/docs/a.md").await;
    assert_eq!(
        contents(&versions),
        [
            Some(&b"one"[..]),
            Some(&b"two"[..]),
            Some(&b"three"[..]),
            Some(&b"four"[..])
        ],
        "the next minute"
    );
}

#[tokio::test]
async fn a_save_never_merges_into_a_create_or_baseline() {
    let app = TestApp::spawn().await;
    seed(&app, "/docs/old.md", "before").await;
    history_on(&app, "/docs", 30).await;
    same_minute(&app).await;
    app.root().seed_text("/docs/old.md", "after").await;
    invariant::check(&app, None).await;
    same_minute(&app).await;
    // The pair must share a minute: the invariant is checked after it, not between.
    app.root().seed_text("/docs/a.md", "one").await;
    app.root().seed_text("/docs/a.md", "two").await;
    invariant::check(&app, None).await;
    assert_eq!(
        kinds(&versions_at(&app, "/docs/old.md").await),
        ["baseline", "save"]
    );
    assert_eq!(
        kinds(&versions_at(&app, "/docs/a.md").await),
        ["create", "save"]
    );
}

#[tokio::test]
async fn after_history_is_turned_off_saves_never_merge() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    same_minute(&app).await;
    // "two" and "three" should share a minute, so "two" is checked with the off request
    // that follows it (`history_off` checks), and "three" right after.
    app.root().seed_text("/docs/a.md", "two").await;
    history_off(&app, "/docs").await;
    seed(&app, "/docs/a.md", "three").await;
    let versions = versions_at(&app, "/docs/a.md").await;
    assert_eq!(contents(&versions), [Some(&b"one"[..]), Some(&b"two"[..])]);
}

#[tokio::test]
async fn a_save_after_history_is_turned_off_ends_the_newest_version() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    history_off(&app, "/docs").await;
    let current = versions_at(&app, "/docs/a.md").await;
    assert_eq!(
        current[0].superseded_by, None,
        "turning off changes no version"
    );

    seed(&app, "/docs/a.md", "two").await;
    let ended = versions_at(&app, "/docs/a.md").await;
    assert_eq!(ended.len(), 1);
    assert!(ended[0].superseded_by.is_some() && ended[0].expires_at.is_some());
    assert_eq!(pointer(&app, "/docs/a.md").await, None);
    seed(&app, "/docs/a.md", "three").await;
    assert_eq!(
        versions_at(&app, "/docs/a.md").await[0].superseded_by,
        ended[0].superseded_by
    );
}

#[tokio::test]
async fn same_hash_save_keeps_the_old_key_for_the_version_and_queues_nothing() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    large(&app, "/docs/big.bin", 1).await;
    let old = object_key(&app, "/docs/big.bin").await;
    large(&app, "/docs/big.bin", 1).await;
    let new = object_key(&app, "/docs/big.bin").await;
    assert_ne!(old, new, "an upload is a new key");
    let versions = versions_at(&app, "/docs/big.bin").await;
    assert_eq!(kinds(&versions), ["create"], "no version, no merge");
    assert_eq!(versions[0].object_key.as_deref(), Some(old.as_str()));
    assert_eq!(queued(&app).await, BTreeSet::new());
}

#[tokio::test]
async fn a_delete_writes_a_delete_version_and_the_key_stays_with_the_previous_version() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    large(&app, "/docs/big.bin", 1).await;
    let key = object_key(&app, "/docs/big.bin").await;
    delete(&app, "/docs/big.bin").await;
    let versions = versions_at(&app, "/docs/big.bin").await;
    assert_eq!(kinds(&versions), ["create", "delete"]);
    let delete = &versions[1];
    assert_eq!(
        delete.superseded_by,
        Some(delete.change_id),
        "ended by its own change"
    );
    assert_eq!(
        (delete.content.as_ref(), delete.object_key.as_ref()),
        (None, None)
    );
    assert_eq!(versions[0].superseded_by, Some(delete.change_id));
    assert_eq!(versions[0].object_key.as_deref(), Some(key.as_str()));
    assert_eq!(queued(&app).await, BTreeSet::new());
}

/// Removes the version `change_id` as the table owner and releases its key, as expiry will.
async fn remove_version(app: &TestApp, change_id: i64, key: &str) {
    let tenant = app.tenant_id().await;
    let mut owner = app.owner_pool().await.begin().await.unwrap();
    sqlx::query("DELETE FROM versions WHERE tenant_id = $1 AND change_id = $2")
        .bind(tenant)
        .bind(change_id)
        .execute(&mut *owner)
        .await
        .unwrap();
    let key = BlobKey::from_stored(key.to_owned());
    object_queue::release_keys(&mut owner, tenant, &[&key], OBJECT_DELETE_GRACE)
        .await
        .unwrap();
    owner.commit().await.unwrap();
    invariant::check(app, None).await;
}

/// Changes only the file's metadata: a change with no new content.
pub(crate) async fn touch_metadata(app: &TestApp, path: &str) {
    let request = SetMetadataRequest {
        path: p(path),
        metadata: json!({"touched": true}),
        if_version: None,
    };
    let response = app
        .root()
        .request(Method::PATCH, METADATA)
        .json(&request)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
    invariant::check(app, None).await;
}

/// A large file whose key the file and two versions share: created under history, then a
/// metadata change while history was off, so turning it on again makes a baseline of the
/// same content (the same key).
async fn key_shared_by_two_versions(app: &TestApp, path: &str) -> (String, Vec<VersionRow>) {
    history_on(app, "/docs", 30).await;
    large(app, path, 1).await;
    history_off(app, "/docs").await;
    touch_metadata(app, path).await;
    history_on(app, "/docs", 30).await;
    let key = object_key(app, path).await;
    let versions = versions_at(app, path).await;
    assert_eq!(kinds(&versions), ["create", "baseline"]);
    assert!(
        versions
            .iter()
            .all(|version| version.object_key.as_deref() == Some(key.as_str()))
    );
    (key, versions)
}

#[tokio::test]
async fn a_key_is_queued_only_when_its_last_reference_goes() {
    let app = TestApp::spawn().await;
    let (key, versions) = key_shared_by_two_versions(&app, "/docs/big.bin").await;

    remove_version(&app, versions[0].change_id, &key).await;
    assert_eq!(
        queued(&app).await,
        BTreeSet::new(),
        "the file and a version still use it"
    );
    delete(&app, "/docs/big.bin").await;
    assert_eq!(
        queued(&app).await,
        BTreeSet::new(),
        "a version still uses it"
    );

    remove_version(&app, versions[1].change_id, &key).await;
    assert_eq!(
        queued(&app).await,
        BTreeSet::from([key]),
        "the last reference went"
    );
}

/// The key lock or the node row the owner session holds; the adder waits for it.
async fn owner_session(app: &TestApp) -> (sqlx::Transaction<'static, sqlx::Postgres>, i32) {
    let mut owner = app.owner_pool().await.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *owner)
        .await
        .unwrap();
    (owner, pid)
}

/// How long a test waits for a request it expects to finish.
const REQUEST_LIMIT: Duration = Duration::from_secs(20);

fn spawn_history_on(app: &TestApp, path: &str) -> tokio::task::JoinHandle<reqwest::Response> {
    let request = app
        .root()
        .request(Method::PUT, ANCHORS)
        .json(&json!({"path": path, "history": "on"}));
    tokio::spawn(async move { request.send().await.unwrap() })
}

async fn finished(task: tokio::task::JoinHandle<reqwest::Response>) -> reqwest::Response {
    tokio::time::timeout(REQUEST_LIMIT, task)
        .await
        .expect("the request finishes once the owner session commits")
        .unwrap()
}

/// An adder (a turn-on baseline) runs while another session removes what it believes is the
/// last reference of the key the adder copies. Whichever way it goes, no content is lost:
/// the add commits and the key stays referenced and not queued, or the add answers
/// `unavailable` and nothing references the queued key.
#[tokio::test]
async fn a_new_reference_racing_the_last_removal_of_its_key_never_loses_content() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;

    // The remover holds the node row: it moves the file's content inline and releases the
    // key; the baseline waits for the row and then copies the inline content.
    large(&app, "/docs/a.bin", 1).await;
    let released = object_key(&app, "/docs/a.bin").await;
    let (mut owner, pid) = owner_session(&app).await;
    sqlx::query(
        "UPDATE nodes SET object_key = NULL, content_blocks = NULL, content_bytes = '\\x01',
                content_hash = sha256('\\x01'), size_bytes = 1
         WHERE tenant_id = $1 AND path = '/docs/a.bin'",
    )
    .bind(tenant)
    .execute(&mut *owner)
    .await
    .unwrap();
    let key = BlobKey::from_stored(released.clone());
    object_queue::release_keys(&mut owner, tenant, &[&key], OBJECT_DELETE_GRACE)
        .await
        .unwrap();
    let turn_on = spawn_history_on(&app, "/docs");
    common::wait_until_blocked_by(&app, pid).await;
    owner.commit().await.unwrap();
    assert!(finished(turn_on).await.status().is_success());
    invariant::check(&app, None).await;
    assert!(queued(&app).await.contains(&released));
    let baseline = versions_at(&app, "/docs/a.bin").await;
    assert_eq!(baseline[0].content.as_deref(), Some(&b"\x01"[..]));

    // The remover holds the key lock while it drops a version that shares the key; the
    // baseline waits for the key lock, then sees the file still holds the key and adds it.
    let (key, versions) = key_shared_by_two_versions(&app, "/docs/b.bin").await;
    history_off(&app, "/docs").await;
    touch_metadata(&app, "/docs/b.bin").await;
    let (mut owner, pid) = owner_session(&app).await;
    let blob_key = BlobKey::from_stored(key.clone());
    object_queue::lock_keys(&mut owner, tenant, &[&blob_key])
        .await
        .unwrap();
    sqlx::query("DELETE FROM versions WHERE tenant_id = $1 AND change_id = $2")
        .bind(tenant)
        .bind(versions[0].change_id)
        .execute(&mut *owner)
        .await
        .unwrap();
    object_queue::release_keys_locked(&mut owner, tenant, &[&blob_key], OBJECT_DELETE_GRACE)
        .await
        .unwrap();
    let turn_on = spawn_history_on(&app, "/docs");
    common::wait_until_blocked_by(&app, pid).await;
    owner.commit().await.unwrap();
    let response = finished(turn_on).await;
    assert!(response.status().is_success(), "{}", response.status());
    invariant::check(&app, None).await;
    assert!(
        !queued(&app).await.contains(&key),
        "the file and the new baseline use it"
    );
    let kept = versions_at(&app, "/docs/b.bin").await;
    assert_eq!(kinds(&kept), ["baseline", "baseline"]);
}

#[tokio::test]
async fn an_unversioned_folder_never_gets_versions() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    history_off(&app, "/docs/private").await;
    seed(&app, "/plain/a.md", "one").await;
    seed(&app, "/plain/a.md", "two").await;
    large(&app, "/plain/big.bin", 1).await;
    seed(&app, "/docs/private/b.md", "one").await;
    seed(&app, "/docs/private/b.md", "two").await;
    delete(&app, "/plain/a.md").await;
    delete(&app, "/docs/private/b.md").await;
    assert_eq!(super::policy::version_count(&app).await, 0);
}

/// The file at `path` and the version its pointer names hold the same key and the same block
/// hashes: the step that made the version copied the blocks with the key.
async fn assert_newest_version_has_the_nodes_blocks(app: &TestApp, path: &str, step: &str) {
    let tenant = app.tenant_id().await;
    type Copied = (
        Option<String>,
        Option<String>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
    );
    let (node_key, version_key, node_blocks, version_blocks): Copied = sqlx::query_as(
        "SELECT n.object_key, v.object_key, n.content_blocks, v.content_blocks
         FROM nodes n JOIN versions v ON v.tenant_id = n.tenant_id
                                     AND v.change_id = n.history_change_id
         WHERE n.tenant_id = $1 AND n.path = $2",
    )
    .bind(tenant)
    .bind(path)
    .fetch_one(app.owner_pool().await)
    .await
    .unwrap_or_else(|error| panic!("{step}: {error}"));
    assert!(node_key.is_some(), "{step}: the file is in object storage");
    assert_eq!(version_key, node_key, "{step}: the key");
    assert!(node_blocks.is_some(), "{step}: the file has block hashes");
    assert_eq!(version_blocks, node_blocks, "{step}: the block hashes");
}

/// The content hash of the newest change to `path` and of its file.
async fn change_and_node_hashes(app: &TestApp, path: &str) -> (Vec<u8>, Vec<u8>) {
    let tenant = app.tenant_id().await;
    sqlx::query_as(
        "SELECT c.content_hash, n.content_hash FROM nodes n
         JOIN changes c ON c.tenant_id = n.tenant_id AND c.node_id = n.id
         WHERE n.tenant_id = $1 AND n.path = $2
         ORDER BY c.id DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(path)
    .fetch_one(app.owner_pool().await)
    .await
    .unwrap()
}

/// Every step that copies an object key into a version or back into a file copies its block
/// hashes with it (large-file writes spec, decision 11): a baseline, a create, a save, a
/// merge, a file restore, a folder restore and a move.
#[tokio::test]
async fn versions_copy_blocks_with_the_key() {
    use super::restore::{latest, next_minute, request, restore};
    let app = TestApp::spawn().await;
    large(&app, "/docs/base.bin", 1).await;
    history_on(&app, "/docs", 30).await;
    assert_newest_version_has_the_nodes_blocks(&app, "/docs/base.bin", "baseline").await;

    large(&app, "/docs/big.bin", 2).await;
    assert_newest_version_has_the_nodes_blocks(&app, "/docs/big.bin", "create").await;
    let created = latest(&app).await;
    same_minute(&app).await;
    put_large(&app, "/docs/big.bin", 3).await;
    let (change, node) = change_and_node_hashes(&app, "/docs/big.bin").await;
    assert_eq!(
        change, node,
        "the save's change records the file's content hash"
    );
    assert_newest_version_has_the_nodes_blocks(&app, "/docs/big.bin", "save").await;
    put_large(&app, "/docs/big.bin", 4).await;
    invariant::check(&app, None).await;
    assert_eq!(
        kinds(&versions_at(&app, "/docs/big.bin").await),
        ["create", "save"],
        "the second save merged"
    );
    assert_newest_version_has_the_nodes_blocks(&app, "/docs/big.bin", "merge").await;

    restore(&app, &request("/docs/big.bin", created)).await;
    assert_newest_version_has_the_nodes_blocks(&app, "/docs/big.bin", "file restore").await;
    let then = latest(&app).await;
    next_minute(&app).await;
    large(&app, "/docs/big.bin", 5).await;
    restore(&app, &request("/docs", then)).await;
    assert_newest_version_has_the_nodes_blocks(&app, "/docs/big.bin", "folder restore").await;

    let moved = MoveRequest {
        from: p("/docs/big.bin"),
        to: p("/docs/moved.bin"),
        overwrite: false,
        target_if_match: None,
    };
    let response = app.root().move_path(&moved).await;
    assert!(response.status().is_success(), "{}", response.status());
    invariant::check(&app, None).await;
    assert_newest_version_has_the_nodes_blocks(&app, "/docs/moved.bin", "move").await;
}
