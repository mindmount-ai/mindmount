//! The executable flag of a file (`docs/specs/2026-12-27-executable-files.md`): it is no part
//! of the file's version, every save keeps it unless the save says otherwise, and a change of it
//! is one row in the change log.

use crate::common;

use common::{Actor, TestApp, count, etag_of};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::types::EntryMeta;
use reqwest::{Method, Response, StatusCode};
use serde_json::{Value, json};

async fn set(actor: Actor<'_>, body: Value) -> Response {
    actor
        .request(Method::PATCH, "/v1/executable")
        .json(&body)
        .send()
        .await
        .unwrap()
}

async fn make_executable(app: &TestApp, path: &str) {
    let answer = set(app.root(), json!({"path": path, "executable": true})).await;
    assert_eq!(answer.status(), 200, "{}", answer.text().await.unwrap());
}

async fn entry(app: &TestApp, path: &str) -> EntryMeta {
    app.root().stat(path).await.json().await.unwrap()
}

async fn flag(app: &TestApp, path: &str) -> Option<bool> {
    entry(app, path).await.executable
}

async fn put(app: &TestApp, path: &str, executable: &str) -> Response {
    app.root()
        .request(Method::PUT, &Actor::file_url(path))
        .header("x-mindmount-executable", executable)
        .body("#!/bin/sh")
        .send()
        .await
        .unwrap()
}

async fn rename_over(app: &TestApp, from: &str, to: &str, executable: Option<bool>) -> Response {
    let mut body = json!({"from": from, "to": to, "overwrite": true});
    if let Some(executable) = executable {
        body["executable"] = json!(executable);
    }
    app.root()
        .request(Method::POST, "/v1/move")
        .json(&body)
        .send()
        .await
        .unwrap()
}

const METADATA_ROWS: &str = "SELECT count(*) FROM changes WHERE op = 'metadata'";

#[tokio::test]
async fn only_a_file_has_the_flag_and_a_new_one_is_not_executable() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/d/f", "x").await;
    app.link("/link", "/d/f", false).await;
    assert_eq!(flag(&app, "/d/f").await, Some(false));
    assert_eq!(flag(&app, "/d").await, None);
    assert_eq!(flag(&app, "/link").await, None);
}

#[tokio::test]
async fn setting_it_changes_nothing_else_and_writes_one_row() {
    let app = TestApp::spawn().await;
    let tag = etag_of(&app.root().put_text("/f", "old").await);
    let before = entry(&app, "/f").await;

    make_executable(&app, "/f").await;
    make_executable(&app, "/f").await;

    let expected = EntryMeta {
        executable: Some(true),
        ..before
    };
    assert_eq!(entry(&app, "/f").await, expected);
    assert_eq!(
        count(&app, METADATA_ROWS).await,
        1,
        "the second set is none"
    );
    let save = app
        .root()
        .request(Method::PUT, &Actor::file_url("/f"))
        .header("if-match", tag.as_str())
        .body("new")
        .send()
        .await
        .unwrap();
    assert_eq!(
        save.status(),
        200,
        "a save based on the state before it lands"
    );
    assert_eq!(flag(&app, "/f").await, Some(true), "and keeps the flag");
    set(app.root(), json!({"path": "/f", "executable": false})).await;
    assert_eq!(flag(&app, "/f").await, Some(false));
}

#[tokio::test]
async fn setting_it_follows_a_link_and_refuses_another_file_or_a_folder() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/d/f", "x").await;
    app.link("/link", "/d/f", false).await;
    make_executable(&app, "/link").await;
    assert_eq!(flag(&app, "/d/f").await, Some(true));

    let other = json!({"path": "/d/f", "executable": false, "node_id": uuid::Uuid::new_v4()});
    common::assert_refused(
        set(app.root(), other).await,
        412,
        ErrorCode::VersionConflict,
    )
    .await;
    assert_eq!(flag(&app, "/d/f").await, Some(true));
    let same = json!({"path": "/d/f", "executable": false,
                      "node_id": entry(&app, "/d/f").await.node_id});
    assert_eq!(set(app.root(), same).await.status(), 200);

    let folder = set(app.root(), json!({"path": "/d", "executable": true})).await;
    assert!(folder.status().is_client_error());
}

#[tokio::test]
async fn a_put_and_a_batch_set_it_or_keep_it() {
    let app = TestApp::spawn().await;
    assert_eq!(put(&app, "/f", "true").await.status(), StatusCode::CREATED);
    assert_eq!(flag(&app, "/f").await, Some(true));
    app.root().seed_text("/f", "again").await;
    assert_eq!(flag(&app, "/f").await, Some(true), "a plain PUT keeps it");
    put(&app, "/f", "false").await;
    assert_eq!(flag(&app, "/f").await, Some(false));
    common::assert_refused(put(&app, "/f", "yes").await, 400, ErrorCode::InvalidRequest).await;

    let batch = async |items: Value| {
        let mut form =
            reqwest::multipart::Form::new().text("items", json!({"items": items}).to_string());
        for item in items.as_array().unwrap() {
            let content = reqwest::multipart::Part::bytes(b"batched".to_vec())
                .mime_str("application/octet-stream")
                .unwrap();
            form = form.part(item["body"].as_str().unwrap().to_owned(), content);
        }
        let answer = app
            .root()
            .request(Method::POST, "/v1/batch")
            .multipart(form)
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), 200, "{}", answer.text().await.unwrap());
    };
    batch(json!([
        {"op": "put", "path": "/f", "body": "c", "executable": true},
        {"op": "put", "path": "/new", "body": "n", "executable": true},
        {"op": "put", "path": "/plain", "body": "p"},
    ]))
    .await;
    assert_eq!(flag(&app, "/f").await, Some(true));
    assert_eq!(flag(&app, "/new").await, Some(true));
    assert_eq!(flag(&app, "/plain").await, Some(false));
    batch(json!([
        {"op": "put", "path": "/f", "body": "c"},
        {"op": "put", "path": "/new", "body": "n", "executable": false},
    ]))
    .await;
    assert_eq!(flag(&app, "/f").await, Some(true));
    assert_eq!(flag(&app, "/new").await, Some(false));
}

#[tokio::test]
async fn a_move_takes_it_along_and_a_rename_over_a_file_keeps_or_sets_it() {
    let app = TestApp::spawn().await;
    put(&app, "/tool", "true").await;
    let free = rename_over(&app, "/tool", "/moved", None).await;
    assert_eq!(free.status(), 200);
    assert_eq!(flag(&app, "/moved").await, Some(true));

    app.root().seed_text("/tmp", "new").await;
    assert_eq!(
        rename_over(&app, "/tmp", "/moved", None).await.status(),
        200
    );
    assert_eq!(flag(&app, "/moved").await, Some(true), "kept");
    app.root().seed_text("/tmp", "newer").await;
    let clearing = rename_over(&app, "/tmp", "/moved", Some(false)).await;
    assert_eq!(clearing.status(), 200);
    assert_eq!(flag(&app, "/moved").await, Some(false));

    let nothing_replaced = rename_over(&app, "/moved", "/free", Some(true)).await;
    common::assert_refused(nothing_replaced, 400, ErrorCode::InvalidRequest).await;
    assert_eq!(flag(&app, "/moved").await, Some(false), "not moved");
}
