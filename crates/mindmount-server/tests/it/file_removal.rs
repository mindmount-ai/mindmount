//! Moving or deleting a file that has its own ACL needs write access on the folder above it
//! (`docs/specs/2026-12-27-restore-keeps-acl-and-file-removal.md`, rule 2).

use crate::batch::{BatchForm, send_batch};
use crate::common;
use crate::faults::Fault;
use crate::folders::{ALICE_WRITES, NO_WRITE_ABOVE, delete_folder};
use crate::history::policy::history_on;
use crate::history::restore::{latest, request as restore_request};

use common::{Actor, TestApp, assert_carrier_invariant, assert_refused, count, p};
use mindmount_proto::api::{BatchResponse, MoveRequest};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::wire::routes::RESTORE;
use reqwest::Method;
use serde_json::json;

const ALICE_READS: (&str, &str, bool, bool) = ("user", "alice", true, false);
/// SQLSTATE of an error that a rerun of the bulk write cannot be expected to cure.
const UNIQUE_VIOLATION: &str = "23505";
const REMOVALS: &str = "SELECT count(*) FROM changes WHERE op IN ('delete', 'move')";

/// Alice reads `/ro` and writes only `/ro/a` and `/ro/sub/b`, which have their own ACLs. She can
/// write everywhere outside `/ro`.
async fn read_only_folder() -> TestApp {
    let app = TestApp::spawn().await;
    for path in ["/ro/a", "/ro/keep", "/ro/sub/b", "/open/f"] {
        app.root().seed_text(path, "old").await;
    }
    app.db_make_carrier("/ro", &[ALICE_READS]).await;
    for path in ["/ro/a", "/ro/sub/b"] {
        app.db_make_carrier(path, &[ALICE_WRITES]).await;
    }
    app
}

async fn rename(actor: &Actor<'_>, from: &str, to: &str) -> reqwest::Response {
    let request = MoveRequest {
        from: p(from),
        to: p(to),
        overwrite: true,
        target_if_match: None,
        executable: None,
    };
    actor.move_path(&request).await
}

async fn assert_no_write_above(response: reqwest::Response) {
    let refused = assert_refused(response, 403, ErrorCode::Forbidden).await;
    assert_eq!(refused.message, NO_WRITE_ABOVE);
}

async fn batch_delete(actor: Actor<'_>, paths: &[&str]) -> BatchResponse {
    let items: Vec<_> = paths
        .iter()
        .map(|path| json!({"op": "delete", "path": path}))
        .collect();
    let response = send_batch(actor, BatchForm::new(json!({ "items": items }))).await;
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

#[tokio::test]
async fn write_access_to_a_file_alone_does_not_remove_it_from_its_folder() {
    let app = read_only_folder().await;
    let alice = app.user("alice");

    assert_no_write_above(alice.delete_file("/ro/a").await).await;
    assert_no_write_above(rename(&alice, "/ro/a", "/open/a").await).await;
    assert_no_write_above(rename(&alice, "/ro/a", "/open/f").await).await;
    assert_no_write_above(delete_folder(app.user("alice"), "/ro/sub").await).await;
    assert_no_write_above(rename(&alice, "/ro/sub", "/open/sub").await).await;

    assert_eq!(count(&app, REMOVALS).await, 0);
    assert_eq!(alice.get_file("/ro/a").await.status(), 200);
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn write_access_to_a_file_still_saves_it() {
    let app = read_only_folder().await;
    let alice = app.user("alice");
    assert_eq!(alice.put_text("/ro/a", "edited").await.status(), 200);
    assert_eq!(rename(&alice, "/open/f", "/ro/a").await.status(), 200);
    let read = alice.get_file("/ro/a").await.text().await.unwrap();
    assert_eq!(read, "old", "the renamed file's content");
}

#[tokio::test]
async fn a_batch_refuses_only_the_deletes_that_need_the_folder() {
    let app = read_only_folder().await;
    let answer = batch_delete(app.user("alice"), &["/ro/a", "/open/f"]).await;
    let error = answer.items[0].error.as_ref().unwrap();
    assert_eq!(
        (answer.items[0].status, error.code),
        (403, ErrorCode::Forbidden)
    );
    assert_eq!(error.message, NO_WRITE_ABOVE);
    assert_eq!(answer.items[1].status, 204);
    assert_eq!(app.user("alice").get_file("/ro/a").await.status(), 200);
}

/// A bulk write that fails sends the items one by one, through the single-file code.
#[tokio::test]
async fn a_batch_sent_one_by_one_refuses_the_same_deletes() {
    let app = read_only_folder().await;
    let fault = Fault::install(&app, "nodes", "DELETE", UNIQUE_VIOLATION, 1).await;
    let answer = batch_delete(app.user("alice"), &["/ro/a", "/open/f"]).await;
    let fired = fault.fired(&app).await;
    fault.remove(&app).await;
    assert_eq!(fired, 2, "the bulk delete, then the single one");
    assert_eq!(answer.items[0].status, 403);
    assert_eq!(answer.items[1].status, 204);
    assert_eq!(app.user("alice").get_file("/ro/a").await.status(), 200);
}

#[tokio::test]
async fn write_access_on_the_folder_or_admin_removes_the_file() {
    let app = read_only_folder().await;
    assert_eq!(app.root().delete_file("/ro/sub/b").await.status(), 204);
    app.db_make_carrier("/ro", &[ALICE_WRITES]).await;
    let alice = app.user("alice");
    assert_eq!(rename(&alice, "/ro/a", "/open/a").await.status(), 200);
    assert_eq!(alice.delete_file("/ro/keep").await.status(), 204);
    assert_carrier_invariant(&app).await;
}

/// `/docs/late` was not there at the restored moment, so the restore would delete it.
#[tokio::test]
async fn a_folder_restore_does_not_remove_a_file_from_a_folder_the_caller_cannot_write() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    app.root().seed_text("/docs/a", "one").await;
    let then = latest(&app).await;
    app.root().seed_text("/docs/late", "late").await;
    app.db_make_carrier("/docs", &[ALICE_READS]).await;
    app.db_make_carrier("/docs/late", &[ALICE_WRITES]).await;
    let restore = async |entries: &[_]| {
        app.db_make_carrier("/docs", entries).await;
        let alice = app.user("alice").scope("fs:read fs:write fs:versions");
        let request = alice.request(Method::POST, RESTORE);
        request
            .json(&restore_request("/docs", then))
            .send()
            .await
            .unwrap()
    };

    assert_no_write_above(restore(&[ALICE_READS]).await).await;
    assert_eq!(app.root().get_file("/docs/late").await.status(), 200);
    assert_eq!(restore(&[ALICE_WRITES]).await.status(), 200);
    assert_eq!(app.root().get_file("/docs/late").await.status(), 404);
}
