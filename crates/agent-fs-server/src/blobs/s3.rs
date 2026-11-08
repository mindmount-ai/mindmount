use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::{StreamExt, TryStreamExt};
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::path::Path;
use object_store::signer::Signer;
use object_store::{GetOptions, GetRange, ObjectMeta, ObjectStore, ObjectStoreExt, WriteMultipart};

use super::{BlobError, BlobKey, BlobMeta, BlobStore, BlobUpload, ByteRange, ByteStream};
use crate::config::{BlobConfig, UploadLimits};

pub struct S3BlobStore {
    store: Arc<AmazonS3>,
    part_bytes: usize,
    parts_in_flight: usize,
}

fn map_error(error: object_store::Error) -> BlobError {
    match error {
        object_store::Error::NotFound { .. } => BlobError::NotFound,
        other => BlobError::Storage(other),
    }
}

impl S3BlobStore {
    /// Credentials come from the standard AWS environment chain, never from the config file.
    pub fn new(config: &BlobConfig, limits: &UploadLimits) -> Result<Self, BlobError> {
        let mut builder = AmazonS3Builder::from_env()
            .with_bucket_name(&config.bucket)
            .with_region(&config.region)
            .with_virtual_hosted_style_request(!config.force_path_style);
        if let (Some(url), Some(endpoint)) = (&config.endpoint, config.endpoint_str()) {
            builder = builder
                .with_endpoint(endpoint)
                .with_allow_http(url.scheme() == "http");
        }
        let store = builder.build().map_err(map_error)?;
        Ok(Self {
            store: Arc::new(store),
            part_bytes: limits.upload_part_bytes,
            parts_in_flight: limits.upload_parts_in_flight,
        })
    }
}

struct S3Upload {
    writer: WriteMultipart,
    /// Parts already sent and not yet acknowledged; one more part is always being filled, so
    /// at most `upload_parts_in_flight` parts are buffered at once.
    max_pending_parts: usize,
}

#[async_trait]
impl BlobUpload for S3Upload {
    async fn write(&mut self, chunk: Bytes) -> Result<(), BlobError> {
        self.writer
            .wait_for_capacity(self.max_pending_parts)
            .await
            .map_err(map_error)?;
        self.writer.put(chunk);
        Ok(())
    }

    async fn finish(self: Box<Self>) -> Result<(), BlobError> {
        self.writer.finish().await.map(|_| ()).map_err(map_error)
    }

    async fn abort(self: Box<Self>) -> Result<(), BlobError> {
        self.writer.abort().await.map_err(map_error)
    }
}

#[async_trait]
impl BlobStore for S3BlobStore {
    async fn start_upload(&self, key: &BlobKey) -> Result<Box<dyn BlobUpload>, BlobError> {
        let upload = self
            .store
            .put_multipart(&Path::from(key.as_str()))
            .await
            .map_err(map_error)?;
        Ok(Box::new(S3Upload {
            writer: WriteMultipart::new_with_chunk_size(upload, self.part_bytes),
            max_pending_parts: self.parts_in_flight.saturating_sub(1).max(1),
        }))
    }

    async fn get(&self, key: &BlobKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError> {
        let options = GetOptions {
            range: range.map(|r| GetRange::Bounded(r.start..r.end_exclusive)),
            ..GetOptions::default()
        };
        let result = self
            .store
            .get_opts(&Path::from(key.as_str()), options)
            .await
            .map_err(map_error)?;
        Ok(result.into_stream().map_err(map_error).boxed())
    }

    async fn head(&self, key: &BlobKey) -> Result<Option<BlobMeta>, BlobError> {
        match self.store.head(&Path::from(key.as_str())).await {
            Ok(meta) => Ok(Some(BlobMeta { size: meta.size })),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(other) => Err(map_error(other)),
        }
    }

    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
        match self.store.delete(&Path::from(key.as_str())).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(other) => Err(map_error(other)),
        }
    }

    async fn presign_get(&self, key: &BlobKey, ttl: Duration) -> Result<String, BlobError> {
        let url = self
            .store
            .signed_url(http::Method::GET, &Path::from(key.as_str()), ttl)
            .await
            .map_err(map_error)?;
        Ok(url.to_string())
    }

    async fn list_older_than(
        &self,
        prefix: &str,
        older_than: SystemTime,
    ) -> Result<Vec<BlobKey>, BlobError> {
        let cutoff: DateTime<Utc> = older_than.into();
        let objects: Vec<ObjectMeta> = self
            .store
            .list(Some(&Path::from(prefix)))
            .try_collect()
            .await
            .map_err(map_error)?;
        Ok(objects
            .into_iter()
            .filter(|meta| meta.last_modified < cutoff)
            .map(|meta| BlobKey::from_stored(meta.location.to_string()))
            .collect())
    }
}
