use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use mindmount_proto::content_hash::BLOCK_BYTES;
use mindmount_proto::error::ErrorCode;
use mindmount_server::blobs::{
    BlobError, BlobMeta, BlobStore, ByteRange, ByteStream, build_blob_store,
};
use mindmount_server::chunks::key::ChunkKey;
use mindmount_server::chunks::manifest::Manifest;
use mindmount_server::db::Db;
use mindmount_server::error::AppError;
use mindmount_server::ingest::{ExpectedContent, IngestLimits, Stored, content_hash_of, ingest};
use mindmount_server::store::ids::{Sha256, TenantId};
use tokio::sync::Semaphore;
use uuid::Uuid;

const KEY_PREFIX: &str = "ingest-test";
const CHUNKS_IN_FLIGHT: usize = 4;
const SLOT_WAIT: Duration = Duration::from_millis(50);
/// How long a test waits for a dropped upload to be queued.
const QUEUE_WAIT: Duration = Duration::from_secs(20);

fn limits(inline_max: usize, max_file_bytes: u64) -> IngestLimits {
    IngestLimits {
        inline_max,
        max_file_bytes,
        chunks_in_flight: CHUNKS_IN_FLIGHT,
        upload_heartbeat: mindmount_server::chunks::upload::UPLOAD_HEARTBEAT,
        key_prefix: KEY_PREFIX.into(),
        slot_wait: SLOT_WAIT,
    }
}

fn chunks(
    data: &[u8],
    size: usize,
) -> impl futures::Stream<Item = Result<Bytes, AppError>> + Unpin {
    futures::stream::iter(
        data.chunks(size)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect::<Vec<_>>(),
    )
}

/// A pool on the test database: a large body registers its chunks there.
async fn test_db() -> Db {
    Db::connect(&common::env().app_db_url, 2).await.unwrap()
}

fn real_store() -> Arc<dyn BlobStore> {
    build_blob_store(&mindmount_testkit::test_config().blobs).unwrap()
}

/// Counts the chunk `PUT`s and records the largest.
#[derive(Clone)]
struct RecordingStore {
    inner: Arc<dyn BlobStore>,
    puts: Arc<AtomicUsize>,
    largest_put: Arc<AtomicUsize>,
}

impl RecordingStore {
    fn shared() -> Arc<dyn BlobStore> {
        Arc::new(Self::counting())
    }

    fn counting() -> Self {
        Self {
            inner: real_store(),
            puts: Default::default(),
            largest_put: Default::default(),
        }
    }
}

#[async_trait]
impl BlobStore for RecordingStore {
    async fn put(&self, key: &ChunkKey, bytes: Bytes) -> Result<(), BlobError> {
        self.puts.fetch_add(1, Ordering::SeqCst);
        self.largest_put.fetch_max(bytes.len(), Ordering::SeqCst);
        self.inner.put(key, bytes).await
    }
    async fn get(&self, key: &ChunkKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError> {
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

/// The ids queued for `tenant`, once there are `count` of them.
async fn queued_ids(db: &Db, tenant: TenantId, count: usize) -> Vec<Uuid> {
    tokio::time::timeout(QUEUE_WAIT, async {
        loop {
            let mut tx = db.tenant_tx(tenant).await.unwrap();
            let ids: Vec<Uuid> = sqlx::query_scalar("SELECT chunk_id FROM object_deletes")
                .fetch_all(&mut *tx)
                .await
                .unwrap();
            if ids.len() >= count {
                return ids;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the dropped upload is queued")
}

/// A `Content-Digest` no body has.
fn wrong_digest() -> ExpectedContent {
    ExpectedContent {
        digest: Some(Sha256::from_bytes([0; 32])),
        hash: None,
    }
}

async fn ingest_small(data: &[u8]) -> mindmount_server::ingest::Ingested {
    let blobs = real_store();
    let slots = Semaphore::new(1);
    ingest(
        chunks(data, 3),
        &test_db().await,
        &blobs,
        TenantId::new_v4(),
        &limits(1024, 1 << 20),
        ExpectedContent::default(),
        &slots,
    )
    .await
    .unwrap()
}

/// The bytes of `manifest`'s chunks of `tenant`, in order.
async fn chunk_bytes(blobs: &dyn BlobStore, tenant: TenantId, manifest: &Manifest) -> Vec<u8> {
    let mut bytes = Vec::new();
    for id in &manifest.ids {
        let key = ChunkKey::new(KEY_PREFIX, tenant, *id);
        let chunk: Vec<u8> = blobs
            .get(&key, None)
            .await
            .unwrap()
            .map_ok(|b| b.to_vec())
            .try_concat()
            .await
            .unwrap();
        bytes.extend(chunk);
    }
    bytes
}

#[tokio::test]
async fn small_utf8_is_stored_in_postgres_as_text() {
    let data = "hello ünïcode".as_bytes();
    let result = ingest_small(data).await;
    assert!(matches!(
        result.stored,
        Stored::Text(ref text) if text.as_bytes() == data
    ));
    assert_eq!(result.hash, content_hash_of(data));
    assert_eq!(result.size, data.len() as u64);
}

#[tokio::test]
async fn small_bytes_with_nul_are_stored_in_postgres_as_binary() {
    let data = b"a\0b";
    let result = ingest_small(data).await;
    assert!(
        matches!(
            result.stored,
            Stored::Bytes(ref bytes) if bytes.as_ref() == data
        ),
        "{:?}",
        result.stored
    );
    assert_eq!(result.hash, content_hash_of(data));
    assert_eq!(result.size, data.len() as u64);
}

#[tokio::test]
async fn small_invalid_utf8_is_stored_in_postgres_as_binary() {
    let data = [0xff_u8, 0xfe, 0x00, 0x01];
    let result = ingest_small(&data).await;
    assert!(
        matches!(
            result.stored,
            Stored::Bytes(ref bytes) if bytes.as_ref() == data
        ),
        "{:?}",
        result.stored
    );
    assert_eq!(result.hash, content_hash_of(&data));
}

#[tokio::test]
async fn an_empty_body_is_text() {
    let result = ingest_small(b"").await;
    assert!(
        matches!(result.stored, Stored::Text(ref text) if text.is_empty()),
        "{:?}",
        result.stored
    );
    assert_eq!(result.size, 0);
}

#[tokio::test]
async fn a_body_one_byte_over_the_limit_goes_to_s3() {
    let blobs = real_store();
    let slots = Semaphore::new(1);
    let tenant = TenantId::new_v4();

    let binary = vec![0xff_u8; 1025];
    let result = ingest(
        chunks(&binary, 300),
        &test_db().await,
        &blobs,
        tenant,
        &limits(1024, 1 << 20),
        ExpectedContent::default(),
        &slots,
    )
    .await
    .unwrap();
    let Stored::Chunks(manifest) = result.stored else {
        panic!("expected chunks, got {:?}", result.stored)
    };
    assert_eq!(chunk_bytes(blobs.as_ref(), tenant, &manifest).await, binary);

    let large = "a".repeat(5000);
    let result = ingest(
        chunks(large.as_bytes(), 700),
        &test_db().await,
        &blobs,
        tenant,
        &limits(1024, 1 << 20),
        ExpectedContent::default(),
        &slots,
    )
    .await
    .unwrap();
    let Stored::Chunks(manifest) = result.stored else {
        panic!("expected chunks")
    };
    assert_eq!(
        chunk_bytes(blobs.as_ref(), tenant, &manifest).await,
        large.as_bytes()
    );
    assert_eq!(result.hash, content_hash_of(large.as_bytes()));
    assert_eq!(
        (manifest.size, manifest.ids.len(), manifest.blocks.len()),
        (5000, 1, 1),
        "the manifest carries its size, ids and block hashes"
    );
}

#[tokio::test]
async fn a_body_is_cut_into_chunks_of_one_block() {
    let store = RecordingStore::counting();
    let blobs: Arc<dyn BlobStore> = Arc::new(store.clone());
    let slots = Semaphore::new(1);
    let block = usize::try_from(BLOCK_BYTES).unwrap();
    let data = vec![b'x'; 2 * block + 5];
    let one_big_piece = futures::stream::iter(vec![Ok::<_, AppError>(Bytes::from(data.clone()))]);
    let result = ingest(
        one_big_piece,
        &test_db().await,
        &blobs,
        TenantId::new_v4(),
        &limits(10, 1 << 30),
        ExpectedContent::default(),
        &slots,
    )
    .await
    .unwrap();
    assert_eq!(store.puts.load(Ordering::SeqCst), 3);
    assert_eq!(store.largest_put.load(Ordering::SeqCst), block);
    assert_eq!(result.size, data.len() as u64);
}

#[tokio::test]
async fn oversized_upload_is_rejected_while_streaming() {
    let store = RecordingStore::counting();
    let blobs: Arc<dyn BlobStore> = Arc::new(store.clone());
    let slots = Semaphore::new(1);
    let data = vec![b'x'; 10_000];
    let error = ingest(
        chunks(&data, 1000),
        &test_db().await,
        &blobs,
        TenantId::new_v4(),
        &limits(100, 5_000),
        ExpectedContent::default(),
        &slots,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::TooLarge);
    assert_eq!(store.puts.load(Ordering::SeqCst), 0, "no chunk was whole");
}

#[tokio::test]
async fn digest_mismatch_is_rejected() {
    let blobs = real_store();
    let slots = Semaphore::new(1);
    let error = ingest(
        chunks(b"abc", 3),
        &test_db().await,
        &blobs,
        TenantId::new_v4(),
        &limits(1024, 1 << 20),
        wrong_digest(),
        &slots,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
}

/// A mismatch is known only once the body has ended, after its chunks are written: their
/// pending uploads are queued, so the delete worker deletes them.
#[tokio::test]
async fn a_mismatch_on_a_chunked_body_queues_its_chunks() {
    let mismatches = [
        (wrong_digest(), ErrorCode::InvalidRequest),
        (
            ExpectedContent {
                digest: None,
                hash: Some(content_hash_of(b"other")),
            },
            ErrorCode::ContentMismatch,
        ),
    ];
    for (expected, code) in mismatches {
        let store = RecordingStore::counting();
        let blobs: Arc<dyn BlobStore> = Arc::new(store.clone());
        let slots = Semaphore::new(1);
        let db = test_db().await;
        let tenant = TenantId::new_v4();
        let error = ingest(
            chunks(&[b'x'; 5000], 700),
            &db,
            &blobs,
            tenant,
            &limits(100, 1 << 20),
            expected,
            &slots,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, code);
        assert_eq!(store.puts.load(Ordering::SeqCst), 1);
        assert_eq!(queued_ids(&db, tenant, 1).await.len(), 1, "{code:?}");
    }
}

#[tokio::test]
async fn an_interrupted_stream_fails_and_writes_nothing() {
    let store = RecordingStore::counting();
    let blobs: Arc<dyn BlobStore> = Arc::new(store.clone());
    let slots = Semaphore::new(1);
    let body = futures::stream::iter(vec![
        Ok(Bytes::from(vec![b'x'; 2000])),
        Err(AppError::invalid_request(
            "upload interrupted: connection reset",
        )),
    ]);
    let error = ingest(
        body,
        &test_db().await,
        &blobs,
        TenantId::new_v4(),
        &limits(100, 1 << 20),
        ExpectedContent::default(),
        &slots,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(store.puts.load(Ordering::SeqCst), 0);
}

/// A fault of the source that is not the client's (the base a delta write reads)
/// reaches the caller as it is, not as a 400.
#[tokio::test]
async fn a_storage_error_in_the_stream_passes_through_unchanged() {
    let blobs = RecordingStore::shared();
    let slots = Semaphore::new(1);
    let body = futures::stream::iter(vec![
        Ok(Bytes::from(vec![b'x'; 2000])),
        Err(AppError::unavailable("object storage unavailable")),
    ]);
    let error = ingest(
        body,
        &test_db().await,
        &blobs,
        TenantId::new_v4(),
        &limits(100, 1 << 20),
        ExpectedContent::default(),
        &slots,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::Unavailable);
}

/// Every slot is held: the upload waits at most the slot wait, then is told to retry.
#[tokio::test]
async fn a_full_upload_queue_answers_unavailable_after_the_slot_wait() {
    let blobs = RecordingStore::shared();
    let no_slots = Semaphore::new(0);
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        ingest(
            chunks(&[b'x'; 2_000], 500),
            &test_db().await,
            &blobs,
            TenantId::new_v4(),
            &limits(100, 1 << 20),
            ExpectedContent::default(),
            &no_slots,
        ),
    )
    .await
    .expect("the slot wait is bounded");
    let error = outcome.unwrap_err();
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert!(error.retry_after_secs.is_some());
}
