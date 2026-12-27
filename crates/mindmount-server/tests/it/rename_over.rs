//! A file renamed over another is a save of the file it replaces
//! (`docs/specs/2026-12-27-keep-a-file-on-rename-over.md`): the replaced file keeps its
//! identity, and the moved file's last ETag names its content until the next write.

use crate::blobs::{LARGE_FILE_BYTES, chunk_ids, put_large, queued};
use crate::common;
use crate::files_patch::{copy, encode, literal};

use common::{Actor, TestApp, assert_carrier_invariant, count, etag_of, p};
use mindmount_proto::api::{MoveRequest, SetMetadataRequest};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::ETag;
use mindmount_proto::types::EntryMeta;
use reqwest::{Method, Response, StatusCode};
use serde_json::{Value, json};

async fn rename_if(app: &TestApp, from: &str, to: &str, target: Option<&ETag>) -> Response {
    let request = MoveRequest {
        from: p(from),
        to: p(to),
        overwrite: true,
        target_if_match: target.cloned(),
        executable: None,
    };
    app.root().move_path(&request).await
}

async fn rename_over(app: &TestApp, from: &str, to: &str) {
    let response = rename_if(app, from, to, None).await;
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
}

async fn entry(app: &TestApp, path: &str) -> EntryMeta {
    app.root().stat(path).await.json().await.unwrap()
}

async fn text(app: &TestApp, path: &str) -> String {
    app.root().get_file(path).await.text().await.unwrap()
}

/// `/f` after `/tmp` with content `new` was renamed over it, and the last ETag of `/tmp`.
async fn renamed() -> (TestApp, ETag) {
    let app = TestApp::spawn().await;
    app.root().seed_text("/f", "old").await;
    let moved = etag_of(&app.root().put_text("/tmp", "new").await);
    rename_over(&app, "/tmp", "/f").await;
    (app, moved)
}

/// One more write, which ends the moved file's ETag.
async fn write_again(app: &TestApp) {
    app.root().seed_text("/f", "someone else").await;
}

async fn with_tag(
    app: &TestApp,
    method: Method,
    header: &str,
    tag: &ETag,
    body: impl Into<reqwest::Body>,
) -> Response {
    app.root()
        .request(method, &Actor::file_url("/f"))
        .header(header, tag.as_str())
        .body(body)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn the_replaced_file_keeps_its_identity_and_takes_the_content() {
    let app = TestApp::spawn().await;
    let put = app
        .root()
        .request(Method::PUT, &Actor::file_url("/f.md"))
        .header("x-mindmount-external-key", "doc-1")
        .body("old")
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 201);
    let metadata = SetMetadataRequest {
        path: p("/f.md"),
        metadata: json!({"team": "blue"}),
        if_version: None,
    };
    let set = app
        .root()
        .request(Method::PATCH, "/v1/metadata")
        .json(&metadata)
        .send()
        .await
        .unwrap();
    assert_eq!(set.status(), 200);
    app.link("/link", "/f.md", false).await;
    let before = entry(&app, "/f.md").await;
    app.root()
        .request(Method::PUT, &Actor::file_url("/tmp.txt"))
        .body("new")
        .send()
        .await
        .unwrap();

    rename_over(&app, "/tmp.txt", "/f.md").await;

    let after = entry(&app, "/f.md").await;
    assert_eq!(after.node_id, before.node_id);
    assert_eq!(after.created_at, before.created_at);
    assert_eq!(after.metadata, before.metadata);
    assert!(after.version > before.version);
    assert_eq!(after.media_type.as_deref(), Some("text/plain"));
    assert_eq!(text(&app, "/f.md").await, "new");
    assert_eq!(text(&app, "/link").await, "new", "a link still finds it");
    let keyed = "SELECT count(*) FROM nodes WHERE path = '/f.md' AND external_key = 'doc-1'";
    assert_eq!(count(&app, keyed).await, 1);
    common::assert_refused(
        app.root().get_file("/tmp.txt").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn small_binary_and_large_content_is_taken_over() {
    let app = TestApp::spawn().await;
    let binary = vec![0xff, 0x00, 0xfe];
    for path in ["/f", "/g"] {
        app.root().seed_text(path, "old").await;
    }
    app.root()
        .request(Method::PUT, &Actor::file_url("/tmp"))
        .body(binary.clone())
        .send()
        .await
        .unwrap();
    rename_over(&app, "/tmp", "/f").await;
    let read = app.root().get_file("/f").await.bytes().await.unwrap();
    assert_eq!(read, binary);

    put_large(&app, "/big", 7).await;
    let chunks = chunk_ids(&app, "/big").await;
    rename_over(&app, "/big", "/g").await;
    assert_eq!(chunk_ids(&app, "/g").await, chunks, "by reference");
    common::clock::age(&app, crate::object_queue::PAST_THE_GRACE_MINUTES).await;
    crate::object_queue::delete_pass(&app).await;
    assert!(queued(&app).await.is_empty());
    let read = app.root().get_file("/g").await.bytes().await.unwrap();
    assert_eq!(read, vec![7; LARGE_FILE_BYTES], "the queue kept its chunks");
    common::bucket::assert_every_chunk_accounted_for(&app).await;
}

#[tokio::test]
async fn the_log_shows_a_save_and_a_delete_of_one_operation() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/f", "old").await;
    app.root().seed_text("/tmp", "new").await;
    app.link("/to-tmp", "/tmp", false).await;
    let before = count(&app, "SELECT max(id) FROM changes").await;
    rename_over(&app, "/tmp", "/f").await;

    let rows: Vec<(String, String, Option<Value>, uuid::Uuid)> = sqlx::query_as(
        "SELECT op, path, context, operation_id FROM changes
         WHERE tenant_id = $1 AND id > $2 ORDER BY id",
    )
    .bind(app.tenant_id().await)
    .bind(before)
    .fetch_all(app.owner_pool().await)
    .await
    .unwrap();
    let shown: Vec<(&str, &str)> = rows
        .iter()
        .map(|(op, path, _, _)| (op.as_str(), path.as_str()))
        .collect();
    assert_eq!(
        shown,
        [("write", "/f"), ("delete", "/tmp"), ("unlink", "/to-tmp")]
    );
    assert!(rows.iter().all(|row| row.3 == rows[0].3), "one operation");
    assert!(rows.iter().all(|row| row.2.is_none()), "no path is named");
}

#[tokio::test]
async fn a_read_accepts_the_moved_files_tag_until_the_next_write() {
    let (app, moved) = renamed().await;
    let own = entry(&app, "/f").await.etag.unwrap();
    assert_ne!(own, moved);
    for tag in [&own, &moved] {
        let read = with_tag(&app, Method::GET, "if-match", tag, "").await;
        assert_eq!(read.status(), 200);
        assert_eq!(etag_of(&read), own, "answers carry the file's own tag");
        assert_eq!(read.text().await.unwrap(), "new");
        let held = with_tag(&app, Method::GET, "if-none-match", tag, "").await;
        assert_eq!(held.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(etag_of(&held), own);
    }

    write_again(&app).await;
    let read = with_tag(&app, Method::GET, "if-match", &moved, "").await;
    assert_eq!(read.status(), 412);
    let changed = with_tag(&app, Method::GET, "if-none-match", &moved, "").await;
    assert_eq!(changed.status(), 200);
}

#[tokio::test]
async fn writes_and_deletes_accept_the_moved_files_tag_until_the_next_write() {
    let delta = || encode(&[copy(0, 3), literal("er")]);
    let cases = [
        (Method::PUT, b"newer".to_vec()),
        (Method::PATCH, delta()),
        (Method::DELETE, Vec::new()),
    ];
    for (method, body) in cases {
        let (app, moved) = renamed().await;
        let done = with_tag(&app, method.clone(), "if-match", &moved, body.clone()).await;
        assert!(done.status().is_success(), "{method}: {}", done.status());
        if method != Method::DELETE {
            assert_eq!(text(&app, "/f").await, "newer", "{method}");
            let again = with_tag(&app, method.clone(), "if-match", &moved, body.clone()).await;
            assert_eq!(again.status(), 412, "{method} again");
        }

        let (app, moved) = renamed().await;
        write_again(&app).await;
        let late = with_tag(&app, method.clone(), "if-match", &moved, body).await;
        assert_eq!(late.status(), 412, "{method} after another write");
        assert_eq!(text(&app, "/f").await, "someone else");
    }
}

#[tokio::test]
async fn a_metadata_change_ends_the_moved_files_tag() {
    let (app, moved) = renamed().await;
    let metadata = SetMetadataRequest {
        path: p("/f"),
        metadata: json!({"a": 1}),
        if_version: None,
    };
    let set = app
        .root()
        .request(Method::PATCH, "/v1/metadata")
        .json(&metadata)
        .send()
        .await
        .unwrap();
    assert_eq!(set.status(), 200);
    let late = with_tag(&app, Method::PUT, "if-match", &moved, "x").await;
    assert_eq!(late.status(), 412);
}

#[tokio::test]
async fn copies_accept_the_moved_files_tag_until_the_next_write() {
    let (app, moved) = renamed().await;
    let copy_to = async |path: &str| {
        app.root()
            .request(Method::PUT, &Actor::file_url(path))
            .header("x-mindmount-copy-source", "/f")
            .header("x-mindmount-copy-source-if-match", moved.as_str())
            .send()
            .await
            .unwrap()
            .status()
    };
    assert_eq!(copy_to("/copy").await, 201);
    write_again(&app).await;
    assert_eq!(copy_to("/late").await, 412);
}

#[tokio::test]
async fn batches_accept_the_moved_files_tag_until_the_next_write() {
    use crate::batch::{BatchForm, item_statuses, items_json, send_batch};
    let put = |tag: &ETag| {
        let item = json!({"op": "put", "path": "/f", "body": "b", "if_match": tag});
        BatchForm::new(items_json(vec![item])).part("b", "batched")
    };
    let delete = |tag: &ETag| {
        let item = json!({"op": "delete", "path": "/f", "if_match": tag});
        BatchForm::new(items_json(vec![item]))
    };
    let (app, moved) = renamed().await;
    let sent = send_batch(app.root(), put(&moved)).await;
    assert_eq!(item_statuses(sent).await, [200]);
    let late = send_batch(app.root(), delete(&moved)).await;
    assert_eq!(item_statuses(late).await, [412]);

    let (app, moved) = renamed().await;
    let sent = send_batch(app.root(), delete(&moved)).await;
    assert_eq!(item_statuses(sent).await, [204]);
}

#[tokio::test]
async fn a_second_save_by_rename_accepts_the_first_ones_tag() {
    let (app, first) = renamed().await;
    app.root().seed_text("/tmp", "third").await;
    let second = rename_if(&app, "/tmp", "/f", Some(&first)).await;
    assert_eq!(second.status(), 200);
    assert_eq!(text(&app, "/f").await, "third");
    app.root().seed_text("/tmp", "fourth").await;
    let late = rename_if(&app, "/tmp", "/f", Some(&first)).await;
    common::assert_refused(late, 412, ErrorCode::VersionConflict).await;
    assert_eq!(text(&app, "/tmp").await, "fourth", "nothing moved");
}

/// `a` over `b`, then `b` over `c`: a program that still has `a` open writes to `c`.
#[tokio::test]
async fn tags_follow_the_content_through_a_chain_of_renames() {
    let (app, first) = renamed().await;
    let own = entry(&app, "/f").await.etag.unwrap();
    app.root().seed_text("/last", "old").await;
    rename_over(&app, "/f", "/last").await;
    for tag in [&first, &own] {
        let read = app
            .root()
            .request(Method::GET, &Actor::file_url("/last"))
            .header("if-match", tag.as_str())
            .send()
            .await
            .unwrap();
        assert_eq!(read.status(), 200);
    }
}

/// The two moves lock the same two rows; whichever comes second finds its source gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opposite_renames_at_once_end_without_a_deadlock() {
    let app = TestApp::spawn().await;
    for _ in 0..10 {
        app.root().seed_text("/a", "a").await;
        app.root().seed_text("/b", "b").await;
        let (one, two) = tokio::join!(
            rename_if(&app, "/a", "/b", None),
            rename_if(&app, "/b", "/a", None),
        );
        let mut statuses = [one.status().as_u16(), two.status().as_u16()];
        statuses.sort_unstable();
        // The second one moves the winner's file back, or finds its own source gone.
        assert!(matches!(statuses, [200, 200 | 404]), "{statuses:?}");
        for path in ["/a", "/b"] {
            app.root().delete_file(path).await;
        }
    }
}

#[tokio::test]
async fn a_long_chain_of_renames_remembers_the_newest_eight_tags() {
    let app = TestApp::spawn().await;
    let mut tags = Vec::new();
    for i in 0..10 {
        tags.push(etag_of(
            &app.root()
                .put_text(&format!("/f{i}"), &format!("v{i}"))
                .await,
        ));
    }
    for i in 0..9 {
        rename_over(&app, &format!("/f{i}"), &format!("/f{}", i + 1)).await;
        // The file's own tag after the save, which the next rename passes on.
        tags[i + 1] = etag_of(&app.root().get_file(&format!("/f{}", i + 1)).await);
    }
    for (i, tag) in tags.iter().enumerate() {
        let read = app
            .root()
            .request(Method::GET, &Actor::file_url("/f9"))
            .header("if-match", tag.as_str())
            .send()
            .await
            .unwrap();
        let expected = if i == 0 { 412 } else { 200 };
        assert_eq!(read.status(), expected, "the tag of /f{i}");
    }
}

/// The first answer was lost: the retry finds no source, and gets the first answer.
#[tokio::test]
async fn a_retried_rename_gets_the_first_answer() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/f", "old").await;
    app.root().seed_text("/tmp", "new").await;
    let body = json!({"from": "/tmp", "to": "/f", "overwrite": true});
    let key = uuid::Uuid::new_v4().to_string();
    let mut answers = Vec::new();
    for _ in 0..2 {
        let answer = app
            .root()
            .request(Method::POST, "/v1/move")
            .header("idempotency-key", &key)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), 200);
        answers.push(answer.text().await.unwrap());
    }
    assert_eq!(answers[0], answers[1]);
    assert_eq!(text(&app, "/f").await, "new");
    let writes = "SELECT count(*) FROM changes WHERE path = '/f' AND op = 'write'";
    assert_eq!(count(&app, writes).await, 1, "the retry saves nothing");
}
