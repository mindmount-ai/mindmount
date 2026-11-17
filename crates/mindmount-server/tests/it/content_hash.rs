//! The Dropbox content hash on every write (large-file writes spec, "The content hash"): the
//! server computes it and the block hashes at commit, checks `x-mindmount-content-hash` when
//! sent (`422 content_mismatch`), and keeps checking `Content-Digest` as plain SHA-256.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use mindmount_proto::api::EditRequest;
use mindmount_proto::content_hash::{ContentHash, ContentHasher};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use mindmount_proto::wire::CONTENT_HASH_HEADER;
use reqwest::Method;
use sha2::Digest;

use crate::batch::{BatchForm, batch_answer, items_json, put_json, send_batch};
use crate::blobs::queued;
use crate::common::{Actor, TestApp, assert_refused, wait_until};

/// Three 4 MiB blocks, the last one partial: over any inline limit.
const LARGE_BYTES: usize = 9 * 1024 * 1024;
/// A small body, kept in Postgres.
const INLINE_BODY: &[u8] = b"hello, content hash";

/// A body whose blocks all differ, so a block hash in the wrong place shows.
fn large_body() -> Vec<u8> {
    (0..LARGE_BYTES)
        .map(|at| u8::try_from(at / 4096 % 251).unwrap())
        .collect()
}

fn hashed(body: &[u8]) -> (ContentHash, Vec<u8>) {
    let mut hasher = ContentHasher::new();
    hasher.update(body);
    let (hash, blocks) = hasher.finish();
    (hash, blocks.to_packed())
}

/// The node row's content hash and packed block hashes, as the table owner reads them.
async fn stored_hash(app: &TestApp, path: &str) -> (ContentHash, Option<Vec<u8>>) {
    let tenant = app.tenant_id().await;
    sqlx::query_as(
        "SELECT content_hash, content_blocks FROM nodes WHERE tenant_id = $1 AND path = $2",
    )
    .bind(tenant)
    .bind(path)
    .fetch_one(app.owner_pool().await)
    .await
    .unwrap_or_else(|error| panic!("{path}: {error}"))
}

async fn put(
    app: &TestApp,
    path: &str,
    body: &[u8],
    header: Option<(&str, String)>,
) -> reqwest::Response {
    let mut request = app
        .root()
        .request(Method::PUT, &Actor::file_url(path))
        .body(body.to_vec());
    if let Some((name, value)) = header {
        request = request.header(name, value);
    }
    request.send().await.unwrap()
}

#[tokio::test]
async fn put_stores_the_dropbox_hash() {
    let app = TestApp::spawn().await;
    for (path, body) in [
        ("/inline.txt", INLINE_BODY.to_vec()),
        ("/large.bin", large_body()),
    ] {
        let response = put(&app, path, &body, None).await;
        assert_eq!(response.status(), 201, "{path}");
        let entry: EntryMeta = response.json().await.unwrap();
        let (hash, packed) = hashed(&body);
        assert_eq!(
            entry.content_hash,
            Some(hash.to_hex()),
            "{path}: the answer"
        );
        let (stored, blocks) = stored_hash(&app, path).await;
        assert_eq!(stored, hash, "{path}");
        if body.len() > LARGE_BYTES - 1 {
            assert_eq!(blocks.as_deref(), Some(packed.as_slice()), "{path}");
            assert_eq!(packed.len(), 3 * 32, "{path}: three blocks");
        } else {
            assert_eq!(blocks, None, "{path}: inline content keeps no block hashes");
        }
    }
}

#[tokio::test]
async fn expected_hash_mismatch_is_422_and_stores_nothing() {
    let app = TestApp::spawn().await;
    let (other, _) = hashed(b"something else");
    for (path, body) in [
        ("/inline.txt", INLINE_BODY.to_vec()),
        ("/large.bin", large_body()),
    ] {
        let response = put(
            &app,
            path,
            &body,
            Some((CONTENT_HASH_HEADER, other.to_hex())),
        )
        .await;
        assert_refused(response, 422, ErrorCode::ContentMismatch).await;
        assert_eq!(
            app.root().stat(path).await.status(),
            404,
            "{path}: nothing stored"
        );
    }
    wait_until("the refused upload's chunks are queued", async || {
        let written = crate::common::bucket::object_ids(&app).await;
        (written.len() == 3 && queued(&app).await.is_superset(&written)).then_some(())
    })
    .await;

    let (hash, _) = hashed(INLINE_BODY);
    let response = put(
        &app,
        "/inline.txt",
        INLINE_BODY,
        Some((CONTENT_HASH_HEADER, hash.to_hex())),
    )
    .await;
    assert_eq!(response.status(), 201, "a matching hash is stored");
    let response = put(
        &app,
        "/bad.txt",
        INLINE_BODY,
        Some((CONTENT_HASH_HEADER, "ABC".into())),
    )
    .await;
    assert_refused(response, 400, ErrorCode::InvalidRequest).await;
}

#[tokio::test]
async fn content_digest_still_checks_plain_sha256() {
    let app = TestApp::spawn().await;
    let digest = |body: &[u8]| format!("sha-256=:{}:", STANDARD.encode(sha2::Sha256::digest(body)));
    let response = put(
        &app,
        "/a.txt",
        INLINE_BODY,
        Some(("content-digest", digest(b"other"))),
    )
    .await;
    assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    let response = put(
        &app,
        "/a.txt",
        INLINE_BODY,
        Some(("content-digest", digest(INLINE_BODY))),
    )
    .await;
    assert_eq!(
        response.status(),
        201,
        "the plain SHA-256 of the body matches"
    );
}

#[tokio::test]
async fn edit_and_batch_store_the_hash() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "alpha beta").await;
    let edit = EditRequest {
        path: FsPath::parse("/a.md").unwrap(),
        old: "beta".into(),
        new: "gamma".into(),
        replace_all: false,
        if_version: None,
    };
    let response = app.root().edit(&edit).await;
    assert_eq!(response.status(), 200);
    let entry: EntryMeta = response.json().await.unwrap();
    let (hash, _) = hashed(b"alpha gamma");
    assert_eq!(entry.content_hash, Some(hash.to_hex()), "the edit's answer");
    assert_eq!(stored_hash(&app, "/a.md").await, (hash, None), "the edit");

    let form = BatchForm::new(items_json(vec![put_json("/b.md", "b")])).part("b", "batched");
    let answer = batch_answer(send_batch(app.root(), form).await).await;
    let (hash, _) = hashed(b"batched");
    let entry = answer.items[0].entry.as_ref().expect("the put's entry");
    assert_eq!(
        entry.content_hash,
        Some(hash.to_hex()),
        "the batch's answer"
    );
    assert_eq!(stored_hash(&app, "/b.md").await, (hash, None), "the batch");
}

/// The `uploaded` series of the object-bytes counter, 0 before the first object is written.
async fn uploaded_object_bytes(app: &TestApp) -> u64 {
    const SERIES: &str = "mindmount_object_bytes_written_total{how=\"uploaded\"}";
    let body = app
        .client
        .get(app.metrics_url("/metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    body.lines()
        .find_map(|line| line.strip_prefix(SERIES))
        .map_or(0, |value| value.trim().parse().unwrap())
}

/// The recorder is process-wide and tests of this binary upload in parallel, so the counter
/// can only be shown to grow by at least the body: an exact figure, and the absence of growth
/// for an inline body, belong to the benchmark's single-client runs.
#[tokio::test]
async fn uploads_count_object_bytes() {
    let app = TestApp::spawn().await;
    let before = uploaded_object_bytes(&app).await;
    let response = put(&app, "/large.bin", &large_body(), None).await;
    assert_eq!(response.status(), 201);
    let grown = uploaded_object_bytes(&app).await - before;
    assert!(
        grown >= LARGE_BYTES as u64,
        "the counter grew by {grown}, less than the {LARGE_BYTES}-byte body"
    );
}
