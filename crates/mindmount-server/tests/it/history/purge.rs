//! Purge (spec 10): an admin removes the past under a folder (the versions at or below the
//! path, and those of the files now there), never a file's present version and never an
//! open folder row. Every chunk id a removed version held is queued, and the delete worker
//! deletes only the ones no node and no version holds, so the versions left keep their
//! content.
//!
//! "spec" names `docs/specs/2026-11-13-file-history.md`; "spec N" is its design section N.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use mindmount_proto::api::{MoveRequest, PurgeRequest, PurgeResponse};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{ChangeId, NodeId};
use mindmount_proto::wire::At;
use mindmount_proto::wire::routes::{ANCHORS, HISTORY_PURGE};
use reqwest::Method;

use super::invariant;
use super::policy::{folder_rows, history_on, version_count};
use super::write::{VersionRow, contents, delete, kinds, large, seed, versions_at};
use super::{changes, historian};
use crate::blobs::{chunk_ids, queued};
use crate::common::{self, Actor, TestApp, assert_refused, clock, p};
use crate::object_queue::{PAST_THE_GRACE_MINUTES, delete_pass};
use mindmount_server::store::object_queue::DeletePass;
use uuid::Uuid;

/// The size of each large file the tests write: one byte over the inline limit.
const LARGE_BYTES: u64 = mindmount_proto::DEFAULT_INLINE_MAX_BYTES as u64 + 1;

fn request(path: &str) -> PurgeRequest {
    PurgeRequest {
        path: p(path),
        before: None,
        dry_run: false,
    }
}

async fn post(actor: &Actor<'_>, body: &PurgeRequest) -> reqwest::Response {
    actor
        .request(Method::POST, HISTORY_PURGE)
        .json(body)
        .send()
        .await
        .unwrap()
}

/// Purges as root; it must succeed. Then checks the invariant.
async fn purge(app: &TestApp, body: &PurgeRequest) -> PurgeResponse {
    let response = post(&app.root(), body).await;
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    invariant::check(app, None).await;
    serde_json::from_str(&text).unwrap()
}

/// Two saves a test means as two versions, at distinct times: the next one starts a new
/// minute.
async fn next_minute(app: &TestApp) {
    clock::age(app, 2).await;
    invariant::check(app, None).await;
}

/// Moves `from` to `to` as root, then checks the invariant.
async fn move_to(app: &TestApp, from: &str, to: &str) {
    let body = MoveRequest {
        from: p(from),
        to: p(to),
        overwrite: false,
        target_if_match: None,
        executable: None,
    };
    let response = app.root().move_path(&body).await;
    assert!(response.status().is_success(), "{}", response.status());
    invariant::check(app, None).await;
}

/// The tenant's newest change and its time.
async fn latest(app: &TestApp) -> (i64, DateTime<Utc>) {
    let tenant = app.tenant_id().await;
    sqlx::query_as(
        "SELECT id, created_at FROM changes WHERE tenant_id = $1 ORDER BY id DESC LIMIT 1",
    )
    .bind(tenant)
    .fetch_one(app.owner_pool().await)
    .await
    .unwrap()
}

async fn created_at(app: &TestApp, change: i64) -> DateTime<Utc> {
    let tenant = app.tenant_id().await;
    sqlx::query_scalar("SELECT created_at FROM changes WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(change)
        .fetch_one(app.owner_pool().await)
        .await
        .unwrap()
}

fn chunk_sets(versions: &[VersionRow]) -> Vec<Option<BTreeSet<Uuid>>> {
    versions.iter().map(VersionRow::chunk_set).collect()
}

/// Runs the delete worker once the queue is past its grace; it deletes nothing a row holds.
async fn worker_pass(app: &TestApp) -> DeletePass {
    clock::age(app, PAST_THE_GRACE_MINUTES).await;
    let pass = delete_pass(app).await;
    common::bucket::assert_every_chunk_accounted_for(app).await;
    pass
}

/// A purge row as the table owner reads it: its node, carrier, path and context.
#[derive(Debug, sqlx::FromRow)]
struct PurgeRow {
    node_id: NodeId,
    acl_node_id: NodeId,
    path: String,
    context: Option<serde_json::Value>,
}

async fn purge_rows(app: &TestApp) -> Vec<PurgeRow> {
    let tenant = app.tenant_id().await;
    sqlx::query_as(
        "SELECT node_id, acl_node_id, path, context FROM changes
         WHERE tenant_id = $1 AND op = 'purge' ORDER BY id",
    )
    .bind(tenant)
    .fetch_all(app.owner_pool().await)
    .await
    .unwrap()
}

/// The id and carrier of the node at `path`.
async fn node_and_carrier(app: &TestApp, path: &str) -> (NodeId, NodeId) {
    let tenant = app.tenant_id().await;
    sqlx::query_as("SELECT id, acl_node_id FROM nodes WHERE tenant_id = $1 AND path = $2")
        .bind(tenant)
        .bind(path)
        .fetch_one(app.owner_pool().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn purge_removes_the_past_and_keeps_the_present() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    seed(&app, "/docs/a.md", "two").await;
    large(&app, "/docs/big.bin", 1).await;
    let old = chunk_ids(&app, "/docs/big.bin").await;
    large(&app, "/docs/big.bin", 2).await;
    let new = chunk_ids(&app, "/docs/big.bin").await;
    seed(&app, "/elsewhere/c.md", "c").await;

    let purged = purge(&app, &request("/docs")).await;
    assert_eq!(
        purged,
        PurgeResponse {
            versions: 2,
            bytes: 3 + LARGE_BYTES,
        },
        "a.md's \"one\" and big.bin's first content"
    );
    assert_eq!(
        contents(&versions_at(&app, "/docs/a.md").await),
        [Some(&b"two"[..])],
        "the present version stays"
    );
    assert_eq!(
        chunk_sets(&versions_at(&app, "/docs/big.bin").await),
        [Some(new.clone())]
    );
    assert_eq!(queued(&app).await, old);
    assert_eq!(chunk_ids(&app, "/docs/big.bin").await, new);

    let again = purge(&app, &request("/docs")).await;
    assert_eq!(again, PurgeResponse::default(), "only the present is left");
    assert_eq!(version_count(&app).await, 2);
}

#[tokio::test]
async fn purge_before_a_moment() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    for file in ["/docs/a.md", "/docs/b.md"] {
        seed(&app, file, "one").await;
        next_minute(&app).await;
    }
    seed(&app, "/docs/a.md", "two").await;
    let (by_change, _) = latest(&app).await;
    next_minute(&app).await;
    seed(&app, "/docs/b.md", "two").await;
    let (b_two, _) = latest(&app).await;
    next_minute(&app).await;
    seed(&app, "/docs/a.md", "three").await;
    next_minute(&app).await;
    seed(&app, "/docs/b.md", "three").await;

    let by_id = PurgeRequest {
        before: Some(At::Change(ChangeId::new(by_change))),
        ..request("/docs/a.md")
    };
    assert_eq!(purge(&app, &by_id).await.versions, 1);
    assert_eq!(
        contents(&versions_at(&app, "/docs/a.md").await),
        [Some(&b"two"[..]), Some(&b"three"[..])],
        "what started at the change itself stays"
    );

    // Read after the clock moved: the time b.md's "two" was written, as it is stored now.
    let by_time = created_at(&app, b_two).await;
    let by_moment = PurgeRequest {
        before: Some(At::Time(by_time)),
        ..request("/docs/b.md")
    };
    assert_eq!(purge(&app, &by_moment).await.versions, 1);
    assert_eq!(
        contents(&versions_at(&app, "/docs/b.md").await),
        [Some(&b"two"[..]), Some(&b"three"[..])],
        "what started at that time itself stays"
    );
}

#[tokio::test]
async fn dry_run_counts_without_removing() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    seed(&app, "/docs/a.md", "two").await;
    large(&app, "/docs/big.bin", 1).await;
    let deleted = chunk_ids(&app, "/docs/big.bin").await;
    delete(&app, "/docs/big.bin").await;
    let before = version_count(&app).await;

    let dry = PurgeRequest {
        dry_run: true,
        ..request("/docs")
    };
    let counted = purge(&app, &dry).await;
    assert_eq!(
        counted,
        PurgeResponse {
            versions: 3,
            bytes: 3 + LARGE_BYTES,
        }
    );
    assert_eq!(version_count(&app).await, before, "nothing removed");
    assert_eq!(queued(&app).await, deleted, "a dry run queues nothing");
    assert!(
        purge_rows(&app).await.is_empty(),
        "a dry run is not audited"
    );

    assert_eq!(purge(&app, &request("/docs")).await, counted);
}

/// A file that only passed through the purged folder keeps the content of its older
/// versions, written before it came in, inline and in S3.
#[tokio::test]
async fn purge_by_path_keeps_content_of_older_versions() {
    let app = TestApp::spawn().await;
    history_on(&app, "/w", 30).await;
    seed(&app, "/w/x/f.md", "one").await;
    large(&app, "/w/x/big.bin", 1).await;
    let first = chunk_ids(&app, "/w/x/big.bin").await;
    move_to(&app, "/w/x/f.md", "/w/mid/f.md").await;
    move_to(&app, "/w/x/big.bin", "/w/mid/big.bin").await;
    seed(&app, "/w/mid/f.md", "two").await;
    large(&app, "/w/mid/big.bin", 2).await;
    let second = chunk_ids(&app, "/w/mid/big.bin").await;
    move_to(&app, "/w/mid/f.md", "/w/y/f.md").await;
    move_to(&app, "/w/mid/big.bin", "/w/y/big.bin").await;

    let purged = purge(&app, &request("/w/mid")).await;
    assert_eq!(
        purged.versions, 4,
        "the move-in and save versions of each file"
    );
    assert!(versions_at(&app, "/w/mid/f.md").await.is_empty());
    assert!(versions_at(&app, "/w/mid/big.bin").await.is_empty());
    assert_eq!(
        contents(&versions_at(&app, "/w/x/f.md").await),
        [Some(&b"one"[..])]
    );
    assert_eq!(
        chunk_sets(&versions_at(&app, "/w/x/big.bin").await),
        [Some(first.clone())]
    );
    let pass = worker_pass(&app).await;
    assert_eq!(
        pass.deleted, 0,
        "the first chunks have a version at /w/x, the second the live file"
    );

    // A file's own past follows it: a purge of its current folder takes its versions from
    // every folder it passed through, and keeps its present.
    let purged = purge(&app, &request("/w/y")).await;
    assert_eq!(purged.versions, 2, "the creates at /w/x");
    assert_eq!(kinds(&versions_at(&app, "/w/y/f.md").await), ["move"]);
    assert_eq!(
        chunk_sets(&versions_at(&app, "/w/y/big.bin").await),
        [Some(second.clone())]
    );
    assert_eq!(queued(&app).await, first);
    assert_eq!(worker_pass(&app).await.deleted, first.len());
    let objects = common::bucket::object_ids(&app).await;
    assert!(objects.is_disjoint(&first) && objects.is_superset(&second));
}

#[tokio::test]
async fn purge_keeps_the_chunks_the_live_file_or_a_kept_version_holds() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    history_on(&app, "/a", 30).await;
    history_on(&app, "/b", 30).await;

    // The live file holds the chunks of the version purged.
    large(&app, "/docs/live.bin", 1).await;
    let live = chunk_ids(&app, "/docs/live.bin").await;
    move_to(&app, "/docs/live.bin", "/plain/live.bin").await;
    assert_eq!(purge(&app, &request("/docs")).await.versions, 1);
    assert_eq!(
        queued(&app).await,
        live,
        "queued, though the live file holds them"
    );
    assert_eq!(worker_pass(&app).await.deleted, 0);
    assert_eq!(chunk_ids(&app, "/plain/live.bin").await, live);

    // A version outside the purged folder shares the chunks.
    large(&app, "/a/big.bin", 1).await;
    let shared = chunk_ids(&app, "/a/big.bin").await;
    move_to(&app, "/a/big.bin", "/b/big.bin").await;
    large(&app, "/b/big.bin", 2).await;
    assert_eq!(purge(&app, &request("/a")).await.versions, 1);
    assert_eq!(
        chunk_sets(&versions_at(&app, "/b/big.bin").await)[0],
        Some(shared.clone())
    );
    assert_eq!(
        worker_pass(&app).await.deleted,
        0,
        "the move version at /b keeps them"
    );

    assert_eq!(purge(&app, &request("/b")).await.versions, 1);
    assert_eq!(queued(&app).await, shared);
    assert_eq!(worker_pass(&app).await.deleted, shared.len());
}

#[tokio::test]
async fn purge_removes_ended_folder_rows_only() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/gone/a.md", "a").await;
    seed(&app, "/docs/kept/b.md", "b").await;
    delete(&app, "/docs/gone/a.md").await;
    let (between, _) = latest(&app).await;
    seed(&app, "/docs/late/c.md", "c").await;
    delete(&app, "/docs/late/c.md").await;
    assert_eq!(folder_rows(&app, "/docs/gone").await.len(), 1);
    assert_eq!(folder_rows(&app, "/docs/late").await.len(), 1);

    let early = PurgeRequest {
        before: Some(At::Change(ChangeId::new(between))),
        ..request("/docs")
    };
    purge(&app, &early).await;
    assert!(folder_rows(&app, "/docs/gone").await.is_empty());
    assert_eq!(
        folder_rows(&app, "/docs/late").await.len(),
        1,
        "it started after `before`"
    );

    purge(&app, &request("/docs")).await;
    assert!(folder_rows(&app, "/docs/late").await.is_empty());
    let open = folder_rows(&app, "/docs/kept").await;
    assert_eq!(open.len(), 1);
    assert!(!open[0].1, "an open folder row stays");
}

#[tokio::test]
async fn purge_of_a_deleted_files_versions() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    large(&app, "/docs/big.bin", 1).await;
    let ids = chunk_ids(&app, "/docs/big.bin").await;
    delete(&app, "/docs/big.bin").await;
    assert_eq!(
        kinds(&versions_at(&app, "/docs/big.bin").await),
        ["create", "delete"]
    );

    let purged = purge(&app, &request("/docs")).await;
    assert_eq!(
        purged,
        PurgeResponse {
            versions: 2,
            bytes: LARGE_BYTES,
        },
        "a deleted file has no present: its delete version goes too"
    );
    assert_eq!(version_count(&app).await, 0);
    assert_eq!(queued(&app).await, ids);
}

#[tokio::test]
async fn over_the_cap_is_too_large_with_a_hint() {
    let app = TestApp::spawn_with(|config| config.limits.listing.max_subtree_nodes = 2).await;
    history_on(&app, "/docs", 30).await;
    for file in ["/docs/a.md", "/docs/b.md", "/docs/c.md"] {
        seed(&app, file, "one").await;
        seed(&app, file, "two").await;
    }
    let before = version_count(&app).await;

    for dry_run in [false, true] {
        let body = PurgeRequest {
            dry_run,
            ..request("/docs")
        };
        let refused =
            assert_refused(post(&app.root(), &body).await, 413, ErrorCode::TooLarge).await;
        invariant::check(&app, None).await;
        assert!(
            refused.message.contains("subfolder") && refused.message.contains("before"),
            "{}",
            refused.message
        );
    }
    assert_eq!(version_count(&app).await, before, "nothing removed");
    assert!(purge_rows(&app).await.is_empty());

    let narrower = purge(&app, &request("/docs/a.md")).await;
    assert_eq!(narrower.versions, 1, "a narrower purge fits");
}

/// Restricts `path` to `user` as root, then checks the invariant.
async fn restrict(app: &TestApp, path: &str, user: &str) {
    app.restrict(path, user).await;
    invariant::check(app, None).await;
}

#[tokio::test]
async fn purge_writes_one_admin_only_audit_row() {
    let app = TestApp::spawn().await;
    restrict(&app, "/docs", "alice").await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    seed(&app, "/docs/a.md", "two").await;
    seed(&app, "/docs/sub/b.md", "one").await;
    seed(&app, "/docs/sub/b.md", "two").await;
    let (docs, docs_carrier) = node_and_carrier(&app, "/docs").await;
    assert_eq!(docs_carrier, docs, "/docs carries its own ACL");

    // A path with no node of its own (an implicit folder): the nearest anchor above it.
    let implicit = purge(&app, &request("/docs/sub")).await;
    let folder = purge(&app, &request("/docs")).await;
    assert_eq!((implicit.versions, folder.versions), (1, 1));

    let rows = purge_rows(&app).await;
    assert_eq!(rows.len(), 2, "one row per purge: {rows:?}");
    for (row, path, purged) in [
        (&rows[0], "/docs/sub", implicit),
        (&rows[1], "/docs", folder),
    ] {
        assert_eq!(row.path, path);
        assert_eq!(row.node_id, docs, "{path}");
        assert_eq!(
            row.acl_node_id, docs_carrier,
            "{path}: the path's current carrier"
        );
        let context = row.context.as_ref().unwrap();
        assert_eq!(context["versions"], purged.versions, "{context}");
        assert_eq!(context["bytes"], purged.bytes, "{context}");
    }

    let alice = changes(historian(&app, "alice"), "/docs", true).await;
    assert!(
        alice
            .changes
            .iter()
            .all(|change| change.op.as_str() != "purge"),
        "a purge row is for admins only"
    );
    let root = changes(app.root(), "/docs", true).await;
    assert_eq!(
        root.changes
            .iter()
            .filter(|change| change.op.as_str() == "purge")
            .count(),
        2
    );
}

#[tokio::test]
async fn purge_needs_admin() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    seed(&app, "/docs/a.md", "two").await;

    let writer = app
        .user("alice")
        .scope("fs:read fs:write fs:history fs:versions");
    assert_refused(
        post(&writer, &request("/docs")).await,
        403,
        ErrorCode::Forbidden,
    )
    .await;
    invariant::check(&app, None).await;
    assert_eq!(version_count(&app).await, 2, "nothing removed");

    let admin = app.user("alice").scope(common::ADMIN_SCOPES);
    let response = post(&admin, &request("/docs")).await;
    assert_eq!(response.status(), 200);
    invariant::check(&app, None).await;
    assert_eq!(version_count(&app).await, 1);
}

/// A file path: the row's node is the file, its carrier the file's own, inherited from the
/// restricted folder, so the two differ.
#[tokio::test]
async fn a_file_purge_row_names_the_file_and_its_carrier() {
    let app = TestApp::spawn().await;
    restrict(&app, "/docs", "alice").await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    seed(&app, "/docs/a.md", "two").await;
    let (file, file_carrier) = node_and_carrier(&app, "/docs/a.md").await;
    let (docs, _) = node_and_carrier(&app, "/docs").await;
    assert_eq!(file_carrier, docs, "the file inherits /docs's ACL");

    assert_eq!(purge(&app, &request("/docs/a.md")).await.versions, 1);
    let rows = purge_rows(&app).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].path, "/docs/a.md");
    assert_eq!(rows[0].node_id, file);
    assert_eq!(rows[0].acl_node_id, docs);
    assert_ne!(rows[0].node_id, rows[0].acl_node_id);
}

/// `fs:admin` never bypasses a token's `paths`: outside them, through a link out of them, or
/// beside them, a purge is refused and removes nothing.
#[tokio::test]
async fn admin_tokens_keep_their_paths_restriction_on_purge() {
    let app = TestApp::spawn().await;
    let issuer = app.issuer();
    let boss = issuer.token(&app.tenant, "boss", common::ADMIN_SCOPES, None);
    let scoped = issuer.token(&app.tenant, "scoped", common::ADMIN_SCOPES, Some(&["/a"]));
    let unrestricted = app.with_token(&boss);
    for folder in ["/secret", "/b", "/a/inside"] {
        let on = unrestricted
            .request(Method::PUT, ANCHORS)
            .json(&serde_json::json!({"path": folder, "history": "on", "window_days": 30}))
            .send()
            .await
            .unwrap();
        assert_eq!(on.status(), 200, "{folder}");
        invariant::check(&app, None).await;
        for body in ["one", "two"] {
            unrestricted
                .seed_text(&format!("{folder}/f.md"), body)
                .await;
            invariant::check(&app, None).await;
        }
    }
    app.db_insert_link("/a/out", "/secret", true).await;
    invariant::check(&app, None).await;
    let before = version_count(&app).await;

    let scoped_actor = app.with_token(&scoped);
    for path in ["/secret", "/a/out", "/b"] {
        for dry_run in [false, true] {
            let body = PurgeRequest {
                dry_run,
                ..request(path)
            };
            assert_refused(post(&scoped_actor, &body).await, 403, ErrorCode::Forbidden).await;
            invariant::check(&app, None).await;
        }
    }
    assert_eq!(version_count(&app).await, before, "nothing removed");
    assert!(purge_rows(&app).await.is_empty());

    let inside = post(&scoped_actor, &request("/a/inside")).await;
    assert_eq!(inside.status(), 200, "inside its paths the token purges");
    invariant::check(&app, None).await;
    assert_eq!(version_count(&app).await, before - 1);
}
