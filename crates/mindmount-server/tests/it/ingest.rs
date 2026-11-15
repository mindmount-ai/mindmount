use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::TryStreamExt;
use mindmount_proto::error::ErrorCode;
use mindmount_server::blobs::{
    BlobError, BlobKey, BlobMeta, BlobStore, BlobUpload, ByteRange, ByteStream, ComposedUpload,
    build_blob_store,
};
use mindmount_server::db::Db;
use mindmount_server::error::AppError;
use mindmount_server::ingest::{
    ExpectedContent, IngestLimits, Stored, StoredObject, content_hash_of, ingest,
};
use mindmount_server::store::ids::{Sha256, TenantId};
use tokio::sync::Semaphore;

const PART_BYTES: usize = 8 * 1024 * 1024;
const SLOT_WAIT: Duration = Duration::from_millis(50);

fn limits(inline_max: usize, max_file_bytes: u64) -> IngestLimits {
    IngestLimits {
        inline_max,
        max_file_bytes,
        part_bytes: PART_BYTES,
        key_prefix: "ingest-test".into(),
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

/// A pool on the test database: a large body registers its upload there.
async fn test_db() -> Db {
    Db::connect(&common::env().app_db_url, 2).await.unwrap()
}

fn real_store() -> Arc<dyn BlobStore> {
    build_blob_store(&mindmount_testkit::test_config().blobs, &Default::default()).unwrap()
}

/// Counts how uploads end, and records the largest single write. With `fail_abort`, every
/// abort reports a failure (after aborting the real upload, so the test leaves nothing behind).
struct RecordingStore {
    inner: Arc<dyn BlobStore>,
    finished: Arc<AtomicUsize>,
    aborted: Arc<AtomicUsize>,
    largest_write: Arc<AtomicUsize>,
    fail_abort: bool,
}

struct RecordingUpload {
    inner: Box<dyn BlobUpload>,
    finished: Arc<AtomicUsize>,
    aborted: Arc<AtomicUsize>,
    largest_write: Arc<AtomicUsize>,
    fail_abort: bool,
}

impl RecordingStore {
    fn new() -> Self {
        Self {
            inner: real_store(),
            finished: Default::default(),
            aborted: Default::default(),
            largest_write: Default::default(),
            fail_abort: false,
        }
    }

    fn failing_abort() -> Self {
        Self {
            fail_abort: true,
            ..Self::new()
        }
    }
}

#[async_trait]
impl BlobUpload for RecordingUpload {
    async fn write(&mut self, chunk: Bytes) -> Result<(), BlobError> {
        self.largest_write.fetch_max(chunk.len(), Ordering::SeqCst);
        self.inner.write(chunk).await
    }
    async fn finish(self: Box<Self>) -> Result<(), BlobError> {
        self.finished.fetch_add(1, Ordering::SeqCst);
        self.inner.finish().await
    }
    async fn abort(self: Box<Self>) -> Result<(), BlobError> {
        self.aborted.fetch_add(1, Ordering::SeqCst);
        self.inner.abort().await?;
        if self.fail_abort {
            return Err(BlobError::NotFound);
        }
        Ok(())
    }
}

#[async_trait]
impl BlobStore for RecordingStore {
    async fn start_upload(&self, key: &BlobKey) -> Result<Box<dyn BlobUpload>, BlobError> {
        Ok(Box::new(RecordingUpload {
            inner: self.inner.start_upload(key).await?,
            finished: self.finished.clone(),
            aborted: self.aborted.clone(),
            largest_write: self.largest_write.clone(),
            fail_abort: self.fail_abort,
        }))
    }
    async fn compose_upload(&self, key: &BlobKey) -> Result<Box<dyn ComposedUpload>, BlobError> {
        self.inner.compose_upload(key).await
    }
    async fn get(&self, key: &BlobKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError> {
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

fn assert_upload_aborted(store: &RecordingStore) {
    assert_eq!(
        store.aborted.load(Ordering::SeqCst),
        1,
        "upload must be aborted"
    );
    assert_eq!(
        store.finished.load(Ordering::SeqCst),
        0,
        "no object may be completed"
    );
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
        blobs.as_ref(),
        TenantId::new_v4(),
        &limits(1024, 1 << 20),
        ExpectedContent::default(),
        &slots,
    )
    .await
    .unwrap()
}

async fn object_bytes(blobs: &dyn BlobStore, key: &BlobKey) -> Vec<u8> {
    blobs
        .get(key, None)
        .await
        .unwrap()
        .map_ok(|b| b.to_vec())
        .try_concat()
        .await
        .unwrap()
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

    let binary = vec![0xff_u8; 1025];
    let result = ingest(
        chunks(&binary, 300),
        &test_db().await,
        blobs.as_ref(),
        TenantId::new_v4(),
        &limits(1024, 1 << 20),
        ExpectedContent::default(),
        &slots,
    )
    .await
    .unwrap();
    let Stored::Blob(StoredObject { key, .. }) = result.stored else {
        panic!("expected blob, got {:?}", result.stored)
    };
    assert_eq!(object_bytes(blobs.as_ref(), &key).await, binary);

    let large = "a".repeat(5000);
    let result = ingest(
        chunks(large.as_bytes(), 700),
        &test_db().await,
        blobs.as_ref(),
        TenantId::new_v4(),
        &limits(1024, 1 << 20),
        ExpectedContent::default(),
        &slots,
    )
    .await
    .unwrap();
    let Stored::Blob(object) = result.stored else {
        panic!("expected blob")
    };
    assert_eq!(
        object_bytes(blobs.as_ref(), &object.key).await,
        large.as_bytes()
    );
    assert_eq!(result.hash, content_hash_of(large.as_bytes()));
    assert_eq!(
        (object.hash, object.size, object.blocks.len()),
        (result.hash, 5000, 1),
        "the object carries its hash, size and block hashes"
    );
}

#[tokio::test]
async fn writes_to_the_blob_store_never_exceed_the_part_size() {
    let store = RecordingStore::new();
    let slots = Semaphore::new(1);
    let data = vec![b'x'; 3 * 1024];
    let small_parts = IngestLimits {
        part_bytes: 1000,
        ..limits(10, 1 << 20)
    };
    let one_big_chunk = futures::stream::iter(vec![Ok::<_, AppError>(Bytes::from(data.clone()))]);
    let result = ingest(
        one_big_chunk,
        &test_db().await,
        &store,
        TenantId::new_v4(),
        &small_parts,
        ExpectedContent::default(),
        &slots,
    )
    .await
    .unwrap();
    assert_eq!(store.largest_write.load(Ordering::SeqCst), 1000);
    assert_eq!(store.finished.load(Ordering::SeqCst), 1);
    assert_eq!(result.size, data.len() as u64);
}

#[tokio::test]
async fn oversized_upload_is_rejected_while_streaming() {
    let store = RecordingStore::new();
    let slots = Semaphore::new(1);
    let data = vec![b'x'; 10_000];
    let error = ingest(
        chunks(&data, 1000),
        &test_db().await,
        &store,
        TenantId::new_v4(),
        &limits(100, 5_000),
        ExpectedContent::default(),
        &slots,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::TooLarge);
    assert_upload_aborted(&store);
}

#[tokio::test]
async fn digest_mismatch_is_rejected() {
    let blobs = real_store();
    let slots = Semaphore::new(1);
    let error = ingest(
        chunks(b"abc", 3),
        &test_db().await,
        blobs.as_ref(),
        TenantId::new_v4(),
        &limits(1024, 1 << 20),
        wrong_digest(),
        &slots,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
}

#[tokio::test]
async fn digest_mismatch_on_a_blob_completes_no_object() {
    let store = RecordingStore::new();
    let slots = Semaphore::new(1);
    let data = vec![b'x'; 5000];
    let error = ingest(
        chunks(&data, 700),
        &test_db().await,
        &store,
        TenantId::new_v4(),
        &limits(100, 1 << 20),
        wrong_digest(),
        &slots,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_upload_aborted(&store);
}

/// A content hash mismatch on a body over the inline limit aborts the upload: no object.
#[tokio::test]
async fn hash_mismatch_on_a_blob_completes_no_object() {
    let store = RecordingStore::new();
    let slots = Semaphore::new(1);
    let data = vec![b'x'; 5000];
    let error = ingest(
        chunks(&data, 700),
        &test_db().await,
        &store,
        TenantId::new_v4(),
        &limits(100, 1 << 20),
        ExpectedContent {
            digest: None,
            hash: Some(content_hash_of(b"other")),
        },
        &slots,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::ContentMismatch);
    assert_upload_aborted(&store);
}

/// A digest mismatch aborts the upload; when the abort itself fails, the failure is
/// logged (the bucket's lifecycle rule reaps the upload later).
#[tokio::test]
async fn a_failed_abort_is_logged() {
    let store = RecordingStore::failing_abort();
    let slots = Semaphore::new(1);
    let (_guard, logs) = common::logs::capture();
    let error = ingest(
        chunks(&[b'x'; 2_000], 700),
        &test_db().await,
        &store,
        TenantId::new_v4(),
        &limits(100, 1 << 20),
        wrong_digest(),
        &slots,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_upload_aborted(&store);
    assert!(
        logs.text().contains("multipart abort failed"),
        "{}",
        logs.text()
    );
}

#[tokio::test]
async fn interrupted_stream_fails_and_aborts() {
    let store = RecordingStore::new();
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
        &store,
        TenantId::new_v4(),
        &limits(100, 1 << 20),
        ExpectedContent::default(),
        &slots,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_upload_aborted(&store);
}

/// A fault of the source that is not the client's (the current content of an append)
/// reaches the caller as it is, not as a 400.
#[tokio::test]
async fn a_storage_error_in_the_stream_passes_through_unchanged() {
    let store = RecordingStore::new();
    let slots = Semaphore::new(1);
    let body = futures::stream::iter(vec![
        Ok(Bytes::from(vec![b'x'; 2000])),
        Err(AppError::unavailable("object storage unavailable")),
    ]);
    let error = ingest(
        body,
        &test_db().await,
        &store,
        TenantId::new_v4(),
        &limits(100, 1 << 20),
        ExpectedContent::default(),
        &slots,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert_upload_aborted(&store);
}

/// Every slot is held: the upload waits at most the slot wait, then is told to retry.
#[tokio::test]
async fn a_full_upload_queue_answers_unavailable_after_the_slot_wait() {
    let store = RecordingStore::new();
    let no_slots = Semaphore::new(0);
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        ingest(
            chunks(&[b'x'; 2_000], 500),
            &test_db().await,
            &store,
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
