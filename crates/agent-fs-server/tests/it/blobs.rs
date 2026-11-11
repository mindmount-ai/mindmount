use crate::common;

use std::time::Duration;

use agent_fs_server::blobs::{BlobKey, ByteRange, build_blob_store};
use agent_fs_server::config::{BlobBackend, BlobConfig, UploadLimits};
use agent_fs_server::store::ids::TenantId;
use bytes::Bytes;
use futures::TryStreamExt;

fn store() -> std::sync::Arc<dyn agent_fs_server::blobs::BlobStore> {
    let env = common::env();
    let config = BlobConfig {
        backend: BlobBackend::S3,
        bucket: env.bucket.clone(),
        region: "us-east-1".into(),
        endpoint: Some(env.s3_endpoint.parse().expect("the S3 endpoint is a URL")),
        force_path_style: true,
        prefix: "test".into(),
    };
    build_blob_store(&config, &UploadLimits::default()).unwrap()
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect()
}

#[tokio::test]
async fn uploads_in_parts_and_reads_back() {
    let store = store();
    let key = BlobKey::for_new_blob("test", TenantId::new_v4());
    let data = pattern(20 * 1024 * 1024);

    let mut upload = store.start_upload(&key).await.unwrap();
    for chunk in data.chunks(1024 * 1024) {
        upload.write(Bytes::copy_from_slice(chunk)).await.unwrap();
    }
    upload.finish().await.unwrap();

    assert_eq!(
        store.head(&key).await.unwrap().unwrap().size,
        data.len() as u64
    );
    let body: Vec<u8> = store
        .get(&key, None)
        .await
        .unwrap()
        .map_ok(|b| b.to_vec())
        .try_concat()
        .await
        .unwrap();
    assert_eq!(body, data);

    let range = ByteRange {
        start: 10,
        end_exclusive: 20,
    };
    let part: Vec<u8> = store
        .get(&key, Some(range))
        .await
        .unwrap()
        .map_ok(|b| b.to_vec())
        .try_concat()
        .await
        .unwrap();
    assert_eq!(part, data[10..20]);
}

#[tokio::test]
async fn abort_leaves_no_object() {
    let store = store();
    let key = BlobKey::for_new_blob("test", TenantId::new_v4());
    let mut upload = store.start_upload(&key).await.unwrap();
    upload.write(Bytes::from_static(b"partial")).await.unwrap();
    upload.abort().await.unwrap();
    assert!(store.head(&key).await.unwrap().is_none());
}

#[tokio::test]
async fn delete_is_idempotent_and_presign_names_the_key() {
    let store = store();
    let key = BlobKey::for_new_blob("test", TenantId::new_v4());
    let mut upload = store.start_upload(&key).await.unwrap();
    upload.write(Bytes::from_static(b"hello")).await.unwrap();
    upload.finish().await.unwrap();

    let url = store
        .presign_get(&key, Duration::from_secs(60))
        .await
        .unwrap();
    assert!(url.contains(key.as_str()), "{url}");

    for _ in 0..2 {
        let results = store.delete_many(std::slice::from_ref(&key)).await.unwrap();
        assert!(results.iter().all(Result::is_ok), "{results:?}");
    }
    assert!(store.head(&key).await.unwrap().is_none());
}

async fn upload_bytes(
    store: &dyn agent_fs_server::blobs::BlobStore,
    key: &BlobKey,
    data: &'static [u8],
) {
    let mut upload = store.start_upload(key).await.unwrap();
    upload.write(Bytes::from_static(data)).await.unwrap();
    upload.finish().await.unwrap();
}

#[tokio::test]
async fn delete_many_reports_each_key_and_ignores_missing_ones() {
    let store = store();
    let tenant = TenantId::new_v4();
    let a = BlobKey::for_new_blob("test", tenant);
    let missing = BlobKey::for_new_blob("test", tenant);
    let b = BlobKey::for_new_blob("test", tenant);
    upload_bytes(store.as_ref(), &a, b"a").await;
    upload_bytes(store.as_ref(), &b, b"b").await;

    let results = store
        .delete_many(&[a.clone(), missing, b.clone()])
        .await
        .unwrap();

    assert_eq!(results.len(), 3);
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    assert!(store.head(&a).await.unwrap().is_none());
    assert!(store.head(&b).await.unwrap().is_none());
}

#[tokio::test]
async fn copy_makes_an_independent_object() {
    let store = store();
    let tenant = TenantId::new_v4();
    let a = BlobKey::for_new_blob("test", tenant);
    let b = BlobKey::for_new_blob("test", tenant);
    upload_bytes(store.as_ref(), &a, b"payload").await;

    store.copy(&a, &b).await.unwrap();
    store.delete_many(std::slice::from_ref(&a)).await.unwrap();

    let body: Vec<u8> = store
        .get(&b, None)
        .await
        .unwrap()
        .map_ok(|chunk| chunk.to_vec())
        .try_concat()
        .await
        .unwrap();
    assert_eq!(body, b"payload");
}

#[tokio::test]
async fn copy_of_a_missing_object_is_not_found() {
    let store = store();
    let tenant = TenantId::new_v4();
    let from = BlobKey::for_new_blob("test", tenant);
    let to = BlobKey::for_new_blob("test", tenant);

    let result = store.copy(&from, &to).await;

    assert!(
        matches!(result, Err(agent_fs_server::blobs::BlobError::NotFound)),
        "{result:?}"
    );
}
