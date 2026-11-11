use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use agent_fs_proto::error::ErrorCode;
use agent_fs_server::blobs::{
    BlobError, BlobKey, BlobMeta, BlobStore, BlobUpload, ByteRange, ByteStream, build_blob_store,
};
use agent_fs_server::db::Db;
use agent_fs_server::error::AppError;
use agent_fs_server::ingest::{IngestLimits, Stored, ingest};
use agent_fs_server::store::ids::{Sha256, TenantId};
use async_trait::async_trait;
use bytes::Bytes;
use futures::TryStreamExt;
use tokio::sync::Semaphore;

const PART_BYTES: usize = 8 * 1024 * 1024;
const SLOT_WAIT: Duration = Duration::from_millis(50);
const DELETE_GRACE: Duration = Duration::from_secs(3_600);
/// The upload's own connections: its pending row, a heartbeat, its release.
const TEST_DB_CONNECTIONS: u32 = 2;

fn limits(inline_max: usize, max_file_bytes: u64) -> IngestLimits {
    IngestLimits {
        inline_max,
        max_file_bytes,
        part_bytes: PART_BYTES,
        key_prefix: "ingest-test".into(),
        slot_wait: SLOT_WAIT,
        delete_grace: DELETE_GRACE,
    }
}

async fn test_db() -> Db {
    Db::connect(&common::env().app_db_url, TEST_DB_CONNECTIONS)
        .await
        .unwrap()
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

fn real_store() -> Arc<dyn BlobStore> {
    build_blob_store(&agent_fs_testkit::test_config().blobs, &Default::default()).unwrap()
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
    async fn get(&self, key: &BlobKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError> {
        self.inner.get(key, range).await
    }
    async fn head(&self, key: &BlobKey) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(key).await
    }
    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
        self.inner.delete(key).await
    }
    async fn delete_many(&self, keys: &[BlobKey]) -> Result<Vec<Result<(), BlobError>>, BlobError> {
        self.inner.delete_many(keys).await
    }
    async fn copy(&self, from: &BlobKey, to: &BlobKey) -> Result<(), BlobError> {
        self.inner.copy(from, to).await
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

#[tokio::test]
async fn small_text_is_inline_and_hashed() {
    let blobs = real_store();
    let db = test_db().await;
    let slots = Semaphore::new(1);
    let data = "hello ünïcode".as_bytes();
    let result = ingest(
        chunks(data, 3),
        &db,
        blobs.as_ref(),
        TenantId::new_v4(),
        &limits(1024, 1 << 20),
        None,
        &slots,
    )
    .await
    .unwrap();
    assert!(matches!(result.stored, Stored::Inline(ref text) if text == "hello ünïcode"));
    assert_eq!(result.sha256, Sha256::of(data));
    assert_eq!(result.size, data.len() as u64);
}

#[tokio::test]
async fn binary_and_large_text_become_blobs() {
    let blobs = real_store();
    let db = test_db().await;
    let slots = Semaphore::new(1);

    let binary = [0xff_u8, 0xfe, 0x00, 0x01];
    let result = ingest(
        chunks(&binary, 2),
        &db,
        blobs.as_ref(),
        TenantId::new_v4(),
        &limits(1024, 1 << 20),
        None,
        &slots,
    )
    .await
    .unwrap();
    assert!(matches!(result.stored, Stored::Blob(_)));

    let large = "a".repeat(5000);
    let result = ingest(
        chunks(large.as_bytes(), 700),
        &db,
        blobs.as_ref(),
        TenantId::new_v4(),
        &limits(1024, 1 << 20),
        None,
        &slots,
    )
    .await
    .unwrap();
    let Stored::Blob(key) = result.stored else {
        panic!("expected blob")
    };
    let stored: Vec<u8> = blobs
        .get(&key, None)
        .await
        .unwrap()
        .map_ok(|b| b.to_vec())
        .try_concat()
        .await
        .unwrap();
    assert_eq!(stored, large.as_bytes());
    assert_eq!(result.sha256, Sha256::of(large.as_bytes()));
}

#[tokio::test]
async fn utf8_with_nul_becomes_a_blob() {
    let blobs = real_store();
    let db = test_db().await;
    let slots = Semaphore::new(1);
    let data = b"a\0b";
    let result = ingest(
        chunks(data, 3),
        &db,
        blobs.as_ref(),
        TenantId::new_v4(),
        &limits(1024, 1 << 20),
        None,
        &slots,
    )
    .await
    .unwrap();
    let Stored::Blob(key) = result.stored else {
        panic!("NUL cannot be stored in TEXT")
    };
    let stored: Vec<u8> = blobs
        .get(&key, None)
        .await
        .unwrap()
        .map_ok(|b| b.to_vec())
        .try_concat()
        .await
        .unwrap();
    assert_eq!(stored, data);
}

#[tokio::test]
async fn writes_to_the_blob_store_never_exceed_the_part_size() {
    let store = RecordingStore::new();
    let db = test_db().await;
    let slots = Semaphore::new(1);
    let data = vec![b'x'; 3 * 1024];
    let small_parts = IngestLimits {
        part_bytes: 1000,
        ..limits(10, 1 << 20)
    };
    let one_big_chunk = futures::stream::iter(vec![Ok::<_, AppError>(Bytes::from(data.clone()))]);
    let result = ingest(
        one_big_chunk,
        &db,
        &store,
        TenantId::new_v4(),
        &small_parts,
        None,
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
    let db = test_db().await;
    let slots = Semaphore::new(1);
    let data = vec![b'x'; 10_000];
    let error = ingest(
        chunks(&data, 1000),
        &db,
        &store,
        TenantId::new_v4(),
        &limits(100, 5_000),
        None,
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
    let db = test_db().await;
    let slots = Semaphore::new(1);
    let error = ingest(
        chunks(b"abc", 3),
        &db,
        blobs.as_ref(),
        TenantId::new_v4(),
        &limits(1024, 1 << 20),
        Some(Sha256::from_bytes([0; 32])),
        &slots,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
}

#[tokio::test]
async fn digest_mismatch_on_a_blob_completes_no_object() {
    let store = RecordingStore::new();
    let db = test_db().await;
    let slots = Semaphore::new(1);
    let data = vec![b'x'; 5000];
    let error = ingest(
        chunks(&data, 700),
        &db,
        &store,
        TenantId::new_v4(),
        &limits(100, 1 << 20),
        Some(Sha256::from_bytes([0; 32])),
        &slots,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_upload_aborted(&store);
}

/// A digest mismatch aborts the upload; when the abort itself fails, the failure is
/// logged (the bucket's lifecycle rule reaps the upload later).
#[tokio::test]
async fn a_failed_abort_is_logged() {
    let store = RecordingStore::failing_abort();
    let db = test_db().await;
    let slots = Semaphore::new(1);
    let (_guard, logs) = common::logs::capture();
    let error = ingest(
        chunks(&[b'x'; 2_000], 700),
        &db,
        &store,
        TenantId::new_v4(),
        &limits(100, 1 << 20),
        Some(Sha256::from_bytes([0; 32])),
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
    let db = test_db().await;
    let slots = Semaphore::new(1);
    let body = futures::stream::iter(vec![
        Ok(Bytes::from(vec![b'x'; 2000])),
        Err(AppError::invalid_request(
            "upload interrupted: connection reset",
        )),
    ]);
    let error = ingest(
        body,
        &db,
        &store,
        TenantId::new_v4(),
        &limits(100, 1 << 20),
        None,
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
    let db = test_db().await;
    let slots = Semaphore::new(1);
    let body = futures::stream::iter(vec![
        Ok(Bytes::from(vec![b'x'; 2000])),
        Err(AppError::unavailable("object storage unavailable")),
    ]);
    let error = ingest(
        body,
        &db,
        &store,
        TenantId::new_v4(),
        &limits(100, 1 << 20),
        None,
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
    let db = test_db().await;
    let no_slots = Semaphore::new(0);
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        ingest(
            chunks(&[b'x'; 2_000], 500),
            &db,
            &store,
            TenantId::new_v4(),
            &limits(100, 1 << 20),
            None,
            &no_slots,
        ),
    )
    .await
    .expect("the slot wait is bounded");
    let error = outcome.unwrap_err();
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert!(error.retry_after_secs.is_some());
}

/// The keys `tenant` has in `table` (`object_uploads` or `object_deletes`).
async fn keys_in(db: &Db, tenant: TenantId, table: &str) -> Vec<String> {
    let mut tx = db.tenant_tx(tenant).await.unwrap();
    let keys = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT object_key FROM {table}"
    )))
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    keys
}

/// A finished upload stays pending until a write commits it: the commit claims the row.
#[tokio::test]
async fn a_blob_ingest_leaves_its_key_pending() {
    let db = test_db().await;
    let blobs = real_store();
    let slots = Semaphore::new(1);
    let tenant = TenantId::new_v4();
    let result = ingest(
        chunks(&[b'x'; 2_000], 700),
        &db,
        blobs.as_ref(),
        tenant,
        &limits(100, 1 << 20),
        None,
        &slots,
    )
    .await
    .unwrap();
    let Stored::Blob(key) = result.stored else {
        panic!("expected blob")
    };
    assert_eq!(keys_in(&db, tenant, "object_uploads").await, [key.as_str()]);
    assert!(keys_in(&db, tenant, "object_deletes").await.is_empty());
}

/// A failed upload releases its key to the delete queue at once, not after the stale age.
#[tokio::test]
async fn a_failed_blob_ingest_queues_its_key() {
    let db = test_db().await;
    let store = RecordingStore::new();
    let slots = Semaphore::new(1);
    let tenant = TenantId::new_v4();
    let error = ingest(
        chunks(&[b'x'; 2_000], 700),
        &db,
        &store,
        tenant,
        &limits(100, 1 << 20),
        Some(Sha256::from_bytes([0; 32])),
        &slots,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_upload_aborted(&store);
    assert!(keys_in(&db, tenant, "object_uploads").await.is_empty());
    assert_eq!(keys_in(&db, tenant, "object_deletes").await.len(), 1);
}
