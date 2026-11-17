//! Copies by reference (spec §5): `PUT /v1/files/{dest}` with `x-mindmount-copy-source` and
//! no body. A large source's manifest is copied with no object-storage call, an inline
//! source's bytes and text are copied in Postgres, and the rest is the write path's.

use crate::common;
use crate::history::invariant;
use crate::history::policy::history_on;
use crate::history::write::versions_at;
use crate::object_queue::{PAST_THE_GRACE_MINUTES, delete_pass};

use std::sync::atomic::Ordering;
use std::time::Duration;

use common::{Actor, TestApp, etag_of};
use mindmount_proto::error::{ApiError, ErrorCode};
use mindmount_proto::ids::ETag;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::WrittenWithManifest;
use mindmount_proto::wire::{COPY_SOURCE_HEADER, COPY_SOURCE_IF_MATCH_HEADER};
use reqwest::{Method, RequestBuilder, Response};
use uuid::Uuid;

use super::storage::{CHUNK, checked_app, manifest_of, pattern, put_bytes};

/// How long a test waits for another task.
const WAIT: Duration = Duration::from_secs(20);

/// The copy header's value: the path percent-encoded, as in a file URL.
fn encoded(path: &str) -> String {
    format!("/{}", FsPath::parse(path).unwrap().to_url_tail())
}

/// A copy of `source` to `dest` as `actor`, with no body.
fn copy_as(actor: &Actor<'_>, source: &str, dest: &str) -> RequestBuilder {
    actor
        .request(Method::PUT, &Actor::file_url(dest))
        .header(COPY_SOURCE_HEADER, encoded(source))
}

fn copy(app: &TestApp, source: &str, dest: &str) -> RequestBuilder {
    copy_as(&app.root(), source, dest)
}

async fn read(app: &TestApp, path: &str) -> Vec<u8> {
    let response = app.root().get_file(path).await;
    assert_eq!(response.status(), 200, "{path}");
    response.bytes().await.unwrap().to_vec()
}

/// The op of the newest change at `path`.
async fn last_op(app: &TestApp, path: &str) -> String {
    let tenant = app.tenant_id().await;
    sqlx::query_scalar(
        "SELECT op FROM changes WHERE tenant_id = $1 AND path = $2 ORDER BY id DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(path)
    .fetch_one(app.owner_pool().await)
    .await
    .unwrap()
}

async fn changes_at(app: &TestApp, path: &str) -> i64 {
    let tenant = app.tenant_id().await;
    sqlx::query_scalar("SELECT count(*) FROM changes WHERE tenant_id = $1 AND path = $2")
        .bind(tenant)
        .bind(path)
        .fetch_one(app.owner_pool().await)
        .await
        .unwrap()
}

async fn written(response: Response, status: u16) -> WrittenWithManifest {
    let actual = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(actual, status, "{text}");
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{error}: {}", head(&text)))
}

#[tokio::test]
async fn a_copy_to_a_new_path_writes_no_chunk_and_reads_back_identical() {
    let (app, _, puts) = checked_app().await;
    let body = pattern(2 * CHUNK + 3);
    put_bytes(&app, "/src/a b.bin", body.clone()).await;
    let source_tag = etag_of(&app.root().get_file("/src/a b.bin").await);
    let (source_ids, source_blocks) = manifest_of(&app, "/src/a b.bin").await;
    let before = puts.load(Ordering::SeqCst);

    let response = copy(&app, "/src/a b.bin", "/dst/b.bin")
        .header(COPY_SOURCE_IF_MATCH_HEADER, source_tag.as_str())
        .query(&[("manifest", "")])
        .send()
        .await
        .unwrap();
    let copied = written(response, 201).await;
    assert_eq!(puts.load(Ordering::SeqCst), before, "no chunk written");
    assert_eq!(
        manifest_of(&app, "/dst/b.bin").await,
        (source_ids.clone(), source_blocks)
    );
    let answered: Vec<Uuid> = copied
        .manifest
        .chunks
        .iter()
        .map(|chunk| chunk.id)
        .collect();
    assert_eq!(answered, source_ids);
    assert_eq!(copied.meta.path.as_str(), "/dst/b.bin");
    assert_eq!(
        copied.meta.size_bytes,
        Some(i64::try_from(body.len()).unwrap())
    );
    assert_eq!(read(&app, "/dst/b.bin").await, body);
    assert_eq!(last_op(&app, "/dst/b.bin").await, "create");
    assert_eq!(
        read(&app, "/src/a b.bin").await,
        body,
        "the source is untouched"
    );
}

#[tokio::test]
async fn a_copy_over_an_existing_empty_file_is_a_write() {
    let app = TestApp::spawn().await;
    let body = pattern(CHUNK + 1);
    put_bytes(&app, "/src/a.bin", body.clone()).await;
    let empty = app
        .root()
        .request(Method::PUT, &Actor::file_url("/dst/e.bin"))
        .body(Vec::new())
        .send()
        .await
        .unwrap();
    assert_eq!(empty.status(), 201);
    let empty_tag = etag_of(&empty);

    let response = copy(&app, "/src/a.bin", "/dst/e.bin")
        .header("if-match", empty_tag.as_str())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    assert_eq!(read(&app, "/dst/e.bin").await, body);
    assert_eq!(last_op(&app, "/dst/e.bin").await, "write");
    assert_eq!(
        manifest_of(&app, "/dst/e.bin").await,
        manifest_of(&app, "/src/a.bin").await
    );

    let stale = copy(&app, "/src/a.bin", "/dst/e.bin")
        .header("if-match", empty_tag.as_str())
        .send()
        .await
        .unwrap();
    common::assert_refused(stale, 412, ErrorCode::VersionConflict).await;

    let (ids, _) = manifest_of(&app, "/src/a.bin").await;
    let onto_itself = tokio::time::timeout(WAIT, copy(&app, "/src/a.bin", "/src/a.bin").send())
        .await
        .expect("a copy onto its own source does not wait on itself")
        .unwrap();
    assert_eq!(onto_itself.status(), 200, "a write of the same content");
    assert_eq!(manifest_of(&app, "/src/a.bin").await.0, ids);
    let queued = common::bucket::queued_ids(&app).await;
    assert!(ids.iter().all(|id| !queued.contains(id)), "nothing dropped");
    assert_eq!(read(&app, "/src/a.bin").await, body);
}

/// A refusal's code, message and path, with the requested source path replaced by a marker.
fn comparable(error: ApiError, source: &str) -> (ErrorCode, String, Option<String>) {
    let path = error.path.map(|path| {
        if path == source {
            "<source>".into()
        } else {
            path
        }
    });
    (error.code, error.message.replace(source, "<source>"), path)
}

#[tokio::test]
async fn an_unreadable_source_is_404() {
    let app = TestApp::spawn().await;
    put_bytes(&app, "/secret/a.bin", pattern(CHUNK + 1)).await;
    app.root().seed_text("/pub/readme.md", "x").await;
    app.db_make_carrier("/secret", &[]).await;
    app.db_make_carrier("/pub", &[("user", "alice", true, true)])
        .await;
    let alice = app.user("alice");

    let hidden = copy_as(&alice, "/secret/a.bin", "/pub/b.bin")
        .send()
        .await
        .unwrap();
    let hidden = common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
    let missing = copy_as(&alice, "/pub/none.bin", "/pub/b.bin")
        .send()
        .await
        .unwrap();
    let missing = common::assert_refused(missing, 404, ErrorCode::NotFound).await;
    assert_eq!(
        comparable(hidden, "/secret/a.bin"),
        comparable(missing, "/pub/none.bin")
    );
    let dest = alice.get_file("/pub/b.bin").await;
    assert_eq!(dest.status(), 404, "nothing was written");
}

#[tokio::test]
async fn a_stale_source_if_match_is_412() {
    let app = TestApp::spawn().await;
    put_bytes(&app, "/src/a.bin", pattern(CHUNK + 1)).await;
    let old_tag = etag_of(&app.root().get_file("/src/a.bin").await);
    put_bytes(&app, "/src/a.bin", pattern(CHUNK + 2)).await;

    let response = copy(&app, "/src/a.bin", "/dst/a.bin")
        .header(COPY_SOURCE_IF_MATCH_HEADER, old_tag.as_str())
        .send()
        .await
        .unwrap();
    common::assert_refused(response, 412, ErrorCode::VersionConflict).await;
    assert_eq!(app.root().get_file("/dst/a.bin").await.status(), 404);
}

#[tokio::test]
async fn a_copy_header_with_a_body_is_400() {
    let app = TestApp::spawn().await;
    put_bytes(&app, "/src/a.bin", pattern(CHUNK + 1)).await;

    let with_body = copy(&app, "/src/a.bin", "/dst/a.bin")
        .body("not empty")
        .send()
        .await
        .unwrap();
    common::assert_refused(with_body, 400, ErrorCode::InvalidRequest).await;
    let tag_alone = app
        .root()
        .request(Method::PUT, &Actor::file_url("/dst/a.bin"))
        .header(COPY_SOURCE_IF_MATCH_HEADER, "\"x:1\"")
        .send()
        .await
        .unwrap();
    common::assert_refused(tag_alone, 400, ErrorCode::InvalidRequest).await;
    assert_eq!(app.root().get_file("/dst/a.bin").await.status(), 404);

    let folder = copy(&app, "/src", "/dst/a.bin").send().await.unwrap();
    common::assert_refused(folder, 409, ErrorCode::IsADirectory).await;
}

#[tokio::test]
async fn an_inline_source_copies_its_bytes_and_text() {
    let app = TestApp::spawn().await;
    app.root()
        .seed_text("/src/notes.md", "a needle in the notes")
        .await;
    let binary = vec![0u8, 1, 2, 255];
    put_bytes(&app, "/src/raw.bin", binary.clone()).await;

    for (source, dest) in [
        ("/src/notes.md", "/dst/notes.md"),
        ("/src/raw.bin", "/dst/raw.bin"),
    ] {
        let response = copy(&app, source, dest)
            .query(&[("manifest", "")])
            .send()
            .await
            .unwrap();
        let copied = written(response, 201).await;
        assert!(copied.manifest.chunks.is_empty(), "{dest}");
        assert_eq!(read(&app, dest).await, read(&app, source).await, "{dest}");
    }
    let text = common::stored_content(&app, "/dst/notes.md").await;
    assert_eq!(text.text.as_deref(), Some("a needle in the notes"));
    assert_eq!(text.bytes, None);
    let raw = common::stored_content(&app, "/dst/raw.bin").await;
    assert_eq!(raw.bytes, Some(binary));
    assert_eq!(raw.text, None);
}

#[tokio::test]
async fn a_copy_in_a_versioned_folder_makes_a_version() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    put_bytes(&app, "/src/a.bin", pattern(CHUNK + 5)).await;
    let (source_ids, _) = manifest_of(&app, "/src/a.bin").await;

    let response = copy(&app, "/src/a.bin", "/docs/c.bin")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
    let versions = versions_at(&app, "/docs/c.bin").await;
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].kind, "create");
    assert_eq!(versions[0].chunk_ids.as_ref(), Some(&source_ids));
    invariant::check(&app, None).await;
}

#[tokio::test]
async fn a_replayed_copy_under_one_idempotency_key_returns_the_first_answer() {
    let app = TestApp::spawn().await;
    put_bytes(&app, "/src/a.bin", pattern(CHUNK + 5)).await;
    put_bytes(&app, "/src/other.bin", pattern(CHUNK + 6)).await;
    let key = Uuid::new_v4().to_string();
    let send = |source: &'static str| {
        copy(&app, source, "/dst/a.bin")
            .header("idempotency-key", &key)
            .query(&[("manifest", "")])
            .send()
    };

    let first = written(send("/src/a.bin").await.unwrap(), 201).await;
    let replayed = written(send("/src/a.bin").await.unwrap(), 201).await;
    assert_eq!(replayed, first);
    assert_eq!(changes_at(&app, "/dst/a.bin").await, 1, "one copy");

    let other = send("/src/other.bin").await.unwrap();
    let refused = common::assert_refused(other, 412, ErrorCode::VersionConflict).await;
    assert_eq!(refused.message, "idempotency key already used");
    let first_tag: ETag = first.meta.etag.clone().unwrap();
    assert_eq!(
        etag_of(&app.root().get_file("/dst/a.bin").await),
        first_tag,
        "the refused copy wrote nothing"
    );
}

/// The backend blocked by `blocker`: the copy waiting on the held folder lock.
async fn blocked_backend(app: &TestApp, blocker: i32) -> i32 {
    sqlx::query_scalar(
        "SELECT pid FROM pg_stat_activity
         WHERE usename = session_user AND $1 = ANY(pg_blocking_pids(pid))",
    )
    .bind(blocker)
    .fetch_one(app.state.db.pool())
    .await
    .unwrap()
}

/// The source row is held `FOR SHARE`, not `FOR KEY SHARE`: a save's row lock
/// (`FOR NO KEY UPDATE`, which an `UPDATE` takes) must wait, so `NOWAIT` refuses it.
async fn assert_source_row_held_for_share(app: &TestApp, path: &str) {
    const LOCK_NOT_AVAILABLE: &str = "55P03";
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let id: Uuid = sqlx::query_scalar("SELECT id FROM nodes WHERE tenant_id = $1 AND path = $2")
        .bind(tenant)
        .bind(path)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let locked = sqlx::query(
        "SELECT 1 FROM nodes WHERE tenant_id = $1 AND id = $2 FOR NO KEY UPDATE NOWAIT",
    )
    .bind(tenant)
    .bind(id)
    .execute(&mut *tx)
    .await;
    let error = locked.expect_err("the copy holds the source row against an update");
    let code = error.as_database_error().and_then(|db| db.code());
    assert_eq!(code.as_deref(), Some(LOCK_NOT_AVAILABLE), "{error}");
    tx.rollback().await.unwrap();
}

/// A copy holds its source (path lock shared, node row `FOR SHARE`) while it waits for a
/// folder lock; a save of the source that drops every chunk waits for the copy, then queues
/// the chunks the copy now holds, and the worker keeps them.
#[tokio::test]
async fn a_copy_racing_a_save_that_drops_the_sources_chunks_keeps_them() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    let body = pattern(2 * CHUNK + 7);
    put_bytes(&app, "/src/a.bin", body.clone()).await;
    let (source_ids, _) = manifest_of(&app, "/src/a.bin").await;

    let tenant = app.tenant_id().await;
    let mut holder = app.state.db.tenant_tx(tenant).await.unwrap();
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    mindmount_server::store::advisory_locks::lock_class(
        &mut holder,
        mindmount_server::store::advisory_locks::LockClass::Folder,
        tenant,
        &["/docs/sub"],
    )
    .await
    .unwrap();

    let copying = tokio::spawn(copy(&app, "/src/a.bin", "/docs/sub/c.bin").send());
    tokio::time::timeout(WAIT, common::wait_until_blocked_by(&app, holder_pid))
        .await
        .expect("the copy reaches the folder lock");
    let copy_pid = blocked_backend(&app, holder_pid).await;
    assert_source_row_held_for_share(&app, "/src/a.bin").await;

    let new: Vec<u8> = pattern(CHUNK + 1).into_iter().rev().collect();
    let saving = tokio::spawn(
        app.root()
            .request(Method::PUT, &Actor::file_url("/src/a.bin"))
            .body(new.clone())
            .send(),
    );
    tokio::time::timeout(WAIT, common::wait_until_blocked_by(&app, copy_pid))
        .await
        .expect("the save waits for the copy");
    holder.rollback().await.unwrap();

    let copied = tokio::time::timeout(WAIT, copying)
        .await
        .expect("the copy finishes once the holder lets go")
        .unwrap()
        .unwrap();
    assert_eq!(copied.status(), 201, "{}", copied.text().await.unwrap());
    let saved = tokio::time::timeout(WAIT, saving)
        .await
        .expect("the save finishes after the copy")
        .unwrap()
        .unwrap();
    assert_eq!(saved.status(), 200);

    assert_eq!(manifest_of(&app, "/docs/sub/c.bin").await.0, source_ids);
    let queued = common::bucket::queued_ids(&app).await;
    assert!(
        source_ids.iter().all(|id| queued.contains(id)),
        "the save queued the chunks it dropped"
    );
    common::clock::age(&app, PAST_THE_GRACE_MINUTES).await;
    tokio::time::timeout(WAIT, delete_pass(&app))
        .await
        .expect("a delete pass finishes");
    common::bucket::assert_every_manifest_id_has_an_object(&app).await;
    assert_eq!(read(&app, "/docs/sub/c.bin").await, body);
    assert_eq!(read(&app, "/src/a.bin").await, new);
}

/// The start of a response body, for a failure message: a file body can be megabytes.
fn head(text: &str) -> String {
    text.chars().take(300).collect()
}
