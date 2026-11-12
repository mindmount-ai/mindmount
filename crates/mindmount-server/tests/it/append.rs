//! `POST /v1/files/{path}?append`: the body is added to the end of the file the caller's
//! `If-Match` names, stored as a `PUT` of the whole content would be.

use crate::common;

use common::{Actor, TestApp, count, etag_of};
use mindmount_proto::api::TenantSettings;
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{ETag, Version};
use mindmount_proto::types::EntryMeta;
use mindmount_proto::wire::IDEMPOTENCY_KEY_HEADER;
use mindmount_server::blobs::BlobKey;
use reqwest::{Method, Response};

fn append_url(path: &str) -> String {
    format!("{}?append", Actor::file_url(path))
}

async fn append(
    actor: &Actor<'_>,
    path: &str,
    if_match: Option<&str>,
    body: impl Into<reqwest::Body>,
) -> Response {
    let mut builder = actor.request(Method::POST, &append_url(path)).body(body);
    if let Some(tag) = if_match {
        builder = builder.header("if-match", tag);
    }
    builder.send().await.unwrap()
}

#[tokio::test]
async fn appending_extends_inline_text() {
    let app = TestApp::spawn().await;
    let etag = etag_of(&app.root().put_text("/log.md", "a\n").await);
    let appended = append(&app.root(), "/log.md", Some(etag.as_str()), "b\n").await;
    assert_eq!(appended.status(), 200);
    let entry: EntryMeta = appended.json().await.unwrap();
    assert_eq!(entry.version, Some(Version::new(2)));
    assert_eq!(entry.size_bytes, Some(4));
    assert_eq!(
        app.root().get_file("/log.md").await.text().await.unwrap(),
        "a\nb\n"
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE path = '/log.md' AND op = 'write'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path = '/log.md' AND content IS NOT NULL"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn appending_past_the_inline_limit_makes_a_blob() {
    let app = TestApp::spawn().await;
    let big = "x".repeat(250 * 1024);
    let etag = etag_of(&app.root().put_text("/big.md", &big).await);
    let appended = append(
        &app.root(),
        "/big.md",
        Some(etag.as_str()),
        "y".repeat(10 * 1024),
    )
    .await;
    assert_eq!(appended.status(), 200);
    let body = app.root().get_file("/big.md").await.text().await.unwrap();
    assert_eq!(body.len(), 260 * 1024);
    assert!(body.ends_with('y'));
    assert!(
        common::stored_content(&app, "/big.md")
            .await
            .in_object_storage
    );
}

#[tokio::test]
async fn appending_a_nul_byte_keeps_a_small_file_in_postgres_as_binary() {
    let app = TestApp::spawn().await;
    let etag = etag_of(&app.root().put_text("/nul.md", "text").await);
    assert_eq!(
        append(&app.root(), "/nul.md", Some(etag.as_str()), vec![0u8])
            .await
            .status(),
        200
    );
    let stored = common::stored_content(&app, "/nul.md").await;
    assert!(!stored.in_object_storage);
    assert_eq!(stored.is_text, Some(false));
    assert_eq!(stored.content.as_deref(), Some(b"text\0".as_slice()));
}

#[tokio::test]
async fn appending_to_a_small_binary_file_moves_it_to_s3_past_the_limit() {
    let app = TestApp::spawn().await;
    let settings = TenantSettings {
        inline_max_bytes: Some(8),
        ..Default::default()
    };
    let saved = app
        .root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&settings)
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200);

    let etag = etag_of(
        &app.root()
            .request(Method::PUT, &Actor::file_url("/b.bin"))
            .body(vec![0xff_u8; 4])
            .send()
            .await
            .unwrap(),
    );
    let appended = append(&app.root(), "/b.bin", Some(etag.as_str()), vec![0xfe_u8; 4]).await;
    assert_eq!(appended.status(), 200);
    let stored = common::stored_content(&app, "/b.bin").await;
    assert!(!stored.in_object_storage);
    assert_eq!(stored.is_text, Some(false));
    assert_eq!(stored.content.map(|content| content.len()), Some(8));

    let etag = etag_of(&appended);
    let appended = append(&app.root(), "/b.bin", Some(etag.as_str()), vec![0xfd_u8]).await;
    assert_eq!(appended.status(), 200);
    let stored = common::stored_content(&app, "/b.bin").await;
    assert!(stored.in_object_storage);
    assert_eq!(stored.content, None);
    assert_eq!(stored.is_text, None);

    let mut expected = vec![0xff_u8; 4];
    expected.extend([0xfe; 4]);
    expected.push(0xfd);
    let read = app.root().get_file("/b.bin").await.bytes().await.unwrap();
    assert_eq!(read.as_ref(), expected.as_slice());
}

async fn put_blob(app: &TestApp, path: &str) -> ETag {
    etag_of(
        &app.root()
            .request(Method::PUT, &Actor::file_url(path))
            .body(vec![1u8; 300_000])
            .send()
            .await
            .unwrap(),
    )
}

#[tokio::test]
async fn appending_to_a_blob_file() {
    let app = TestApp::spawn().await;
    let etag = put_blob(&app, "/b.bin").await;
    assert_eq!(
        append(&app.root(), "/b.bin", Some(etag.as_str()), vec![2u8; 10])
            .await
            .status(),
        200
    );
    let bytes = app.root().get_file("/b.bin").await.bytes().await.unwrap();
    assert_eq!(bytes.len(), 300_010);
    assert_eq!(&bytes[299_999..300_001], &[1, 2]);
}

#[tokio::test]
async fn a_blob_that_cannot_be_read_back_is_a_server_error_not_a_bad_request() {
    let app = TestApp::spawn().await;
    let etag = put_blob(&app, "/b.bin").await;
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let key: String = sqlx::query_scalar("SELECT object_key FROM blobs")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    app.state
        .blobs
        .delete(&BlobKey::from_stored(key))
        .await
        .unwrap();

    let response = append(&app.root(), "/b.bin", Some(etag.as_str()), "more").await;
    assert_eq!(response.status(), 500);
}

#[tokio::test]
async fn append_needs_a_current_if_match() {
    let app = TestApp::spawn().await;
    let etag = etag_of(&app.root().put_text("/f.md", "a").await);
    common::assert_refused(
        append(&app.root(), "/f.md", None, "b").await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    let create_only = app
        .root()
        .request(Method::POST, &append_url("/f.md"))
        .header("if-none-match", "*")
        .body("b")
        .send()
        .await
        .unwrap();
    common::assert_refused(create_only, 400, ErrorCode::InvalidRequest).await;
    app.root().seed_text("/f.md", "changed").await;
    common::assert_refused(
        append(&app.root(), "/f.md", Some(etag.as_str()), "b").await,
        412,
        ErrorCode::VersionConflict,
    )
    .await;
}

#[tokio::test]
async fn append_answers_like_a_read_for_what_is_not_a_writable_file() {
    let app = TestApp::spawn().await;
    let tag = "\"00000000-0000-0000-0000-000000000000:1\"";
    common::assert_refused(
        append(&app.root(), "/nope.md", Some(tag), "b").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    app.root().seed_text("/dir/f.md", "a").await;
    common::assert_refused(
        append(&app.root(), "/dir", Some(tag), "b").await,
        409,
        ErrorCode::IsADirectory,
    )
    .await;

    let etag = etag_of(&app.root().put_text("/private/s.md", "a").await);
    app.restrict("/private", "bob").await;
    common::assert_refused(
        append(
            &app.user("alice"),
            "/private/s.md",
            Some(etag.as_str()),
            "b",
        )
        .await,
        404,
        ErrorCode::NotFound,
    )
    .await;

    let plain_post = app
        .root()
        .request(Method::POST, &Actor::file_url("/f.md"))
        .body("b")
        .send()
        .await
        .unwrap();
    common::assert_refused(plain_post, 400, ErrorCode::InvalidRequest).await;
}

#[tokio::test]
async fn append_beyond_the_file_size_limit_is_413() {
    let app = TestApp::spawn_with(|config| config.limits.upload.max_file_bytes = 100).await;
    let etag = etag_of(&app.root().put_text("/f.md", &"a".repeat(90)).await);
    let response = append(&app.root(), "/f.md", Some(etag.as_str()), "b".repeat(20)).await;
    common::assert_refused(response, 413, ErrorCode::TooLarge).await;
}

#[tokio::test]
async fn a_retried_append_replays_and_appends_once() {
    let app = TestApp::spawn().await;
    let etag = etag_of(&app.root().put_text("/log.md", "a").await);
    let key = uuid::Uuid::new_v4().to_string();
    let send = || {
        app.root()
            .request(Method::POST, &append_url("/log.md"))
            .header("if-match", etag.as_str())
            .header(IDEMPOTENCY_KEY_HEADER, &key)
            .body("b")
            .send()
    };
    let first = send().await.unwrap();
    assert_eq!(first.status(), 200);
    let retry = send().await.unwrap();
    assert_eq!(retry.status(), 200);
    assert_eq!(etag_of(&retry), etag_of(&first));
    assert_eq!(
        app.root().get_file("/log.md").await.text().await.unwrap(),
        "ab"
    );
}

#[tokio::test]
async fn a_put_reusing_an_appends_key_is_not_replayed_the_appends_result() {
    let app = TestApp::spawn().await;
    let etag = etag_of(&app.root().put_text("/log.md", "a").await);
    let key = uuid::Uuid::new_v4().to_string();
    let appended = app
        .root()
        .request(Method::POST, &append_url("/log.md"))
        .header("if-match", etag.as_str())
        .header(IDEMPOTENCY_KEY_HEADER, &key)
        .body("b")
        .send()
        .await
        .unwrap();
    assert_eq!(appended.status(), 200);
    let put = app
        .root()
        .request(Method::PUT, &Actor::file_url("/log.md"))
        .header("if-match", etag.as_str())
        .header(IDEMPOTENCY_KEY_HEADER, &key)
        .body("c")
        .send()
        .await
        .unwrap();
    common::assert_refused(put, 412, ErrorCode::VersionConflict).await;
}
