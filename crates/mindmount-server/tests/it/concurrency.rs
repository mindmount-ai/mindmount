//! Concurrency: writers racing each other, moves and ACL changes.
//!
//! Where an interleaving can be forced, the test holds the advisory path lock the operations
//! need, waits in `pg_locks` until each one is queued behind it, and then releases it. Postgres
//! grants queued lock requests in arrival order, so the order is deterministic. The races that
//! cannot be forced run many contenders at once and assert what must hold for every outcome.

use crate::common;

use mindmount_proto::wire::IDEMPOTENCY_KEY_HEADER;
use std::future::Future;

use common::{Actor, TestApp, assert_carrier_invariant, etag_of, p};
use futures::future::join_all;
use mindmount_proto::api::{
    AclEntry, BatchResponse, EditRequest, MoveRequest, PrincipalType, SetAclRequest,
};
use mindmount_proto::delta::{DELTA_MAGIC, END, put_copy_command, put_literal_header};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{ETag, Version};
use mindmount_proto::path::FsPath;
use mindmount_server::store::advisory_locks::{lock_key, lock_paths};
use reqwest::Method;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

const WRITERS: usize = 8;
/// Writers parked on a held path lock each keep a connection. With the lock holder, the
/// other operation and the poll, they stay within the test pool of 8 connections.
const QUEUED_WRITERS: usize = 4;
const RACE_ROUNDS: usize = 12;

async fn paths(app: &TestApp) -> Vec<String> {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT path FROM nodes")
        .fetch_all(&mut *tx)
        .await
        .unwrap()
}

/// Invariant 2: no file is an ancestor of another node.
async fn assert_no_file_ancestors(app: &TestApp) {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let files: Vec<String> = sqlx::query_scalar("SELECT path FROM nodes WHERE kind = 'file'")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    for path in paths(app).await {
        let ancestors = FsPath::parse(&path).unwrap().ancestors();
        assert!(
            !ancestors
                .iter()
                .any(|a| files.iter().any(|f| f == a.as_str())),
            "{path} sits under a file"
        );
    }
}

/// Holds the exclusive path lock that writers, moves and ACL changes at or under `path` need.
async fn hold_path_lock(app: &TestApp, path: &str) -> Transaction<'static, Postgres> {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    lock_paths(&mut tx, tenant, &[p(path)], &[]).await.unwrap();
    tx
}

/// Waits until `expected` requests are queued for the advisory lock on `path`.
async fn wait_for_lock_waiters(app: &TestApp, path: &str, expected: usize) {
    let expected = i64::try_from(expected).unwrap();
    let key = lock_key(app.tenant_id().await, path);
    let what = format!("{expected} requests queued on {path}");
    common::wait_until(&what, async || {
        let waiting: i64 = sqlx::query_scalar(
            "WITH k AS (SELECT hashtextextended($1, 0) AS key)
             SELECT count(*) FROM pg_locks, k
             WHERE locktype = 'advisory' AND NOT granted AND objsubid = 1
               AND classid = ((k.key >> 32) & 4294967295)::oid
               AND objid = (k.key & 4294967295)::oid",
        )
        .bind(&key)
        .fetch_one(app.state.db.pool())
        .await
        .unwrap();
        (waiting == expected).then_some(())
    })
    .await;
}

/// Runs `first`, then `second` once `first` waits on `path`'s lock, and releases the lock once
/// both wait. Postgres then grants `first`'s locks before `second`'s.
async fn queued_in_order<A, B>(
    app: &TestApp,
    path: &str,
    first: (impl Future<Output = A>, usize),
    second: (impl Future<Output = B>, usize),
) -> (A, B) {
    let held = hold_path_lock(app, path).await;
    let (first, first_waiters) = first;
    let (second, second_waiters) = second;
    let second = async {
        wait_for_lock_waiters(app, path, first_waiters).await;
        second.await
    };
    let release = async {
        wait_for_lock_waiters(app, path, first_waiters + second_waiters).await;
        held.rollback().await.unwrap();
    };
    let (first, second, ()) = tokio::join!(first, second, release);
    (first, second)
}

async fn move_as_root(app: &TestApp, from: &str, to: &str) -> u16 {
    let body = MoveRequest {
        from: p(from),
        to: p(to),
        overwrite: false,
        target_if_match: None,
        executable: None,
    };
    app.root().move_path(&body).await.status().as_u16()
}

async fn put_all(app: &TestApp, paths: Vec<String>) -> Vec<u16> {
    join_all(paths.into_iter().map(|path| {
        let actor = app.root();
        async move { actor.put_text(&path, "x").await.status().as_u16() }
    }))
    .await
}

fn numbered(prefix: &str) -> Vec<String> {
    (0..QUEUED_WRITERS)
        .map(|i| format!("{prefix}{i}.md"))
        .collect()
}

/// The status and, for a refusal, the error body's `code`.
async fn status_and_code(response: reqwest::Response) -> (u16, Option<String>) {
    let status = response.status().as_u16();
    let body: serde_json::Value = response.json().await.unwrap();
    (status, body["code"].as_str().map(str::to_owned))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_and_folder_creation_race_has_one_winner() {
    let app = TestApp::spawn().await;
    let pairs = (0..RACE_ROUNDS).map(|round| {
        let (file, folder) = (app.root(), app.root());
        async move {
            let parent = format!("/race-{round}");
            let child = format!("{parent}/child.md");
            let (as_file, as_folder) =
                tokio::join!(file.put_text(&parent, "x"), folder.put_text(&child, "x"));
            (
                status_and_code(as_file).await,
                status_and_code(as_folder).await,
            )
        }
    });
    for (as_file, as_folder) in join_all(pairs).await {
        match (&as_file, &as_folder) {
            ((201, _), (409, Some(code))) => assert_eq!(code, "not_a_directory"),
            ((409, Some(code)), (201, _)) => assert_eq!(code, "is_a_directory"),
            _ => panic!("file {as_file:?}, folder {as_folder:?}"),
        }
    }
    assert_no_file_ancestors(&app).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_if_match_writes_have_exactly_one_winner() {
    let app = TestApp::spawn().await;
    let etag = app.root().put_text("/c.md", "v0").await.headers()["etag"]
        .to_str()
        .unwrap()
        .to_owned();
    let writes = (0..WRITERS).map(|i| {
        let etag = etag.clone();
        let actor = app.root();
        async move {
            actor
                .request(Method::PUT, &Actor::file_url("/c.md"))
                .header("if-match", etag.as_str())
                .body(format!("v{i}"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    });
    let statuses = join_all(writes).await;
    assert_eq!(
        statuses.iter().filter(|s| **s == 200).count(),
        1,
        "{statuses:?}"
    );
    assert_eq!(
        statuses.iter().filter(|s| **s == 412).count(),
        WRITERS - 1,
        "{statuses:?}"
    );
}

async fn edit(app: &TestApp, old: &str, new: &str, if_version: Option<i64>) -> u16 {
    let body = EditRequest {
        path: p("/e.md"),
        old: old.into(),
        new: new.into(),
        replace_all: false,
        if_version: if_version.map(Version::new),
    };
    app.root()
        .request(Method::POST, "/v1/edit")
        .json(&body)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_edits_with_a_version_have_exactly_one_winner() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/e.md", "draft").await;
    let edits = (0..WRITERS).map(|i| {
        let new = format!("final-{i}");
        let app = &app;
        async move { edit(app, "draft", &new, Some(1)).await }
    });
    let statuses = join_all(edits).await;
    assert_eq!(
        statuses.iter().filter(|s| **s == 200).count(),
        1,
        "{statuses:?}"
    );
    assert_eq!(
        statuses.iter().filter(|s| **s == 412).count(),
        WRITERS - 1,
        "{statuses:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_edits_lose_no_update() {
    let app = TestApp::spawn().await;
    let original: Vec<String> = (0..WRITERS).map(|i| format!("line-{i}")).collect();
    app.root().seed_text("/e.md", &original.join("\n")).await;
    let edits = original.iter().map(|line| {
        let app = &app;
        async move { edit(app, line, &format!("{line}-edited"), None).await }
    });
    let statuses = join_all(edits).await;
    assert!(statuses.iter().all(|s| *s == 200), "{statuses:?}");
    let text = app.root().get_file("/e.md").await.text().await.unwrap();
    let expected: Vec<String> = original
        .iter()
        .map(|line| format!("{line}-edited"))
        .collect();
    assert_eq!(text, expected.join("\n"));
}

/// Writes queued before the move land at the old location and move with the folder; writes
/// queued after it land at the old location afterwards. Either way each write exists once.
#[tokio::test]
async fn writes_during_a_folder_move_land_at_the_old_or_the_new_location() {
    for writes_first in [true, false] {
        let app = TestApp::spawn().await;
        app.root().seed_text("/src/seed.md", "x").await;
        let mv = move_as_root(&app, "/src", "/dst");
        let writes = put_all(&app, numbered("/src/w"));
        let (moved, written) = if writes_first {
            let (written, moved) =
                queued_in_order(&app, "/src", (writes, QUEUED_WRITERS), (mv, 1)).await;
            (moved, written)
        } else {
            queued_in_order(&app, "/src", (mv, 1), (writes, QUEUED_WRITERS)).await
        };
        assert_eq!(moved, 200);
        assert!(written.iter().all(|s| *s == 201), "{written:?}");
        let all = paths(&app).await;
        let (expected_folder, writes_folder) = if writes_first {
            ("/dst/", "/dst/w")
        } else {
            ("/src/", "/src/w")
        };
        assert!(all.iter().any(|path| path == "/dst/seed.md"), "{all:?}");
        assert_eq!(
            all.iter()
                .filter(|path| path.starts_with(writes_folder))
                .count(),
            QUEUED_WRITERS,
            "writes_first={writes_first}: {all:?}"
        );
        assert_eq!(
            all.iter()
                .filter(|path| path.starts_with("/src/") || path.starts_with("/dst/"))
                .count(),
            QUEUED_WRITERS + 1,
            "every file exists exactly once under {expected_folder}: {all:?}"
        );
        assert_carrier_invariant(&app).await;
    }
}

/// A write through a link resolves to the target's path before it locks. When the target moves
/// in between, the write sees the change under its locks and retries at the new location.
#[tokio::test]
async fn writes_through_a_link_follow_its_target_when_it_moves() {
    for writes_first in [true, false] {
        let app = TestApp::spawn().await;
        app.root().seed_text("/projects/p-1/seed.md", "x").await;
        app.link("/me/p-1", "/projects/p-1", true).await;
        let mv = move_as_root(&app, "/projects/p-1", "/archive/p-1");
        let writes = put_all(&app, numbered("/me/p-1/x"));
        let (moved, written) = if writes_first {
            let (written, moved) =
                queued_in_order(&app, "/projects/p-1", (writes, QUEUED_WRITERS), (mv, 1)).await;
            (moved, written)
        } else {
            queued_in_order(&app, "/projects/p-1", (mv, 1), (writes, QUEUED_WRITERS)).await
        };
        assert_eq!(moved, 200);
        assert!(written.iter().all(|s| *s == 201), "{written:?}");
        let all = paths(&app).await;
        assert!(
            !all.iter().any(|path| path.starts_with("/projects/p-1/")),
            "writes_first={writes_first}: nothing left at the old target: {all:?}"
        );
        assert_eq!(
            all.iter()
                .filter(|path| path.starts_with("/archive/p-1/x"))
                .count(),
            QUEUED_WRITERS,
            "writes_first={writes_first}: {all:?}"
        );
        assert_carrier_invariant(&app).await;
    }
}

/// Writes queued before the ACL change are repointed by it; writes queued after it inherit
/// the new carrier. No write lands with the carrier it saw before taking its locks.
#[tokio::test]
async fn acl_changes_during_writes_keep_invariant_six() {
    for writes_first in [true, false] {
        let app = TestApp::spawn().await;
        app.root().seed_text("/team/seed.md", "x").await;
        let body = SetAclRequest {
            path: p("/team"),
            entries: vec![AclEntry {
                principal_type: PrincipalType::User,
                principal_id: "bob".into(),
                can_read: true,
                can_write: true,
            }],
        };
        let acl = async {
            app.root()
                .request(Method::PUT, "/v1/acl")
                .json(&body)
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        };
        let writes = put_all(&app, numbered("/team/f"));
        let (set, written) = if writes_first {
            let (written, set) =
                queued_in_order(&app, "/team", (writes, QUEUED_WRITERS), (acl, 1)).await;
            (set, written)
        } else {
            queued_in_order(&app, "/team", (acl, 1), (writes, QUEUED_WRITERS)).await
        };
        assert_eq!(set, 200);
        assert!(written.iter().all(|s| *s == 201), "{written:?}");
        assert_carrier_invariant(&app).await;
        for path in numbered("/team/f") {
            common::assert_refused(
                app.user("alice").get_file(&path).await,
                404,
                ErrorCode::NotFound,
            )
            .await;
            assert_eq!(
                app.user("bob").get_file(&path).await.status(),
                200,
                "{path}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_batches_claiming_one_external_key_have_one_winner() {
    let app = TestApp::spawn().await;
    for round in 0..RACE_ROUNDS {
        let key = format!("src:race-{round}");
        let batches = (0..WRITERS).map(|writer| {
            let items = serde_json::json!({"items": [{
                "op": "put",
                "path": format!("/kb/{round}/{writer}.md"),
                "body": "b",
                "external_key": key,
            }]});
            let form = reqwest::multipart::Form::new()
                .text("items", items.to_string())
                .part("b", reqwest::multipart::Part::bytes(b"x".to_vec()));
            let actor = app.root();
            async move {
                let response = actor
                    .request(Method::POST, "/v1/batch")
                    .multipart(form)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), 200);
                let answer: BatchResponse = response.json().await.unwrap();
                let item = &answer.items[0];
                (item.status, item.error.as_ref().map(|error| error.code))
            }
        });
        let outcomes = join_all(batches).await;
        let winners = outcomes.iter().filter(|(status, _)| *status == 201).count();
        assert_eq!(winners, 1, "{outcomes:?}");
        let conflicts = outcomes
            .iter()
            .filter(|(status, code)| {
                *status == 409 && *code == Some(ErrorCode::ExternalKeyConflict)
            })
            .count();
        assert_eq!(conflicts, WRITERS - 1, "{outcomes:?}");
    }
    let keyed: Vec<String> = paths(&app)
        .await
        .into_iter()
        .filter(|p| p.starts_with("/kb/"))
        .collect();
    assert_eq!(keyed.len(), RACE_ROUNDS, "{keyed:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn if_match_reads_racing_a_write_never_mix_versions() {
    let app = TestApp::spawn().await;
    let old_etag = app.root().put_text("/m.md", "old content").await.headers()["etag"]
        .to_str()
        .unwrap()
        .to_owned();
    let reads = (0..WRITERS).map(|_| {
        let etag = old_etag.clone();
        let actor = app.root();
        async move {
            let response = actor
                .request(Method::GET, &Actor::file_url("/m.md"))
                .header("if-match", etag.as_str())
                .send()
                .await
                .unwrap();
            let status = response.status().as_u16();
            let served_etag = response
                .headers()
                .get("etag")
                .map(|value| value.to_str().unwrap().to_owned());
            (status, served_etag, response.text().await.unwrap())
        }
    });
    let writer = app.root();
    let write = writer.put_text("/m.md", "new content");
    let (answers, _) = futures::future::join(join_all(reads), write).await;
    for (status, served_etag, body) in answers {
        match status {
            200 => {
                assert_eq!(served_etag.as_deref(), Some(old_etag.as_str()));
                assert_eq!(body, "old content");
            }
            412 => {}
            other => panic!("unexpected status {other}: {body}"),
        }
    }
}

#[tokio::test]
async fn a_retry_racing_its_first_attempt_answers_the_same_result() {
    let app = TestApp::spawn().await;
    let etag = etag_of(&app.root().put_text("/c.md", "v0").await);
    let key = Uuid::new_v4();
    let attempt = || {
        let actor = app.root();
        let etag = etag.clone();
        async move {
            let response = actor
                .request(Method::PUT, &Actor::file_url("/c.md"))
                .header("if-match", etag.as_str())
                .header(IDEMPOTENCY_KEY_HEADER, key.to_string())
                .body("v1")
                .send()
                .await
                .unwrap();
            (response.status().as_u16(), etag_of(&response))
        }
    };
    let (first, second) = queued_in_order(&app, "/c.md", (attempt(), 1), (attempt(), 1)).await;
    assert_eq!(first.0, 200);
    assert_eq!(first, second);
}

async fn conditional_replace(app: &TestApp, target_etag: ETag) -> u16 {
    let body = MoveRequest {
        from: p("/tmp.md"),
        to: p("/t.md"),
        overwrite: true,
        target_if_match: Some(target_etag),
        executable: None,
    };
    app.root()
        .request(Method::POST, "/v1/move")
        .json(&body)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

async fn write_if_match(app: &TestApp, etag: ETag) -> u16 {
    app.root()
        .request(Method::PUT, &Actor::file_url("/t.md"))
        .header("if-match", etag.as_str())
        .body("written")
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn a_conditional_replace_and_a_write_to_its_target_have_one_winner_in_either_order() {
    for move_first in [false, true] {
        let app = TestApp::spawn().await;
        app.root().seed_text("/tmp.md", "moved").await;
        let etag = etag_of(&app.root().put_text("/t.md", "v0").await);
        let (moved, written) = if move_first {
            queued_in_order(
                &app,
                "/t.md",
                (conditional_replace(&app, etag.clone()), 1),
                (write_if_match(&app, etag.clone()), 1),
            )
            .await
        } else {
            let (written, moved) = queued_in_order(
                &app,
                "/t.md",
                (write_if_match(&app, etag.clone()), 1),
                (conditional_replace(&app, etag.clone()), 1),
            )
            .await;
            (moved, written)
        };
        let mut statuses = [moved, written];
        statuses.sort_unstable();
        assert_eq!(statuses, [200, 412], "move first: {move_first}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_deltas_on_one_version_have_exactly_one_winner() {
    let app = TestApp::spawn().await;
    let etag = etag_of(&app.root().put_text("/log.md", "base").await);
    let deltas = (0..WRITERS).map(|i| {
        let etag = etag.clone();
        let actor = app.root();
        let mut delta = DELTA_MAGIC.to_vec();
        put_copy_command(&mut delta, 0, 4);
        let tail = format!("+{i}");
        put_literal_header(&mut delta, tail.len() as u64);
        delta.extend_from_slice(tail.as_bytes());
        delta.push(END);
        async move {
            actor
                .request(Method::PATCH, &Actor::file_url("/log.md"))
                .header("if-match", etag.as_str())
                .body(delta)
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    });
    let statuses = join_all(deltas).await;
    assert_eq!(
        statuses.iter().filter(|s| **s == 200).count(),
        1,
        "{statuses:?}"
    );
    assert_eq!(statuses.iter().filter(|s| **s == 412).count(), WRITERS - 1);
    let content = app.root().get_file("/log.md").await.text().await.unwrap();
    assert!(
        content.starts_with("base+") && content.len() == "base+0".len(),
        "{content}"
    );
}
