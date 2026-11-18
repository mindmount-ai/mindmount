//! How a file over the inline limit is stored: a manifest of 4 MiB chunks, each its own
//! object under `tenants/{t}/chunks/{id}` (spec §1, §3, §4).

use crate::common;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use common::{Actor, TestApp};
use futures::stream::BoxStream;
use mindmount_proto::content_hash::ContentHasher;
use mindmount_proto::wire::routes::{LIST, STAT};
use mindmount_server::app::AppState;
use mindmount_server::blobs::{
    BlobError, BlobMeta, BlobStore, ByteRange, ByteStream, build_blob_store,
};
use mindmount_server::chunks::key::ChunkKey;
use mindmount_server::chunks::upload::ChunkWriter;
use mindmount_server::db::Db;
use mindmount_server::store::ids::TenantId;
use reqwest::Method;
use uuid::Uuid;

/// A chunk's length: one content-hash block (`BLOCK_BYTES`).
pub(crate) const CHUNK: usize = 4 * 1024 * 1024;

/// Bytes that differ from one chunk to the next, so a read from the wrong chunk shows.
pub(crate) fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect()
}

/// `PUT`s `body` at `path` as root and expects success.
pub(crate) async fn put_bytes(app: &TestApp, path: &str, body: Vec<u8>) {
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url(path))
        .body(body)
        .send()
        .await
        .unwrap();
    assert!(
        response.status().is_success(),
        "{path}: {}",
        response.status()
    );
}

/// The manifest of the file at `path`: its chunk ids and its packed block hashes.
pub(crate) async fn manifest_of(app: &TestApp, path: &str) -> (Vec<Uuid>, Vec<u8>) {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let (ids, blocks): (Option<Vec<Uuid>>, Option<Vec<u8>>) =
        sqlx::query_as("SELECT chunk_ids, content_blocks FROM nodes WHERE path = $1")
            .bind(path)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    (
        ids.unwrap_or_else(|| panic!("{path} holds no chunk ids")),
        blocks.unwrap_or_else(|| panic!("{path} holds no block hashes")),
    )
}

/// The object key of chunk `id` of the app's tenant.
pub(crate) async fn chunk_key(app: &TestApp, id: Uuid) -> String {
    let tenant = app.tenant_id().await;
    format!(
        "{}/tenants/{tenant}/chunks/{id}",
        app.state.config.blobs.prefix
    )
}

async fn read_range(app: &TestApp, path: &str, range: Option<(usize, usize)>) -> (u16, Vec<u8>) {
    let mut request = app.root().request(Method::GET, &Actor::file_url(path));
    if let Some((start, end_inclusive)) = range {
        request = request.header("range", format!("bytes={start}-{end_inclusive}"));
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.bytes().await.unwrap().to_vec())
}

#[tokio::test]
async fn a_new_upload_is_cut_into_4_mib_chunks() {
    let app = TestApp::spawn().await;
    let body = pattern(2 * CHUNK + CHUNK / 4);
    put_bytes(&app, "/nine.bin", body.clone()).await;

    let (ids, packed) = manifest_of(&app, "/nine.bin").await;
    assert_eq!(ids.len(), 3, "9 MiB is three chunks: {ids:?}");
    let mut hasher = ContentHasher::new();
    hasher.update(&body);
    let (_, blocks) = hasher.finish();
    assert_eq!(
        packed,
        blocks.to_packed(),
        "the block hashes are the content hash's"
    );
    let objects = common::bucket::objects(&app).await;
    for id in &ids {
        let key = chunk_key(&app, *id).await;
        assert!(objects.contains(&key), "{key} is not in {objects:?}");
    }

    assert_eq!(
        read_range(&app, "/nine.bin", None).await,
        (200, body.clone())
    );
    let (start, end) = (CHUNK - 10, 2 * CHUNK + 10);
    assert_eq!(
        read_range(&app, "/nine.bin", Some((start, end))).await,
        (206, body[start..=end].to_vec()),
        "a range across chunks 1 and 2"
    );
}

/// The server's blob store, recording for each chunk `PUT` whether its id was already a
/// pending upload (`object_uploads`), and counting the `PUT`s.
struct RegistrationCheck {
    inner: Arc<dyn BlobStore>,
    db: Db,
    seen: Arc<Mutex<Vec<(Uuid, bool)>>>,
    puts: Arc<AtomicUsize>,
}

/// The tenant a chunk key is under: `{prefix}/tenants/{tenant}/chunks/{id}`.
fn tenant_of(key: &ChunkKey) -> TenantId {
    let mut parts = key.as_str().rsplit('/');
    let tenant = parts.nth(2).expect("a chunk key names its tenant");
    TenantId::new(Uuid::parse_str(tenant).expect("a tenant id"))
}

#[async_trait]
impl BlobStore for RegistrationCheck {
    async fn put(&self, key: &ChunkKey, bytes: Bytes) -> Result<(), BlobError> {
        let id = key.chunk_id().expect("a chunk key");
        let mut tx = self.db.tenant_tx(tenant_of(key)).await.unwrap();
        let registered: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM object_uploads WHERE chunk_id = $1)")
                .bind(id)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        tx.rollback().await.unwrap();
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((id, registered));
        self.puts.fetch_add(1, Ordering::SeqCst);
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

/// An app whose blob store is a `RegistrationCheck`, with its records.
pub(crate) async fn checked_app() -> (TestApp, Arc<Mutex<Vec<(Uuid, bool)>>>, Arc<AtomicUsize>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let puts = Arc::new(AtomicUsize::new(0));
    let (store_seen, store_puts) = (seen.clone(), puts.clone());
    let app = TestApp::spawn_with_state(move |state: &mut AppState| {
        state.blobs = Arc::new(RegistrationCheck {
            inner: state.blobs.clone(),
            db: state.db.clone(),
            seen: store_seen,
            puts: store_puts,
        });
    })
    .await;
    (app, seen, puts)
}

#[tokio::test]
async fn a_streamed_upload_of_unknown_length_registers_its_chunks_before_writing_them() {
    let (app, seen, _) = checked_app().await;
    let body = pattern(2 * CHUNK + 7);
    let pieces: Vec<Result<Bytes, std::io::Error>> = body
        .chunks(1024 * 1024 - 3)
        .map(|piece| Ok(Bytes::copy_from_slice(piece)))
        .collect();
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url("/streamed.bin"))
        .body(reqwest::Body::wrap_stream(futures::stream::iter(pieces)))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);

    let seen = seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert!(
        seen.iter().all(|(_, registered)| *registered),
        "a chunk was written before its id was registered: {seen:?}"
    );
    let (ids, _) = manifest_of(&app, "/streamed.bin").await;
    // The chunks are written a few at once, so their `PUT`s may reach the store in any order;
    // the read below checks the manifest's order.
    let written: BTreeSet<Uuid> = seen.iter().map(|(id, _)| *id).collect();
    assert_eq!(
        ids.iter().copied().collect::<BTreeSet<_>>(),
        written,
        "the manifest names the chunks written"
    );
    assert_eq!(read_range(&app, "/streamed.bin", None).await, (200, body));
    common::bucket::assert_every_chunk_accounted_for(&app).await;
}

#[tokio::test]
async fn a_restore_reuses_the_versions_manifest_and_writes_no_chunk() {
    use crate::history::policy::history_on;
    use crate::history::restore::{latest, request, restore, version_of_kind};

    let (app, _, puts) = checked_app().await;
    history_on(&app, "/docs", 30).await;
    let first = pattern(CHUNK + 9);
    put_bytes(&app, "/docs/big.bin", first.clone()).await;
    let created = latest(&app).await;
    let source = version_of_kind(&app, "/docs/big.bin", "create").await;
    put_bytes(&app, "/docs/big.bin", pattern(CHUNK + 11)).await;
    let before = puts.load(Ordering::SeqCst);

    restore(&app, &request("/docs/big.bin", created)).await;
    assert_eq!(puts.load(Ordering::SeqCst), before, "no chunk written");
    let tenant = app.tenant_id().await;
    let version_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT chunk_ids FROM versions WHERE tenant_id = $1 AND change_id = $2",
    )
    .bind(tenant)
    .bind(source)
    .fetch_one(app.owner_pool().await)
    .await
    .unwrap();
    let (ids, _) = manifest_of(&app, "/docs/big.bin").await;
    assert_eq!(ids, version_ids, "the version's manifest, copied");
    assert_eq!(read_range(&app, "/docs/big.bin", None).await, (200, first));
}

#[tokio::test]
async fn stat_and_listings_carry_no_manifest() {
    let app = TestApp::spawn().await;
    put_bytes(&app, "/d/big.bin", pattern(CHUNK + 1)).await;
    let (ids, _) = manifest_of(&app, "/d/big.bin").await;
    let stat = app
        .root()
        .request(Method::GET, STAT)
        .query(&[("path", "/d/big.bin")])
        .send()
        .await
        .unwrap();
    let list = app
        .root()
        .request(Method::GET, LIST)
        .query(&[("path", "/d")])
        .send()
        .await
        .unwrap();
    for (what, response) in [("stat", stat), ("list", list)] {
        assert_eq!(response.status(), 200, "{what}");
        let text = response.text().await.unwrap();
        assert!(text.contains("big.bin"), "{what}: {text}");
        for id in &ids {
            assert!(
                !text.contains(&id.to_string()),
                "{what} names a chunk: {text}"
            );
        }
        assert!(
            !text.contains("manifest") && !text.contains("chunk"),
            "{what}: {text}"
        );
    }
}

#[tokio::test]
async fn a_missing_chunk_is_500_before_the_first_byte() {
    let app = TestApp::spawn().await;
    put_bytes(&app, "/gone.bin", pattern(2 * CHUNK)).await;
    let (ids, _) = manifest_of(&app, "/gone.bin").await;
    let key = ChunkKey::new(
        &app.state.config.blobs.prefix,
        app.tenant_id().await,
        ids[0],
    );
    let deleted = app.state.blobs.delete_many(&[key]).await;
    assert!(deleted.iter().all(|(_, result)| result.is_ok()));

    let (_guard, logs) = common::logs::capture();
    let (status, _) = read_range(&app, "/gone.bin", None).await;
    assert_eq!(status, 500);
    let line = logs
        .text()
        .lines()
        .find(|line| line.contains("missing from object storage"))
        .map(str::to_owned)
        .unwrap_or_else(|| panic!("no error line: {}", logs.text()));
    let tenant = app.tenant_id().await.to_string();
    assert!(
        line.contains(&tenant) && line.contains(&ids[0].to_string()),
        "{line}"
    );
    assert!(!line.contains(&common::env().s3_endpoint), "{line}");
}

/// When the chunk's pending upload was last refreshed.
async fn heartbeat_at(db: &Db, tenant: TenantId, id: Uuid) -> chrono::DateTime<chrono::Utc> {
    let mut tx = db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT heartbeat_at FROM object_uploads WHERE chunk_id = $1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
}

/// An upload that registers a new batch of ids faster than its heartbeat beats keeps
/// refreshing its first ids: a new batch extends the heartbeat's ids, it does not restart its
/// wait. (Otherwise a client sending over 16 MiB a minute would never refresh any row, and an
/// upload longer than `UPLOAD_STALE_AFTER` would lose its first chunks to the stale pass.)
#[tokio::test]
async fn a_long_upload_keeps_its_first_chunks_fresh() {
    const BEAT: Duration = Duration::from_millis(200);
    const TEST_LIMIT: Duration = Duration::from_secs(30);
    let db = Db::connect(&common::env().app_db_url, 2).await.unwrap();
    let blobs = build_blob_store(&mindmount_testkit::test_config().blobs).unwrap();
    let tenant = TenantId::new_v4();
    tokio::time::timeout(TEST_LIMIT, async {
        // One id per batch: every chunk registers a new batch.
        let mut writer = ChunkWriter::new(&db, blobs, "heartbeat-test", tenant, 1, BEAT);
        writer
            .write(Bytes::from_static(b"first"), false)
            .await
            .unwrap();
        let mut tx = db.tenant_tx(tenant).await.unwrap();
        let first: Uuid = sqlx::query_scalar("SELECT chunk_id FROM object_uploads")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        let registered = heartbeat_at(&db, tenant, first).await;

        let until = Instant::now() + 3 * BEAT;
        while Instant::now() < until {
            writer
                .write(Bytes::from_static(b"next"), false)
                .await
                .unwrap();
            tokio::time::sleep(BEAT / 4).await;
        }
        assert!(
            heartbeat_at(&db, tenant, first).await > registered,
            "the first chunk's row was not refreshed in three beats"
        );
    })
    .await
    .expect("the upload finishes");
}
