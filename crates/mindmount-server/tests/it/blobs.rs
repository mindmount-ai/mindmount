use crate::common;

use std::time::Duration;

use bytes::Bytes;
use futures::TryStreamExt;
use mindmount_server::blobs::{BlobKey, ByteRange, build_blob_store};
use mindmount_server::config::{BlobBackend, BlobConfig, UploadLimits};
use mindmount_server::store::ids::TenantId;

fn store() -> std::sync::Arc<dyn mindmount_server::blobs::BlobStore> {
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

    store.delete(&key).await.unwrap();
    store.delete(&key).await.unwrap();
    assert!(store.head(&key).await.unwrap().is_none());
}
