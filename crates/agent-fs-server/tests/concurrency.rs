//! Concurrency: writers racing each other, moves, ACL changes and the blob sweep.
//!
//! Where an interleaving can be forced, the test holds the advisory path lock the operations
//! need, waits in `pg_locks` until each one is queued behind it, and then releases it. Postgres
//! grants queued lock requests in arrival order, so the order is deterministic. The races that
//! cannot be forced run many contenders at once and assert what must hold for every outcome.

mod common;

use agent_fs_proto::wire::IDEMPOTENCY_KEY_HEADER;
use std::future::Future;
use std::time::Duration;

use agent_fs_proto::api::{
    AclEntry, EditRequest, MoveRequest, PrincipalType, PutAnchorRequest, RestoreRequest,
    SetAclRequest, VersionsResponse, WriteBatchItem, WriteBatchRequest,
};
use agent_fs_proto::path::FsPath;
use agent_fs_server::blobs::BlobKey;
use agent_fs_server::jobs::{DELETE_LOCKED_SQL, LOCK_UNREFERENCED_SQL, sweep_unreferenced_blobs};
use agent_fs_server::store::locks::{lock_key, lock_paths};
use chrono::{DateTime, Utc};
use common::{Actor, TestApp, assert_carrier_invariant, etag_of, link, p};
use futures::future::join_all;
use reqwest::Method;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

const LOCK_WAIT_POLL: Duration = Duration::from_millis(10);
const LOCK_WAIT_LIMIT: Duration = Duration::from_secs(20);
const WRITERS: usize = 8;
/// Writers parked on a held path lock each keep a connection. With the lock holder, the
/// other operation and the poll, they stay within the test pool of 8 connections.
const QUEUED_WRITERS: usize = 4;
const RACE_ROUNDS: usize = 12;
const BLOB_SIZE: usize = 300_000;
const AGE_BLOBS_SQL: &str =
    "UPDATE blobs SET last_used_at = now() - interval '2 hours' WHERE tenant_id = $1";

async fn paths(app: &TestApp) -> Vec<String> {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT path FROM nodes")
        .fetch_all(&mut *tx)
        .await
        .unwrap()
}

/// Invariant 2: no file is an ancestor of another node.
async fn assert_no_file_ancestors(app: &TestApp) {
    let tenant = app.tenant_uuid().await;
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

/// Invariant 7: every blob a committed node or snapshot references has its object.
async fn assert_referenced_blobs_have_objects(app: &TestApp) {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT b.object_key FROM blobs b
         WHERE EXISTS (SELECT 1 FROM nodes n WHERE n.blob_sha256 = b.sha256)
            OR EXISTS (SELECT 1 FROM snapshots s WHERE s.blob_sha256 = b.sha256)",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    assert!(!keys.is_empty());
    for key in keys {
        let object = app
            .state
            .blobs
            .head(&BlobKey::from_stored(key.clone()))
            .await
            .unwrap();
        assert!(object.is_some(), "{key} is referenced but has no object");
    }
}

/// Holds the exclusive path lock that writers, moves and ACL changes at or under `path` need.
async fn hold_path_lock(app: &TestApp, path: &str) -> Transaction<'static, Postgres> {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    lock_paths(&mut tx, tenant, &[p(path)], &[]).await.unwrap();
    tx
}

/// Waits until `expected` requests are queued for the advisory lock on `path`.
async fn wait_for_lock_waiters(app: &TestApp, path: &str, expected: i64) {
    let key = lock_key(app.tenant_uuid().await, path);
    let started = std::time::Instant::now();
    loop {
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
        if waiting == expected {
            return;
        }
        assert!(
            started.elapsed() < LOCK_WAIT_LIMIT,
            "{waiting} of {expected} requests queued on {path}"
        );
        tokio::time::sleep(LOCK_WAIT_POLL).await;
    }
}

/// Runs `first`, then `second` once `first` waits on `path`'s lock, and releases the lock once
/// both wait. Postgres then grants `first`'s locks before `second`'s.
async fn queued_in_order<A, B>(
    app: &TestApp,
    path: &str,
    first: (impl Future<Output = A>, i64),
    second: (impl Future<Output = B>, i64),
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

#[tokio::test]
async fn file_and_folder_creation_race_has_one_winner() {
    let app = TestApp::spawn().await;
    let pairs = (0..RACE_ROUNDS).map(|round| {
        let (file, folder) = (app.root(), app.root());
        async move {
            let parent = format!("/race-{round}");
            let child = format!("{parent}/child.md");
            let (as_file, as_folder) =
                tokio::join!(file.put_text(&parent, "x"), folder.put_text(&child, "x"));
            (as_file.status().as_u16(), as_folder.status().as_u16())
        }
    });
    for (as_file, as_folder) in join_all(pairs).await {
        let mut statuses = [as_file, as_folder];
        statuses.sort_unstable();
        assert_eq!(statuses, [201, 409], "file {as_file}, folder {as_folder}");
    }
    assert_no_file_ancestors(&app).await;
}

#[tokio::test]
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
                .header("if-match", etag)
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
        if_version,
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

#[tokio::test]
async fn concurrent_edits_with_a_version_have_exactly_one_winner() {
    let app = TestApp::spawn().await;
    app.root().put_text("/e.md", "draft").await;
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

#[tokio::test]
async fn concurrent_edits_lose_no_update() {
    let app = TestApp::spawn().await;
    let original: Vec<String> = (0..WRITERS).map(|i| format!("line-{i}")).collect();
    app.root().put_text("/e.md", &original.join("\n")).await;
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
        app.root().put_text("/src/seed.md", "x").await;
        let mv = move_as_root(&app, "/src", "/dst");
        let writes = put_all(&app, numbered("/src/w"));
        let (moved, written) = if writes_first {
            let (written, moved) =
                queued_in_order(&app, "/src", (writes, QUEUED_WRITERS as i64), (mv, 1)).await;
            (moved, written)
        } else {
            queued_in_order(&app, "/src", (mv, 1), (writes, QUEUED_WRITERS as i64)).await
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
        app.root().put_text("/projects/p-1/seed.md", "x").await;
        link(&app, "/me/p-1", "/projects/p-1", true).await;
        let mv = move_as_root(&app, "/projects/p-1", "/archive/p-1");
        let writes = put_all(&app, numbered("/me/p-1/x"));
        let (moved, written) = if writes_first {
            let (written, moved) = queued_in_order(
                &app,
                "/projects/p-1",
                (writes, QUEUED_WRITERS as i64),
                (mv, 1),
            )
            .await;
            (moved, written)
        } else {
            queued_in_order(
                &app,
                "/projects/p-1",
                (mv, 1),
                (writes, QUEUED_WRITERS as i64),
            )
            .await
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
        app.root().put_text("/team/seed.md", "x").await;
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
                queued_in_order(&app, "/team", (writes, QUEUED_WRITERS as i64), (acl, 1)).await;
            (set, written)
        } else {
            queued_in_order(&app, "/team", (acl, 1), (writes, QUEUED_WRITERS as i64)).await
        };
        assert_eq!(set, 200);
        assert!(written.iter().all(|s| *s == 201), "{written:?}");
        assert_carrier_invariant(&app).await;
        for path in numbered("/team/f") {
            assert_eq!(
                app.user("alice").get_file(&path).await.status(),
                404,
                "{path}"
            );
            assert_eq!(
                app.user("bob").get_file(&path).await.status(),
                200,
                "{path}"
            );
        }
    }
}

#[tokio::test]
async fn concurrent_batches_claiming_one_external_key_have_one_winner() {
    let app = TestApp::spawn().await;
    for round in 0..RACE_ROUNDS {
        let key = format!("src:race-{round}");
        let batches = (0..WRITERS).map(|writer| {
            let body = WriteBatchRequest {
                items: vec![WriteBatchItem {
                    path: p(&format!("/kb/{round}/{writer}.md")),
                    content: "x".into(),
                    media_type: None,
                    external_key: Some(key.clone()),
                    metadata: None,
                    if_version: None,
                }],
            };
            let actor = app.root();
            async move {
                let response = actor
                    .request(Method::POST, "/v1/write-batch")
                    .json(&body)
                    .send()
                    .await
                    .unwrap();
                let status = response.status().as_u16();
                let body: serde_json::Value = response.json().await.unwrap();
                (status, body["code"].as_str().map(str::to_owned))
            }
        });
        let outcomes = join_all(batches).await;
        let winners = outcomes.iter().filter(|(status, _)| *status == 200).count();
        assert_eq!(winners, 1, "{outcomes:?}");
        let conflicts = outcomes
            .iter()
            .filter(|(status, code)| {
                *status == 409 && code.as_deref() == Some("external_key_conflict")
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

/// A blob file whose first version lives only in a snapshot, aged past the sweep's grace.
/// Returns the snapshot's change id.
async fn blob_only_in_a_snapshot(app: &TestApp) -> i64 {
    let anchor = PutAnchorRequest {
        path: p("/kept"),
        snapshots: Some(true),
    };
    let response = app
        .root()
        .request(Method::PUT, "/v1/anchors")
        .json(&anchor)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    for fill in [5u8, 6] {
        let response = app
            .root()
            .request(Method::PUT, &Actor::file_url("/kept/r.bin"))
            .body(vec![fill; BLOB_SIZE])
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "{}", response.status());
    }
    let versions: VersionsResponse = app
        .root()
        .request(Method::GET, "/v1/versions")
        .query(&[("path", "/kept/r.bin")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    app.owner_sql(AGE_BLOBS_SQL).await;
    versions.versions.last().unwrap().change_id
}

async fn restore_in_place(app: &TestApp, change_id: i64) -> u16 {
    let body = RestoreRequest {
        change_id,
        path: None,
        if_version: None,
    };
    app.root()
        .request(Method::POST, "/v1/restore")
        .json(&body)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// Restore reads the snapshot first and writes in a second transaction. Holding the file's
/// path lock parks restore between the two, after it refreshed the blob's `last_used_at`;
/// retention and the sweep then run, and the blob survives until restore references it.
#[tokio::test]
async fn restore_racing_the_sweep_keeps_the_blob_it_touched() {
    let app = TestApp::spawn().await;
    let change_id = blob_only_in_a_snapshot(&app).await;
    let tenant = app.tenant_uuid().await;
    let grace = Duration::from_secs(app.state.config.jobs.unreferenced_grace_secs);

    let held = hold_path_lock(&app, "/kept/r.bin").await;
    let sweep_while_parked = async {
        wait_for_lock_waiters(&app, "/kept/r.bin", 1).await;
        app.owner_sql("DELETE FROM snapshots WHERE tenant_id = $1")
            .await;
        let swept = sweep_unreferenced_blobs(&app.state, tenant, grace)
            .await
            .unwrap();
        held.rollback().await.unwrap();
        swept
    };
    let (restored, swept) = tokio::join!(restore_in_place(&app, change_id), sweep_while_parked);
    assert_eq!(
        swept, 0,
        "the blob restore touched is inside the grace period"
    );
    assert_eq!(restored, 200);
    let body = app
        .root()
        .get_file("/kept/r.bin")
        .await
        .bytes()
        .await
        .unwrap();
    assert_eq!(body.as_ref(), vec![5u8; BLOB_SIZE].as_slice());
    assert_referenced_blobs_have_objects(&app).await;
}

/// Waits until a backend waits on a row lock while running a statement that starts with
/// `statement_prefix`.
async fn wait_for_row_lock_waiter(app: &TestApp, statement_prefix: &str) {
    let started = std::time::Instant::now();
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE wait_event_type = 'Lock' AND starts_with(ltrim(query), $1)",
        )
        .bind(statement_prefix)
        .fetch_one(app.state.db.pool())
        .await
        .unwrap();
        if waiting > 0 {
            return;
        }
        assert!(
            started.elapsed() < LOCK_WAIT_LIMIT,
            "nothing waits on {statement_prefix}"
        );
        tokio::time::sleep(LOCK_WAIT_POLL).await;
    }
}

/// The sweep, run by hand so that it can pause holding its row locks: retention has pruned the
/// snapshot, and the sweep has locked the now-unreferenced blob row when restore, which read
/// the snapshot before the prune committed, tries to refresh it. The sweep deletes the row and
/// the object; restore must then fail without committing a node that references them.
#[tokio::test]
async fn restore_behind_the_sweep_fails_without_referencing_the_swept_blob() {
    let app = TestApp::spawn().await;
    let change_id = blob_only_in_a_snapshot(&app).await;
    let tenant = app.tenant_uuid().await;
    let grace = Duration::from_secs(app.state.config.jobs.unreferenced_grace_secs);

    let mut sweep = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("DELETE FROM snapshots WHERE tenant_id = $1")
        .bind(tenant)
        .execute(&mut *sweep)
        .await
        .unwrap();
    let cutoff: DateTime<Utc> = sqlx::query_scalar("SELECT now() - make_interval(secs => $1)")
        .bind(grace.as_secs_f64())
        .fetch_one(&mut *sweep)
        .await
        .unwrap();
    let locked: Vec<Vec<u8>> = sqlx::query_scalar(LOCK_UNREFERENCED_SQL)
        .bind(tenant)
        .bind(cutoff)
        .bind(10_i64)
        .fetch_all(&mut *sweep)
        .await
        .unwrap();
    assert_eq!(locked.len(), 1);

    let finish_sweep = async {
        wait_for_row_lock_waiter(&app, "UPDATE blobs SET last_used_at").await;
        let keys: Vec<String> = sqlx::query_scalar(DELETE_LOCKED_SQL)
            .bind(tenant)
            .bind(&locked)
            .bind(cutoff)
            .fetch_all(&mut *sweep)
            .await
            .unwrap();
        sweep.commit().await.unwrap();
        for key in &keys {
            app.state
                .blobs
                .delete(&BlobKey::from_stored(key.clone()))
                .await
                .unwrap();
        }
        keys.len()
    };
    let (restored, swept) = tokio::join!(restore_in_place(&app, change_id), finish_sweep);
    assert_eq!(swept, 1);
    assert_eq!(restored, 404, "the snapshot was pruned under the restore");
    let body = app
        .root()
        .get_file("/kept/r.bin")
        .await
        .bytes()
        .await
        .unwrap();
    assert_eq!(body.as_ref(), vec![6u8; BLOB_SIZE].as_slice());
    assert_referenced_blobs_have_objects(&app).await;
}

/// Restore in place finds the file's path in its first transaction and writes in a second.
/// If another file took that path in between, the restore must not overwrite it: the write
/// is bound to the node (and version) the first transaction read.
#[tokio::test]
async fn restore_in_place_never_overwrites_a_file_that_took_the_path() {
    let app = TestApp::spawn().await;
    let change_id = blob_only_in_a_snapshot(&app).await;
    app.root().put_text("/kept/other.md", "another file").await;

    let mut held = hold_path_lock(&app, "/kept/r.bin").await;
    let swap_while_parked = async {
        wait_for_lock_waiters(&app, "/kept/r.bin", 1).await;
        for (from, to) in [
            ("/kept/r.bin", "/kept/aside.bin"),
            ("/kept/other.md", "/kept/r.bin"),
        ] {
            sqlx::query("UPDATE nodes SET path = $2 WHERE path = $1")
                .bind(from)
                .bind(to)
                .execute(&mut *held)
                .await
                .unwrap();
        }
        held.commit().await.unwrap();
    };
    let (restored, ()) = tokio::join!(restore_in_place(&app, change_id), swap_while_parked);
    assert_eq!(restored, 412);
    let body = app
        .root()
        .get_file("/kept/r.bin")
        .await
        .text()
        .await
        .unwrap();
    assert_eq!(body, "another file");
}

#[tokio::test]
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
                .header("if-match", etag)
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
                .header("if-match", etag)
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

async fn conditional_replace(app: &TestApp, target_etag: String) -> u16 {
    let body = MoveRequest {
        from: p("/tmp.md"),
        to: p("/t.md"),
        overwrite: true,
        target_if_match: Some(target_etag),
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

async fn write_if_match(app: &TestApp, etag: String) -> u16 {
    app.root()
        .request(Method::PUT, &Actor::file_url("/t.md"))
        .header("if-match", etag)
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
        app.root().put_text("/tmp.md", "moved").await;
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

#[tokio::test]
async fn concurrent_appends_with_one_version_have_exactly_one_winner() {
    let app = TestApp::spawn().await;
    let etag = etag_of(&app.root().put_text("/log.md", "base").await);
    let appends = (0..WRITERS).map(|i| {
        let etag = etag.clone();
        let actor = app.root();
        async move {
            actor
                .request(
                    Method::POST,
                    &format!("{}?append", Actor::file_url("/log.md")),
                )
                .header("if-match", etag)
                .body(format!("+{i}"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    });
    let statuses = join_all(appends).await;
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
