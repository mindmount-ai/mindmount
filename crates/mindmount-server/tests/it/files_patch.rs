//! `PATCH /v1/files/{path}`: a librsync delta against the version `If-Match` names (large-file
//! writes spec, "The wire format and the route" and "The server's delta write"). Every test
//! compares what was stored with the same delta applied here, and the stored content hash and
//! block hashes with `ContentHasher` over that result, then checks the history invariant.

use std::collections::BTreeSet;
use std::time::Duration;

use bytes::Bytes;
use futures::channel::mpsc;
use mindmount_proto::content_hash::{ContentHash, ContentHasher};
use mindmount_proto::delta::{DELTA_MAGIC, END, put_copy_command, put_literal_header};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{ETag, Version};
use mindmount_proto::types::EntryMeta;
use mindmount_proto::wire::{CONTENT_HASH_HEADER, IDEMPOTENCY_KEY_HEADER};
use mindmount_server::auth::ROOT_PRINCIPAL;
use mindmount_server::chunks::key::ChunkKey;
use reqwest::{Method, Response};
use sha2::Digest;

use crate::blobs::{LARGE_FILE_BYTES, chunk_ids, put_large, queued};
use crate::common::{self, ADMIN_SCOPES, Actor, TestApp, assert_refused, etag_of, wait_until};
use crate::history::invariant;
use crate::history::policy::history_on;
use crate::history::write::{kinds, same_minute, versions_at};

/// Over two 4 MiB blocks: three chunks.
const OBJECT_BASE_BYTES: usize = 9 * 1024 * 1024;

/// One delta command, as a test writes it.
#[derive(Clone)]
pub(crate) enum Command {
    Copy { offset: u64, len: u64 },
    Literal(Vec<u8>),
}

use Command::{Copy, Literal};

pub(crate) fn copy(offset: usize, len: usize) -> Command {
    Copy {
        offset: offset as u64,
        len: len as u64,
    }
}

pub(crate) fn literal(bytes: impl AsRef<[u8]>) -> Command {
    Literal(bytes.as_ref().to_vec())
}

/// The commands as a whole delta: the magic, the commands, END.
pub(crate) fn encode(commands: &[Command]) -> Vec<u8> {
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
pub(crate) fn applied(base: &[u8], commands: &[Command]) -> Vec<u8> {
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
async fn change_in_place_in_a_chunked_file() {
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
async fn insert_shifts_the_tail_of_a_chunked_file() {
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
    let old = chunk_ids(&app, "/big.bin").await;
    patch_and_check(
        &app,
        "/big.bin",
        &base,
        &etag,
        &[copy(4_200_000, 5), literal([0u8])],
        false,
    )
    .await;
    assert_eq!(queued(&app).await, old, "the replaced chunks are queued");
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

/// A base chunk missing from storage (`NoSuchKey`) answers as a replaced base does, and is
/// not logged as an error: once its grace has passed, a replaced base is expected to be gone.
#[tokio::test]
async fn a_missing_base_chunk_is_412() {
    let app = TestApp::spawn().await;
    let base = pattern(LARGE_FILE_BYTES);
    let etag = put_bytes(&app, "/big.bin", base).await;
    let tenant = app.tenant_id().await;
    let keys: Vec<ChunkKey> = chunk_ids(&app, "/big.bin")
        .await
        .into_iter()
        .map(|id| ChunkKey::new(&app.state.config.blobs.prefix, tenant, id))
        .collect();
    app.state.blobs.delete_many(&keys).await;
    let delta = encode(&[copy(0, 10)]);
    let (_guard, logs) = common::logs::capture();
    let response = patch(&app, "/big.bin", Some(&etag), delta, &[]).await;
    assert_refused(response, 412, ErrorCode::VersionConflict).await;
    let text = logs.text();
    assert!(
        !text
            .lines()
            .any(|line| line.contains("ERROR") && line.contains("missing from object storage")),
        "{text}"
    );
}

/// The chunk ids registered as pending uploads, as the table owner reads them.
async fn pending_uploads(app: &TestApp) -> BTreeSet<uuid::Uuid> {
    let tenant = app.tenant_id().await;
    sqlx::query_scalar("SELECT chunk_id FROM object_uploads WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_all(app.owner_pool().await)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

#[tokio::test]
async fn lost_race_at_commit_is_412_and_queues_the_chunks() {
    let app = TestApp::spawn().await;
    let etag = put_bytes(&app, "/f.bin", b"base".to_vec()).await;
    let chunk = usize::try_from(mindmount_proto::content_hash::BLOCK_BYTES).unwrap();
    let new_bytes = vec![9u8; chunk + 1024];
    let mut delta = DELTA_MAGIC.to_vec();
    put_literal_header(&mut delta, new_bytes.len() as u64);
    delta.extend_from_slice(&new_bytes);
    delta.push(END);
    // The first part holds a whole chunk, so its upload starts before the rest is sent.
    let (first, rest) = delta.split_at(chunk + 64);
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
    wait_until("the lost write's chunks are queued", async || {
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
async fn expected_hash_mismatch_is_422_and_queues_the_chunks() {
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
    wait_until("the refused delta's chunks are queued", async || {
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
    let token = app
        .issuer()
        .token(&app.tenant, ROOT_PRINCIPAL, ADMIN_SCOPES, None);
    let head = format!(
        "PATCH {} HTTP/1.1\r\nhost: {address}\r\nauthorization: Bearer {token}\r\nif-match: {}\r\n\
         {IDEMPOTENCY_KEY_HEADER}: {key}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        Actor::file_url(path),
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
async fn a_delta_save_merges_and_queues_the_old_chunks_like_put() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    put_large(&app, "/docs/big.bin", 1).await;
    invariant::check(&app, None).await;
    same_minute(&app).await;
    // The pair must share a minute: the invariant is checked after it, not between.
    let created = chunk_ids(&app, "/docs/big.bin").await;
    let base = vec![2u8; LARGE_FILE_BYTES];
    let etag = put_bytes(&app, "/docs/big.bin", base.clone()).await;
    let merged_away = chunk_ids(&app, "/docs/big.bin").await;
    let commands = [copy(0, LARGE_FILE_BYTES), literal("tail")];
    patch_and_check(&app, "/docs/big.bin", &base, &etag, &commands, true).await;
    let versions = versions_at(&app, "/docs/big.bin").await;
    assert_eq!(kinds(&versions), ["create", "save"]);
    assert_eq!(
        versions[1].chunk_set(),
        Some(chunk_ids(&app, "/docs/big.bin").await),
        "the merge takes the node's new chunks"
    );
    let dropped: BTreeSet<uuid::Uuid> = created.union(&merged_away).copied().collect();
    assert_eq!(queued(&app).await, dropped);
}

#[tokio::test]
async fn identical_result_makes_no_version() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    let base = vec![1u8; LARGE_FILE_BYTES];
    let etag = put_bytes(&app, "/docs/big.bin", base.clone()).await;
    invariant::check(&app, None).await;
    let old = chunk_ids(&app, "/docs/big.bin").await;
    let commands = [copy(0, 100), copy(100, LARGE_FILE_BYTES - 100)];
    patch_and_check(&app, "/docs/big.bin", &base, &etag, &commands, true).await;
    let versions = versions_at(&app, "/docs/big.bin").await;
    assert_eq!(kinds(&versions), ["create"], "no version, no merge");
    assert_eq!(versions[0].chunk_set(), Some(old.clone()));
    assert_eq!(
        chunk_ids(&app, "/docs/big.bin").await,
        old,
        "the delta copies the base's block whole at its position: the file keeps its chunk"
    );
    assert_eq!(queued(&app).await, BTreeSet::new(), "nothing dropped");
}
