//! `PATCH /v1/files/{path}`: a librsync delta against the version `If-Match` names (large-file
//! writes spec, "The wire format and the route" and "The server's delta write"). Every test
//! compares what was stored with the same delta applied here, and the stored content hash and
//! block hashes with `ContentHasher` over that result, then checks the history invariant.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::channel::mpsc;
use mindmount_proto::content_hash::{ContentHash, ContentHasher};
use mindmount_proto::delta::{DELTA_MAGIC, END, put_copy_command, put_literal_header};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{ETag, Version};
use mindmount_proto::types::EntryMeta;
use mindmount_proto::wire::{CONTENT_HASH_HEADER, IDEMPOTENCY_KEY_HEADER, TENANT_HEADER};
use mindmount_server::app::AppState;
use mindmount_server::blobs::{
    BlobError, BlobKey, BlobMeta, BlobStore, BlobUpload, ByteRange, ByteStream, ComposedUpload,
};
use reqwest::{Method, Response};
use sha2::Digest;

use crate::blobs::{LARGE_FILE_BYTES, object_key, put_large, queued};
use crate::common::{self, Actor, TestApp, assert_refused, etag_of, wait_until};
use crate::history::invariant;
use crate::history::policy::history_on;
use crate::history::write::{kinds, same_minute, versions_at};

/// Over two 4 MiB blocks and under the 16 MiB part-copy threshold: the stream-copy path.
const OBJECT_BASE_BYTES: usize = 9 * 1024 * 1024;

/// One delta command, as a test writes it.
#[derive(Clone)]
enum Command {
    Copy { offset: u64, len: u64 },
    Literal(Vec<u8>),
}

use Command::{Copy, Literal};

fn copy(offset: usize, len: usize) -> Command {
    Copy {
        offset: offset as u64,
        len: len as u64,
    }
}

fn literal(bytes: impl AsRef<[u8]>) -> Command {
    Literal(bytes.as_ref().to_vec())
}

/// The commands as a whole delta: the magic, the commands, END.
fn encode(commands: &[Command]) -> Vec<u8> {
    let mut delta = DELTA_MAGIC.to_vec();
    for command in commands {
        match command {
            Copy { offset, len } => put_copy_command(&mut delta, *offset, *len),
            Literal(bytes) => {
                put_literal_header(&mut delta, bytes.len() as u64);
                delta.extend_from_slice(bytes);
            }
        }
    }
    delta.push(END);
    delta
}

/// The commands applied to `base` here, as the server must apply them.
fn applied(base: &[u8], commands: &[Command]) -> Vec<u8> {
    let mut result = Vec::new();
    for command in commands {
        match command {
            Copy { offset, len } => {
                let start = usize::try_from(*offset).unwrap();
                let end = start + usize::try_from(*len).unwrap();
                result.extend_from_slice(&base[start..end]);
            }
            Literal(bytes) => result.extend_from_slice(bytes),
        }
    }
    result
}

/// Bytes whose 4 KiB pages all differ from their neighbours, so a misplaced copy shows.
fn pattern(len: usize) -> Vec<u8> {
    (0..len)
        .map(|at| u8::try_from((at / 4096 + at) % 251).unwrap())
        .collect()
}

fn hashed(bytes: &[u8]) -> (ContentHash, Vec<u8>) {
    let mut hasher = ContentHasher::new();
    hasher.update(bytes);
    let (hash, blocks) = hasher.finish();
    (hash, blocks.to_packed())
}

async fn patch(
    app: &TestApp,
    path: &str,
    if_match: Option<&ETag>,
    delta: impl Into<reqwest::Body>,
    headers: &[(&str, String)],
) -> Response {
    let mut request = app
        .root()
        .request(Method::PATCH, &Actor::file_url(path))
        .body(delta);
    if let Some(tag) = if_match {
        request = request.header("if-match", tag.as_str());
    }
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    request.send().await.unwrap()
}

/// Writes `body` at `path` and returns its `ETag`.
async fn put_bytes(app: &TestApp, path: &str, body: Vec<u8>) -> ETag {
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url(path))
        .body(body)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
    etag_of(&response)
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

/// The file reads back as `expected`, stored inline or in object storage as `in_object`
/// says, with the content hash and block hashes of `expected`; then the invariant holds.
async fn assert_stored(app: &TestApp, path: &str, expected: &[u8], in_object: bool) {
    let read = app.root().get_file(path).await.bytes().await.unwrap();
    assert!(read.as_ref() == expected, "{path}: the content differs");
    let (hash, packed) = hashed(expected);
    let blocks = in_object.then_some(packed);
    assert_eq!(stored_hash(app, path).await, (hash, blocks), "{path}");
    assert_eq!(
        common::stored_content(app, path).await.in_object_storage,
        in_object,
        "{path}: where it is stored"
    );
    invariant::check(app, None).await;
}

/// Applies `commands` to the file at `path` (holding `base`) and checks the stored result.
async fn patch_and_check(
    app: &TestApp,
    path: &str,
    base: &[u8],
    etag: &ETag,
    commands: &[Command],
    in_object: bool,
) -> EntryMeta {
    let expected = applied(base, commands);
    let response = patch(app, path, Some(etag), encode(commands), &[]).await;
    assert_eq!(response.status(), 200, "{path}");
    let entry: EntryMeta = response.json().await.unwrap();
    assert_eq!(
        entry.size_bytes,
        Some(i64::try_from(expected.len()).unwrap())
    );
    assert_eq!(entry.content_hash, Some(hashed(&expected).0.to_hex()));
    assert_stored(app, path, &expected, in_object).await;
    entry
}

#[tokio::test]
async fn append_to_an_inline_file() {
    let app = TestApp::spawn().await;
    let base = b"hello\n".to_vec();
    let etag = put_bytes(&app, "/log.md", base.clone()).await;
    let entry = patch_and_check(
        &app,
        "/log.md",
        &base,
        &etag,
        &[copy(0, base.len()), literal("world\n")],
        false,
    )
    .await;
    assert_eq!(entry.version, Some(Version::new(2)));
    assert_eq!(
        common::stored_content(&app, "/log.md")
            .await
            .text
            .as_deref(),
        Some("hello\nworld\n"),
        "text stays text"
    );
}

#[tokio::test]
async fn change_in_place_under_16_mib() {
    let app = TestApp::spawn().await;
    let base = pattern(OBJECT_BASE_BYTES);
    let etag = put_bytes(&app, "/big.bin", base.clone()).await;
    let at = 5 * 1024 * 1024 + 17;
    let commands = [
        copy(0, at),
        literal(vec![0xAB; 4096]),
        copy(at + 4096, OBJECT_BASE_BYTES - at - 4096),
    ];
    patch_and_check(&app, "/big.bin", &base, &etag, &commands, true).await;
}

#[tokio::test]
async fn insert_shifts_the_tail_under_16_mib() {
    let app = TestApp::spawn().await;
    let base = pattern(OBJECT_BASE_BYTES);
    let etag = put_bytes(&app, "/big.bin", base.clone()).await;
    let at = 1024 * 1024 + 3;
    // Two adjacent copies of the tail, joined into one read by the server.
    let commands = [
        copy(0, at),
        literal(b"inserted"),
        copy(at, 1000),
        copy(at + 1000, OBJECT_BASE_BYTES - at - 1000),
        copy(0, 10),
    ];
    patch_and_check(&app, "/big.bin", &base, &etag, &commands, true).await;
}

#[tokio::test]
async fn cut_to_a_few_bytes_is_stored_inline() {
    let app = TestApp::spawn().await;
    let base = pattern(OBJECT_BASE_BYTES);
    let etag = put_bytes(&app, "/big.bin", base.clone()).await;
    let old_key = object_key(&app, "/big.bin").await;
    patch_and_check(
        &app,
        "/big.bin",
        &base,
        &etag,
        &[copy(4_200_000, 5), literal([0u8])],
        false,
    )
    .await;
    assert_eq!(
        queued(&app).await,
        BTreeSet::from([old_key]),
        "the replaced object is queued"
    );
}

#[tokio::test]
async fn growing_past_the_inline_limit_goes_to_object_storage() {
    let app = TestApp::spawn().await;
    let base = pattern(200 * 1024);
    let etag = put_bytes(&app, "/grow.bin", base.clone()).await;
    let commands = [
        copy(0, base.len()),
        literal(vec![7u8; 100 * 1024]),
        copy(0, 1),
    ];
    patch_and_check(&app, "/grow.bin", &base, &etag, &commands, true).await;
}

#[tokio::test]
async fn patch_without_if_match_is_400() {
    let app = TestApp::spawn().await;
    put_bytes(&app, "/f.md", b"a".to_vec()).await;
    let response = patch(&app, "/f.md", None, encode(&[copy(0, 1)]), &[]).await;
    assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    assert_stored(&app, "/f.md", b"a", false).await;
}

#[tokio::test]
async fn patch_with_if_none_match_is_400() {
    let app = TestApp::spawn().await;
    let etag = put_bytes(&app, "/f.md", b"a".to_vec()).await;
    let delta = encode(&[copy(0, 1)]);
    let create_only = [("if-none-match", "*".to_owned())];
    let response = patch(&app, "/f.md", None, delta.clone(), &create_only).await;
    assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    let response = patch(&app, "/f.md", Some(&etag), delta, &create_only).await;
    assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    assert_stored(&app, "/f.md", b"a", false).await;
}

#[tokio::test]
async fn malformed_delta_is_400() {
    let app = TestApp::spawn().await;
    let etag = put_bytes(&app, "/f.md", b"0123456789".to_vec()).await;
    let valid = encode(&[copy(0, 10)]);
    let mut data_after_end = valid.clone();
    data_after_end.push(0x01);
    let mut copy_overflow = DELTA_MAGIC.to_vec();
    put_copy_command(&mut copy_overflow, u64::MAX, 2);
    copy_overflow.push(END);
    let cases: [(&str, Vec<u8>); 6] = [
        ("bad magic", b"rs\x01\x36\x00".to_vec()),
        ("reserved opcode", [&DELTA_MAGIC[..], &[0x55, END]].concat()),
        (
            "zero-length literal",
            [&DELTA_MAGIC[..], &[0x41, 0x00, END]].concat(),
        ),
        ("data after END", data_after_end),
        ("truncated", valid[..valid.len() - 1].to_vec()),
        ("copy overflow", copy_overflow),
    ];
    for (case, delta) in cases {
        let response = patch(&app, "/f.md", Some(&etag), delta, &[]).await;
        let error = assert_refused(response, 400, ErrorCode::InvalidRequest).await;
        assert!(!error.message.is_empty(), "{case}");
    }
    assert_stored(&app, "/f.md", b"0123456789", false).await;
}

#[tokio::test]
async fn copy_past_the_base_is_400() {
    let app = TestApp::spawn().await;
    let etag = put_bytes(&app, "/f.md", b"0123456789".to_vec()).await;
    let response = patch(&app, "/f.md", Some(&etag), encode(&[copy(5, 6)]), &[]).await;
    assert_refused(response, 400, ErrorCode::InvalidRequest).await;

    let base = pattern(LARGE_FILE_BYTES);
    let etag = put_bytes(&app, "/big.bin", base.clone()).await;
    let past = encode(&[copy(0, 10), copy(LARGE_FILE_BYTES - 1, 2)]);
    let response = patch(&app, "/big.bin", Some(&etag), past, &[]).await;
    assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    assert_stored(&app, "/f.md", b"0123456789", false).await;
    assert_stored(&app, "/big.bin", &base, true).await;
}

#[tokio::test]
async fn changed_base_is_412() {
    let app = TestApp::spawn().await;
    let etag = put_bytes(&app, "/f.md", b"one".to_vec()).await;
    put_bytes(&app, "/f.md", b"two".to_vec()).await;
    let response = patch(&app, "/f.md", Some(&etag), encode(&[copy(0, 3)]), &[]).await;
    assert_refused(response, 412, ErrorCode::VersionConflict).await;
    assert_stored(&app, "/f.md", b"two", false).await;
}

/// A base object missing from storage (`NoSuchKey`) answers as a replaced base does.
#[tokio::test]
async fn a_missing_base_object_is_412() {
    let app = TestApp::spawn().await;
    let base = pattern(LARGE_FILE_BYTES);
    let etag = put_bytes(&app, "/big.bin", base).await;
    let key = BlobKey::from_stored(object_key(&app, "/big.bin").await);
    app.state.blobs.delete(&key).await.unwrap();
    let delta = encode(&[copy(0, 10)]);
    let response = patch(&app, "/big.bin", Some(&etag), delta, &[]).await;
    assert_refused(response, 412, ErrorCode::VersionConflict).await;
}

/// The keys registered as pending uploads, as the table owner reads them.
async fn pending_uploads(app: &TestApp) -> BTreeSet<String> {
    let tenant = app.tenant_id().await;
    sqlx::query_scalar("SELECT object_key FROM object_uploads WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_all(app.owner_pool().await)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

#[tokio::test]
async fn lost_race_at_commit_is_412_and_queues_the_key() {
    let app = TestApp::spawn().await;
    let etag = put_bytes(&app, "/f.bin", b"base".to_vec()).await;
    let new_bytes = vec![9u8; LARGE_FILE_BYTES + 1024];
    let mut delta = DELTA_MAGIC.to_vec();
    put_literal_header(&mut delta, new_bytes.len() as u64);
    delta.extend_from_slice(&new_bytes);
    delta.push(END);
    // The first part crosses the inline limit, so the upload starts before the rest is sent.
    let (first, rest) = delta.split_at(LARGE_FILE_BYTES + 64);
    let (sender, receiver) = mpsc::unbounded::<Result<Bytes, std::io::Error>>();
    sender
        .unbounded_send(Ok(Bytes::copy_from_slice(first)))
        .unwrap();
    let body = reqwest::Body::wrap_stream(receiver);
    let request = app
        .root()
        .request(Method::PATCH, &Actor::file_url("/f.bin"))
        .header("if-match", etag.as_str())
        .header(IDEMPOTENCY_KEY_HEADER, uuid::Uuid::new_v4().to_string())
        .body(body)
        .send();
    let sending = tokio::spawn(request);
    let upload = wait_until("the delta's upload is registered", async || {
        pending_uploads(&app).await.into_iter().next()
    })
    .await;
    put_bytes(&app, "/f.bin", b"another writer".to_vec()).await;
    sender
        .unbounded_send(Ok(Bytes::copy_from_slice(rest)))
        .unwrap();
    drop(sender);
    let response = sending.await.unwrap().unwrap();
    assert_refused(response, 412, ErrorCode::VersionConflict).await;
    wait_until("the lost write's key is queued", async || {
        queued(&app).await.contains(&upload).then_some(())
    })
    .await;
    assert_stored(&app, "/f.bin", b"another writer", false).await;
}

#[tokio::test]
async fn result_over_max_file_bytes_is_413() {
    let app = TestApp::spawn_with(|config| config.limits.upload.max_file_bytes = 100).await;
    let base = vec![b'a'; 90];
    let etag = put_bytes(&app, "/f.md", base.clone()).await;
    let response = patch(
        &app,
        "/f.md",
        Some(&etag),
        encode(&[copy(0, 90), literal([b'b'; 20])]),
        &[],
    )
    .await;
    assert_refused(response, 413, ErrorCode::TooLarge).await;
    // A literal declared past the limit is refused at its header, before its bytes.
    let mut declared = DELTA_MAGIC.to_vec();
    put_literal_header(&mut declared, 1_000_000);
    declared.extend_from_slice(b"few");
    let response = patch(&app, "/f.md", Some(&etag), declared, &[]).await;
    assert_refused(response, 413, ErrorCode::TooLarge).await;
    assert_stored(&app, "/f.md", &base, false).await;
}

#[tokio::test]
async fn expected_hash_mismatch_is_422_and_queues_the_key() {
    let app = TestApp::spawn().await;
    let (other, _) = hashed(b"something else");
    let mismatch = [(CONTENT_HASH_HEADER, other.to_hex())];
    let inline_tag = put_bytes(&app, "/f.md", b"abc".to_vec()).await;
    let response = patch(
        &app,
        "/f.md",
        Some(&inline_tag),
        encode(&[copy(0, 3), literal("d")]),
        &mismatch,
    )
    .await;
    assert_refused(response, 422, ErrorCode::ContentMismatch).await;

    let base = pattern(LARGE_FILE_BYTES);
    let large_tag = put_bytes(&app, "/big.bin", base.clone()).await;
    let grow = [copy(0, LARGE_FILE_BYTES), literal("more")];
    let response = patch(&app, "/big.bin", Some(&large_tag), encode(&grow), &mismatch).await;
    assert_refused(response, 422, ErrorCode::ContentMismatch).await;
    wait_until("the refused delta's key is queued", async || {
        (queued(&app).await.len() == 1).then_some(())
    })
    .await;
    assert_stored(&app, "/f.md", b"abc", false).await;
    assert_stored(&app, "/big.bin", &base, true).await;

    let expected = applied(&base, &grow);
    let matching = [(CONTENT_HASH_HEADER, hashed(&expected).0.to_hex())];
    let response = patch(&app, "/big.bin", Some(&large_tag), encode(&grow), &matching).await;
    assert_eq!(response.status(), 200, "a matching hash is stored");
    assert_stored(&app, "/big.bin", &expected, true).await;
}

#[tokio::test]
async fn content_digest_covers_the_delta_body() {
    let app = TestApp::spawn().await;
    let etag = put_bytes(&app, "/f.md", b"abc".to_vec()).await;
    let commands = [copy(0, 3), literal("d")];
    let delta = encode(&commands);
    let digest = |body: &[u8]| {
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(body));
        ("content-digest", format!("sha-256=:{encoded}:"))
    };
    let of_result = [digest(b"abcd")];
    let response = patch(&app, "/f.md", Some(&etag), delta.clone(), &of_result).await;
    assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    assert_stored(&app, "/f.md", b"abc", false).await;

    let of_delta = [digest(&delta)];
    let response = patch(&app, "/f.md", Some(&etag), delta, &of_delta).await;
    assert_eq!(response.status(), 200, "the digest of the delta matches");
    assert_stored(&app, "/f.md", b"abcd", false).await;
}

#[tokio::test]
async fn a_committed_key_replays_after_412() {
    let app = TestApp::spawn().await;
    let etag = put_bytes(&app, "/log.md", b"a".to_vec()).await;
    let key = [(IDEMPOTENCY_KEY_HEADER, uuid::Uuid::new_v4().to_string())];
    let delta = encode(&[copy(0, 1), literal("b")]);
    let first = patch(&app, "/log.md", Some(&etag), delta.clone(), &key).await;
    assert_eq!(first.status(), 200);
    let retry = patch(&app, "/log.md", Some(&etag), delta, &key).await;
    assert_eq!(retry.status(), 200, "the retry gets the first answer");
    assert_eq!(etag_of(&retry), etag_of(&first));
    let (first, retry): (EntryMeta, EntryMeta) =
        (first.json().await.unwrap(), retry.json().await.unwrap());
    assert_eq!(retry, first);
    assert_stored(&app, "/log.md", b"ab", false).await;

    let put_with_the_key = app
        .root()
        .request(Method::PUT, &Actor::file_url("/log.md"))
        .header("if-match", etag.as_str())
        .header(key[0].0, &key[0].1)
        .body("c")
        .send()
        .await
        .unwrap();
    assert_refused(put_with_the_key, 412, ErrorCode::VersionConflict).await;
}

/// Under the server's drain cap, so the whole body is read before the answer.
const STRICT_BODY_BYTES: usize = 6 * 1024 * 1024;

/// A `PATCH` over a plain TCP connection that sends its whole body before it reads anything,
/// as a proxy that forwards the request first does, and asks the server to close after its
/// answer: the answer's head and body as text. A reset while sending fails the test.
async fn strict_patch(
    app: &TestApp,
    path: &str,
    if_match: &ETag,
    key: &str,
    body: &[u8],
) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let address = app.base_url.trim_start_matches("http://");
    let mut connection = tokio::net::TcpStream::connect(address).await.unwrap();
    let head = format!(
        "PATCH {} HTTP/1.1\r\nhost: {address}\r\n{TENANT_HEADER}: {}\r\nif-match: {}\r\n\
         {IDEMPOTENCY_KEY_HEADER}: {key}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        Actor::file_url(path),
        app.tenant,
        if_match.as_str(),
        body.len()
    );
    connection.write_all(head.as_bytes()).await.unwrap();
    connection
        .write_all(body)
        .await
        .expect("the whole body is sent: the server reads it before closing");
    let mut answer = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), connection.read_to_end(&mut answer))
        .await
        .expect("the answer arrives")
        .expect("the answer is read, not reset");
    String::from_utf8_lossy(&answer).into_owned()
}

/// A retry of a committed key is answered before its body is read (the base changed, so the
/// recorded answer is replayed). The server reads the rest of the body before answering, so
/// a client that sends its whole body first still gets that answer, not a reset.
#[tokio::test]
async fn a_replayed_answer_reaches_a_client_that_sends_its_whole_body_first() {
    let app = TestApp::spawn().await;
    let etag = put_bytes(&app, "/log.md", b"a".to_vec()).await;
    let key = uuid::Uuid::new_v4().to_string();
    let delta = encode(&[copy(0, 1), literal(pattern(STRICT_BODY_BYTES))]);
    let keyed = [(IDEMPOTENCY_KEY_HEADER, key.clone())];
    let first = patch(&app, "/log.md", Some(&etag), delta.clone(), &keyed).await;
    assert_eq!(first.status(), 200);
    let answer = strict_patch(&app, "/log.md", &etag, &key, &delta).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let replayed_etag = format!("etag: {}", etag_of(&first).as_str());
    assert!(
        answer
            .to_lowercase()
            .contains(&replayed_etag.to_lowercase()),
        "{answer}"
    );
}

#[tokio::test]
async fn a_delta_save_merges_and_releases_the_old_key_like_put() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    put_large(&app, "/docs/big.bin", 1).await;
    invariant::check(&app, None).await;
    same_minute(&app).await;
    // The pair must share a minute: the invariant is checked after it, not between.
    let base = vec![2u8; LARGE_FILE_BYTES];
    let etag = put_bytes(&app, "/docs/big.bin", base.clone()).await;
    let merged_away = object_key(&app, "/docs/big.bin").await;
    let commands = [copy(0, LARGE_FILE_BYTES), literal("tail")];
    patch_and_check(&app, "/docs/big.bin", &base, &etag, &commands, true).await;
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
async fn identical_result_makes_no_version() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    let base = vec![1u8; LARGE_FILE_BYTES];
    let etag = put_bytes(&app, "/docs/big.bin", base.clone()).await;
    invariant::check(&app, None).await;
    let old = object_key(&app, "/docs/big.bin").await;
    let commands = [copy(0, 100), copy(100, LARGE_FILE_BYTES - 100)];
    patch_and_check(&app, "/docs/big.bin", &base, &etag, &commands, true).await;
    let versions = versions_at(&app, "/docs/big.bin").await;
    assert_eq!(kinds(&versions), ["create"], "no version, no merge");
    assert_eq!(versions[0].object_key.as_deref(), Some(old.as_str()));
    assert_eq!(queued(&app).await, BTreeSet::new());
}

// The part-copy path: bases of at least 16 MiB in object storage. On RustFS a part copy is a
// real disk copy, so the bases are only a little over the threshold.

const MIB: usize = 1024 * 1024;
/// Over `PART_COPY_MIN_BASE_BYTES`, with a short last block (four 4 MiB blocks and 1 MiB + 5).
const PART_COPY_BASE_BYTES: usize = 17 * MIB + 5;
const PART_MIN_BYTES: u64 = 5 * 1024 * 1024;

/// What a `CountingStore` saw: bytes handed to upload parts and to part copies, the bytes of
/// ranged reads, the size of each part by number, and how composed uploads ended.
#[derive(Default)]
struct Counts {
    uploaded: AtomicU64,
    copied: AtomicU64,
    ranged_reads: AtomicU64,
    ranged_gets: AtomicUsize,
    parts: Mutex<BTreeMap<u16, u64>>,
    composed: AtomicUsize,
    completed: AtomicUsize,
    aborted: AtomicUsize,
}

impl Counts {
    fn part(&self, number: u16, len: u64) {
        self.parts.lock().unwrap().insert(number, len);
    }

    /// Every part but the last is at least S3's minimum, and parts are numbered from 1 on.
    fn assert_parts_legal(&self) {
        let parts = self.parts.lock().unwrap();
        let numbers: Vec<u16> = parts.keys().copied().collect();
        let last = u16::try_from(numbers.len()).unwrap();
        assert_eq!(numbers, (1..=last).collect::<Vec<_>>());
        let sizes: Vec<u64> = parts.values().copied().collect();
        if let Some((_, all_but_last)) = sizes.split_last() {
            assert!(
                all_but_last.iter().all(|len| *len >= PART_MIN_BYTES),
                "a short part: {sizes:?}"
            );
        }
    }
}

/// The server's blob store, counting what the part-copy path sends and reads.
struct CountingStore {
    inner: Arc<dyn BlobStore>,
    counts: Arc<Counts>,
}

struct CountingUpload {
    inner: Box<dyn ComposedUpload>,
    counts: Arc<Counts>,
}

#[async_trait]
impl ComposedUpload for CountingUpload {
    async fn upload_part(&mut self, number: u16, bytes: Bytes) -> Result<(), BlobError> {
        let len = bytes.len() as u64;
        self.counts.uploaded.fetch_add(len, Ordering::SeqCst);
        self.counts.part(number, len);
        self.inner.upload_part(number, bytes).await
    }
    async fn copy_part(
        &mut self,
        number: u16,
        source: &BlobKey,
        range: ByteRange,
    ) -> Result<(), BlobError> {
        let len = range.end_exclusive - range.start;
        self.counts.copied.fetch_add(len, Ordering::SeqCst);
        self.counts.part(number, len);
        self.inner.copy_part(number, source, range).await
    }
    async fn complete(self: Box<Self>) -> Result<(), BlobError> {
        self.counts.completed.fetch_add(1, Ordering::SeqCst);
        self.inner.complete().await
    }
    async fn abort(self: Box<Self>) -> Result<(), BlobError> {
        self.counts.aborted.fetch_add(1, Ordering::SeqCst);
        self.inner.abort().await
    }
}

#[async_trait]
impl BlobStore for CountingStore {
    async fn start_upload(&self, key: &BlobKey) -> Result<Box<dyn BlobUpload>, BlobError> {
        self.inner.start_upload(key).await
    }
    async fn compose_upload(&self, key: &BlobKey) -> Result<Box<dyn ComposedUpload>, BlobError> {
        self.counts.composed.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(CountingUpload {
            inner: self.inner.compose_upload(key).await?,
            counts: self.counts.clone(),
        }))
    }
    async fn get(&self, key: &BlobKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError> {
        if let Some(range) = range {
            let len = range.end_exclusive - range.start;
            self.counts.ranged_reads.fetch_add(len, Ordering::SeqCst);
            self.counts.ranged_gets.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.get(key, range).await
    }
    async fn head(&self, key: &BlobKey) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(key).await
    }
    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
        self.inner.delete(key).await
    }
    async fn delete_many(&self, keys: &[BlobKey]) -> Vec<(BlobKey, Result<(), BlobError>)> {
        self.inner.delete_many(keys).await
    }
    async fn presign_get(&self, key: &BlobKey, ttl: Duration) -> Result<String, BlobError> {
        self.inner.presign_get(key, ttl).await
    }
}

/// An app whose blob store counts, and a file of `PART_COPY_BASE_BYTES` at `/big.bin`.
async fn part_copy_app() -> (TestApp, Arc<Counts>, Vec<u8>, ETag) {
    part_copy_app_of(PART_COPY_BASE_BYTES).await
}

/// `part_copy_app` with a base of `base_len` bytes.
async fn part_copy_app_of(base_len: usize) -> (TestApp, Arc<Counts>, Vec<u8>, ETag) {
    let counts = Arc::new(Counts::default());
    let store_counts = counts.clone();
    let app = TestApp::spawn_with_state(move |state: &mut AppState| {
        state.blobs = Arc::new(CountingStore {
            inner: state.blobs.clone(),
            counts: store_counts,
        });
    })
    .await;
    let base = pattern(base_len);
    let etag = put_bytes(&app, "/big.bin", base.clone()).await;
    (app, counts, base, etag)
}

/// The `how` series of the object-bytes counter, 0 before the first write of that kind.
async fn object_bytes_written(app: &TestApp, how: &str) -> u64 {
    let series = format!("mindmount_object_bytes_written_total{{how=\"{how}\"}}");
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
        .find_map(|line| line.strip_prefix(series.as_str()))
        .map_or(0, |value| value.trim().parse().unwrap())
}

/// The keys queued besides `known`, once there is one.
async fn newly_queued(app: &TestApp, known: &str) -> String {
    wait_until("the refused delta's key is queued", async || {
        queued(app)
            .await
            .into_iter()
            .find(|key| key.as_str() != known)
    })
    .await
}

#[tokio::test]
async fn append_to_a_large_file_copies_and_rehashes_the_last_block() {
    let (app, counts, base, etag) = part_copy_app().await;
    let copied_before = object_bytes_written(&app, "copied").await;
    let tail = vec![b'+'; 1000];
    let commands = [copy(0, PART_COPY_BASE_BYTES), literal(&tail)];
    let expected = applied(&base, &commands);
    let response = patch(&app, "/big.bin", Some(&etag), encode(&commands), &[]).await;
    assert_eq!(response.status(), 200);
    let (uploaded, copied, read) = (
        counts.uploaded.load(Ordering::SeqCst),
        counts.copied.load(Ordering::SeqCst),
        counts.ranged_reads.load(Ordering::SeqCst),
    );
    // The result's head (the inline limit plus one byte) is read and topped up to a 5 MiB
    // upload part from the base; the rest of the base is one copy part; the tail is the last
    // upload part.
    let base_len = PART_COPY_BASE_BYTES as u64;
    assert_eq!(copied, base_len - PART_MIN_BYTES);
    assert_eq!(uploaded, PART_MIN_BYTES + tail.len() as u64);
    // Read once: the first 5 MiB for the upload part, the rest of the block it ends in (to
    // 8 MiB), and the base's short last block, which the tail now follows. Blocks 2 and 3
    // keep the base's hashes.
    let last_block = base_len - 16 * MIB as u64;
    assert_eq!(read, 8 * MIB as u64 + last_block);
    counts.assert_parts_legal();
    assert!(object_bytes_written(&app, "copied").await - copied_before >= copied);
    assert_stored(&app, "/big.bin", &expected, true).await;
}

#[tokio::test]
async fn change_in_place_in_a_large_file() {
    let (app, counts, base, etag) = part_copy_app().await;
    // Far enough in that the copy before the change is long enough to copy.
    let at = 12 * MIB + 17;
    let commands = [
        copy(0, at),
        literal(vec![0xAB; 4096]),
        copy(at + 4096, PART_COPY_BASE_BYTES - at - 4096),
    ];
    patch_and_check(&app, "/big.bin", &base, &etag, &commands, true).await;
    assert!(
        counts.copied.load(Ordering::SeqCst) > 0,
        "parts were copied"
    );
    counts.assert_parts_legal();
}

#[tokio::test]
async fn insert_near_the_top_of_a_large_file() {
    let (app, counts, base, etag) = part_copy_app().await;
    let commands = [
        copy(0, 1000),
        literal(b"inserted"),
        copy(1000, PART_COPY_BASE_BYTES - 1000),
    ];
    patch_and_check(&app, "/big.bin", &base, &etag, &commands, true).await;
    assert!(
        counts.copied.load(Ordering::SeqCst) > 0,
        "parts were copied"
    );
    counts.assert_parts_legal();
    // Every block after the insert is shifted, so none keeps its hash, yet the base is read
    // in five ranged reads: the first copy and the rest of the head (the inline limit), the
    // top-up of the first upload part, the copy part's blocks up to 16 MiB in one read, and
    // its last block once the result ended.
    assert_eq!(counts.ranged_gets.load(Ordering::SeqCst), 5);
}

/// Writes of 16 bytes at 0, 4 KiB, 8 MiB and the end of a 22 MiB base: the copies before
/// 8 MiB are too short for a part once the upload part before them is topped up, so they are
/// read into upload parts; the copy after 8 MiB is long enough to stay a copy part. Every
/// part is legal.
#[tokio::test]
async fn scattered_short_copies_widen_into_legal_parts() {
    let base_len = 22 * MIB;
    let (app, counts, base, etag) = part_copy_app_of(base_len).await;
    let (page, eight_mib, end) = (4096, 8 * MIB, base_len);
    let commands = [
        literal([1u8; 16]),
        copy(16, page - 16),
        literal([2u8; 16]),
        copy(page + 16, eight_mib - page - 16),
        literal([3u8; 16]),
        copy(eight_mib + 16, end - eight_mib - 32),
        literal([4u8; 16]),
    ];
    patch_and_check(&app, "/big.bin", &base, &etag, &commands, true).await;
    assert!(
        counts.copied.load(Ordering::SeqCst) > 0,
        "the copy after 8 MiB is a copy part"
    );
    counts.assert_parts_legal();
}

#[tokio::test]
async fn cut_of_a_large_file_to_a_few_bytes_is_stored_inline() {
    let (app, counts, base, etag) = part_copy_app().await;
    let old_key = object_key(&app, "/big.bin").await;
    let commands = [copy(4_200_000, 5), literal([0u8])];
    patch_and_check(&app, "/big.bin", &base, &etag, &commands, false).await;
    assert_eq!(
        counts.composed.load(Ordering::SeqCst),
        0,
        "no upload started"
    );
    assert_eq!(queued(&app).await, BTreeSet::from([old_key]));
}

#[tokio::test]
async fn expected_hash_mismatch_aborts_the_multipart_upload() {
    let (app, counts, base, etag) = part_copy_app().await;
    let old_key = object_key(&app, "/big.bin").await;
    let mismatch = [(CONTENT_HASH_HEADER, hashed(b"something else").0.to_hex())];
    let grow = [copy(0, PART_COPY_BASE_BYTES), literal("more")];
    let response = patch(&app, "/big.bin", Some(&etag), encode(&grow), &mismatch).await;
    assert_refused(response, 422, ErrorCode::ContentMismatch).await;
    let refused = newly_queued(&app, &old_key).await;
    assert_eq!(counts.aborted.load(Ordering::SeqCst), 1);
    assert_eq!(counts.completed.load(Ordering::SeqCst), 0);
    let object = app.state.blobs.head(&BlobKey::from_stored(refused)).await;
    assert!(object.unwrap().is_none(), "no object under the refused key");
    assert_stored(&app, "/big.bin", &base, true).await;
}

/// A `Content-Digest` of the delta is checked once its body has ended, after the parts were
/// sent: the upload is aborted and its key queued.
#[tokio::test]
async fn content_digest_mismatch_on_a_large_result_aborts_the_upload() {
    let (app, counts, base, etag) = part_copy_app().await;
    let old_key = object_key(&app, "/big.bin").await;
    let wrong = [(
        "content-digest",
        format!("sha-256=:{}:", "A".repeat(43) + "="),
    )];
    let grow = [copy(0, PART_COPY_BASE_BYTES), literal("more")];
    let response = patch(&app, "/big.bin", Some(&etag), encode(&grow), &wrong).await;
    assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    let refused = newly_queued(&app, &old_key).await;
    assert_eq!(counts.aborted.load(Ordering::SeqCst), 1);
    let object = app.state.blobs.head(&BlobKey::from_stored(refused)).await;
    assert!(object.unwrap().is_none(), "no object under the refused key");
    assert_stored(&app, "/big.bin", &base, true).await;
}

/// A base object missing from storage answers `412`, whether a ranged read or a part copy
/// finds it gone. An 8 MiB literal first makes the second delta's only use of the base one
/// copy part whose blocks all keep the base's hashes, so no read happens.
#[tokio::test]
async fn a_base_object_gone_answers_412() {
    let (app, counts, _, etag) = part_copy_app().await;
    let key = BlobKey::from_stored(object_key(&app, "/big.bin").await);
    app.state.blobs.delete(&key).await.unwrap();
    let read_first = encode(&[copy(0, PART_COPY_BASE_BYTES), literal("more")]);
    let response = patch(&app, "/big.bin", Some(&etag), read_first, &[]).await;
    assert_refused(response, 412, ErrorCode::VersionConflict).await;

    let copy_only = encode(&[literal(vec![5u8; 8 * MIB]), copy(0, PART_COPY_BASE_BYTES)]);
    let response = patch(&app, "/big.bin", Some(&etag), copy_only, &[]).await;
    assert_refused(response, 412, ErrorCode::VersionConflict).await;
    assert!(
        counts.copied.load(Ordering::SeqCst) > 0,
        "a part copy was tried"
    );
    assert_eq!(counts.completed.load(Ordering::SeqCst), 1);
    assert_eq!(
        counts.aborted.load(Ordering::SeqCst),
        0,
        "complete aborts it"
    );
}
