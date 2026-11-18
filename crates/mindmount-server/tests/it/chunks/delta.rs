//! A delta write over a chunked base (spec §3, "A delta write"): output block i keeps base
//! chunk i when the delta's copies cover exactly base block i at the same position; any other
//! block is built from its literals and ranged reads of only the base chunks its copies name,
//! and written as a new chunk. Each test counts its own app's object-storage requests (the
//! process-wide counters move with every test running at the same time).

use crate::common;
use crate::files_patch::{Command, applied, copy, encode, literal};
use crate::object_queue::WrappedApp;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use common::{Actor, TestApp, etag_of};
use futures::stream::BoxStream;
use mindmount_proto::content_hash::{ContentHash, ContentHasher};
use mindmount_proto::ids::ETag;
use mindmount_server::app::AppState;
use mindmount_server::blobs::{BlobError, BlobMeta, BlobStore, ByteRange, ByteStream};
use mindmount_server::chunks::key::ChunkKey;
use reqwest::{Method, Response};
use uuid::Uuid;

use super::storage::{CHUNK, manifest_of, pattern};

/// How long a test waits for a request it expects to finish.
const REQUEST_LIMIT: Duration = Duration::from_secs(30);
const KIB: usize = 1024;

/// The object-storage requests an app made: each chunk `PUT` with its length, each `GET`
/// with its range.
#[derive(Default)]
struct Requests {
    puts: Vec<(Uuid, usize)>,
    gets: Vec<(Uuid, Option<ByteRange>)>,
}

/// The server's blob store, recording every chunk `PUT` and `GET`.
struct CountingStore {
    inner: Arc<dyn BlobStore>,
    requests: Arc<Mutex<Requests>>,
}

fn chunk_of(key: &ChunkKey) -> Uuid {
    key.chunk_id().expect("a chunk key")
}

#[async_trait]
impl BlobStore for CountingStore {
    async fn put(&self, key: &ChunkKey, bytes: Bytes) -> Result<(), BlobError> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .puts
            .push((chunk_of(key), bytes.len()));
        self.inner.put(key, bytes).await
    }
    async fn get(&self, key: &ChunkKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .gets
            .push((chunk_of(key), range));
        self.inner.get(key, range).await
    }
    async fn head(&self, key: &ChunkKey) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(key).await
    }
    async fn delete_many(&self, keys: &[ChunkKey]) -> Vec<(ChunkKey, Result<(), BlobError>)> {
        self.inner.delete_many(keys).await
    }
    fn list(&self, prefix: &str) -> BoxStream<'static, Result<ChunkKey, BlobError>> {
        self.inner.list(prefix)
    }
}

/// An app whose blob store counts its requests.
struct CountedApp {
    app: TestApp,
    requests: Arc<Mutex<Requests>>,
}

impl CountedApp {
    async fn spawn() -> Self {
        let requests = Arc::new(Mutex::new(Requests::default()));
        let store_requests = requests.clone();
        let app = TestApp::spawn_with_state(move |state: &mut AppState| {
            state.blobs = Arc::new(CountingStore {
                inner: state.blobs.clone(),
                requests: store_requests,
            });
        })
        .await;
        Self { app, requests }
    }

    /// The requests made since the last call.
    fn take(&self) -> Requests {
        std::mem::take(&mut *self.requests.lock().unwrap_or_else(PoisonError::into_inner))
    }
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

async fn patch(app: &TestApp, path: &str, etag: &ETag, commands: &[Command]) -> Response {
    app.root()
        .request(Method::PATCH, &Actor::file_url(path))
        .header("if-match", etag.as_str())
        .body(encode(commands))
        .send()
        .await
        .unwrap()
}

/// What a delta did: the base's chunk ids, the result's, and the requests it made.
struct Delta {
    base_ids: Vec<Uuid>,
    ids: Vec<Uuid>,
    requests: Requests,
}

impl Delta {
    /// The result's chunk ids that are not the base's chunk at the same position.
    fn new_positions(&self) -> Vec<usize> {
        (0..self.ids.len())
            .filter(|at| self.base_ids.get(*at) != Some(&self.ids[*at]))
            .collect()
    }

    fn bytes_written(&self) -> usize {
        self.requests.puts.iter().map(|(_, len)| len).sum()
    }

    /// The base chunks read, by position in the base.
    fn base_chunks_read(&self) -> BTreeSet<usize> {
        self.requests
            .gets
            .iter()
            .map(|(id, _)| {
                self.base_ids
                    .iter()
                    .position(|base| base == id)
                    .unwrap_or_else(|| panic!("a GET of {id}, no base chunk"))
            })
            .collect()
    }
}

/// Writes `base` at `path`, applies `commands` to it, checks that the file reads back as the
/// commands applied here, and answers what the delta did.
async fn delta_over(counted: &CountedApp, path: &str, base: &[u8], commands: &[Command]) -> Delta {
    let app = &counted.app;
    let etag = put_bytes(app, path, base.to_vec()).await;
    let (base_ids, _) = manifest_of(app, path).await;
    counted.take();
    let response = patch(app, path, &etag, commands).await;
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let requests = counted.take();
    let (ids, _) = manifest_of(app, path).await;
    let read = app.root().get_file(path).await.bytes().await.unwrap();
    assert!(
        read.as_ref() == applied(base, commands).as_slice(),
        "{path}: the content differs"
    );
    common::bucket::assert_every_chunk_accounted_for(app).await;
    Delta {
        base_ids,
        ids,
        requests,
    }
}

#[tokio::test]
async fn an_append_of_1_kb_to_a_12_mib_file_writes_one_chunk() {
    let counted = CountedApp::spawn().await;
    // The base ends 1 KB short of 12 MiB, so the append fills its last block.
    let base = pattern(3 * CHUNK - KIB);
    let commands = [copy(0, base.len()), literal(vec![7u8; KIB])];
    let delta = delta_over(&counted, "/log.bin", &base, &commands).await;

    assert_eq!(delta.ids.len(), 3);
    assert_eq!(delta.ids[..2], delta.base_ids[..2], "ids 0–1 kept");
    assert_eq!(delta.new_positions(), vec![2]);
    assert_eq!(delta.requests.puts.len(), 1, "{:?}", delta.requests.puts);
    assert!(delta.bytes_written() <= CHUNK, "{}", delta.bytes_written());
    assert_eq!(
        delta.base_chunks_read(),
        BTreeSet::from([2]),
        "only the base chunk the block copies"
    );
}

#[tokio::test]
async fn an_in_place_write_writes_only_its_block() {
    let counted = CountedApp::spawn().await;
    let base = pattern(3 * CHUNK);
    let at = CHUNK + 5 * KIB + 17;
    let commands = [
        copy(0, at),
        literal(vec![0xAB; 4 * KIB]),
        copy(at + 4 * KIB, base.len() - at - 4 * KIB),
    ];
    let delta = delta_over(&counted, "/big.bin", &base, &commands).await;

    assert_eq!(delta.new_positions(), vec![1]);
    assert_eq!(delta.requests.puts.len(), 1);
    assert!(delta.bytes_written() <= CHUNK, "{}", delta.bytes_written());
    assert_eq!(delta.base_chunks_read(), BTreeSet::from([1]));
    let read: u64 = delta
        .requests
        .gets
        .iter()
        .map(|(_, range)| {
            let range = range.expect("a ranged GET");
            range.end_exclusive - range.start
        })
        .sum();
    assert_eq!(
        read,
        (CHUNK - 4 * KIB) as u64,
        "only the copied bytes of the block"
    );
}

#[tokio::test]
async fn scattered_writes_write_only_touched_blocks() {
    let counted = CountedApp::spawn().await;
    let base = pattern(5 * CHUNK + 100);
    let edits = [10, 2 * CHUNK + 3 * KIB, 5 * CHUNK + 50];
    let mut commands = Vec::new();
    let mut from = 0;
    for at in edits {
        commands.push(copy(from, at - from));
        commands.push(literal(b"edited"));
        from = at + 6;
    }
    commands.push(copy(from, base.len() - from));
    let delta = delta_over(&counted, "/scattered.bin", &base, &commands).await;

    let touched = [0, 2, 5];
    assert_eq!(delta.new_positions(), touched);
    assert_eq!(delta.requests.puts.len(), touched.len());
    assert!(
        delta.bytes_written() <= CHUNK * touched.len(),
        "{}",
        delta.bytes_written()
    );
    assert_eq!(delta.base_chunks_read(), BTreeSet::from(touched));
}

#[tokio::test]
async fn a_fully_overwritten_block_reads_no_base_bytes() {
    let counted = CountedApp::spawn().await;
    let base = pattern(3 * CHUNK);
    let commands = [
        copy(0, CHUNK),
        literal(vec![1u8; CHUNK]),
        copy(2 * CHUNK, CHUNK),
    ];
    let delta = delta_over(&counted, "/over.bin", &base, &commands).await;

    assert_eq!(delta.new_positions(), vec![1]);
    assert!(
        delta.requests.gets.is_empty(),
        "no base bytes read: {:?}",
        delta.requests.gets
    );
}

#[tokio::test]
async fn a_block_copied_from_another_position_is_a_new_chunk() {
    let counted = CountedApp::spawn().await;
    let base = pattern(3 * CHUNK + 5);
    // Base block 2 at position 1, a whole block, and the rest of the base after it.
    let commands = [
        copy(0, CHUNK),
        copy(2 * CHUNK, CHUNK),
        copy(2 * CHUNK, CHUNK + 5),
    ];
    let delta = delta_over(&counted, "/moved.bin", &base, &commands).await;

    assert_eq!(delta.ids[0], delta.base_ids[0]);
    assert_eq!(delta.ids[2], delta.base_ids[2]);
    assert_eq!(delta.ids[3], delta.base_ids[3], "the short last block");
    assert_eq!(delta.new_positions(), vec![1]);
    assert!(
        !delta.base_ids.contains(&delta.ids[1]),
        "never another position's id"
    );
    assert_eq!(delta.requests.puts.len(), 1);
    assert_eq!(delta.base_chunks_read(), BTreeSet::from([2]));
}

/// Two copies that continue each other over block 0 are one copy of it (the delta reader
/// joins them), so the block keeps its chunk.
#[tokio::test]
async fn copies_that_continue_each_other_over_a_block_keep_its_chunk() {
    let counted = CountedApp::spawn().await;
    let base = pattern(2 * CHUNK + 9);
    let commands = [
        copy(0, 100),
        copy(100, CHUNK - 100),
        copy(CHUNK, base.len() - CHUNK),
        literal(b"tail"),
    ];
    let delta = delta_over(&counted, "/joined.bin", &base, &commands).await;

    assert_eq!(delta.ids[0], delta.base_ids[0], "chunk id 0 kept");
    assert_eq!(delta.ids[1], delta.base_ids[1]);
    assert_eq!(delta.new_positions(), vec![2]);
    assert_eq!(delta.base_chunks_read(), BTreeSet::from([2]));
}

/// The node row's content hash and packed block hashes.
async fn stored_hash(app: &TestApp, path: &str) -> (ContentHash, Vec<u8>) {
    let tenant = app.tenant_id().await;
    sqlx::query_as(
        "SELECT content_hash, content_blocks FROM nodes WHERE tenant_id = $1 AND path = $2",
    )
    .bind(tenant)
    .bind(path)
    .fetch_one(app.owner_pool().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn the_content_hash_after_a_delta_matches_a_full_upload() {
    let counted = CountedApp::spawn().await;
    let app = &counted.app;
    let base = pattern(4 * CHUNK + 300);
    // Kept blocks, an in-place change, a moved block, and an append past the base.
    let commands = [
        copy(0, CHUNK),
        copy(CHUNK, 7),
        literal(b"changed"),
        copy(CHUNK + 14, CHUNK - 14),
        copy(0, CHUNK),
        copy(3 * CHUNK, CHUNK + 300),
        literal(vec![9u8; 3 * KIB]),
    ];
    let delta = delta_over(&counted, "/delta.bin", &base, &commands).await;
    assert_eq!(delta.ids[0], delta.base_ids[0]);
    assert_eq!(delta.ids[3], delta.base_ids[3]);

    let result = applied(&base, &commands);
    put_bytes(app, "/full.bin", result.clone()).await;
    let full = stored_hash(app, "/full.bin").await;
    assert_eq!(stored_hash(app, "/delta.bin").await, full);
    let mut hasher = ContentHasher::new();
    hasher.update(&result);
    let (hash, blocks) = hasher.finish();
    assert_eq!(full, (hash, blocks.to_packed()));
}

/// The delta holds no lock while it builds: a `PUT` replaces its base while its last chunk
/// `PUT` waits. Its write then answers `412`, and its new chunk is queued, in no manifest.
#[tokio::test]
async fn a_delta_onto_a_replaced_base_is_refused_and_its_chunks_queued() {
    let wrapped = WrappedApp::spawn().await;
    let app = &wrapped.app;
    let base = pattern(3 * CHUNK - KIB);
    let etag = put_bytes(app, "/raced.bin", base.clone()).await;
    let (base_ids, _) = manifest_of(app, "/raced.bin").await;

    wrapped.gate.arm();
    let request = app
        .root()
        .request(Method::PATCH, &Actor::file_url("/raced.bin"))
        .header("if-match", etag.as_str())
        .body(encode(&[copy(0, base.len()), literal(vec![7u8; KIB])]));
    let delta = tokio::spawn(async move { request.send().await.unwrap().status().as_u16() });
    let new_chunk = wrapped.gate.reached().await;
    assert!(!base_ids.contains(&new_chunk));

    let replaced = tokio::time::timeout(REQUEST_LIMIT, app.root().put_text("/raced.bin", "new"))
        .await
        .expect("the replacing PUT waits for no lock of the delta");
    assert_eq!(replaced.status(), 200);
    wrapped.gate.release();
    let status = tokio::time::timeout(REQUEST_LIMIT, delta)
        .await
        .expect("the delta finishes")
        .unwrap();
    assert_eq!(status, 412);

    common::wait_until("the delta's new chunk is queued", async || {
        common::bucket::queued_ids(app)
            .await
            .contains(&new_chunk)
            .then_some(())
    })
    .await;
    assert!(!common::bucket::manifest_ids(app).await.contains(&new_chunk));
    assert!(!common::bucket::pending_ids(app).await.contains(&new_chunk));
    assert_eq!(
        app.root()
            .get_file("/raced.bin")
            .await
            .text()
            .await
            .unwrap(),
        "new"
    );
    common::bucket::assert_every_chunk_accounted_for(app).await;
}
