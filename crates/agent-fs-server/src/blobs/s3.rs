use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::{StreamExt, TryStreamExt};
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::path::Path;
use object_store::signer::Signer;
use object_store::{GetOptions, GetRange, ObjectStore, ObjectStoreExt, WriteMultipart};

use super::{
    BlobError, BlobKey, BlobKeyStream, BlobMeta, BlobStore, BlobUpload, ByteRange, ByteStream,
    MAX_KEYS_PER_DELETE,
};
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

fn unmatched_delete_results() -> BlobError {
    BlobError::Storage(object_store::Error::Generic {
        store: "S3",
        source: "delete returned a different number of results than keys".into(),
    })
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

    async fn delete_many(&self, keys: &[BlobKey]) -> Result<Vec<Result<(), BlobError>>, BlobError> {
        debug_assert!(keys.len() <= MAX_KEYS_PER_DELETE, "{} keys", keys.len());
        let paths: Vec<_> = keys
            .iter()
            .map(|key| Ok(Path::from(key.as_str())))
            .collect();
        let items: Vec<_> = self
            .store
            .delete_stream(futures::stream::iter(paths).boxed())
            .collect()
            .await;
        // A whole failed call yields one error, and a per-key error does not name its key, only
        // its position does: a count that differs from the input cannot be matched to keys.
        if items.len() != keys.len() {
            return Err(items
                .into_iter()
                .find_map(Result::err)
                .map_or_else(unmatched_delete_results, map_error));
        }
        Ok(items
            .into_iter()
            .map(|item| match item {
                Ok(_) | Err(object_store::Error::NotFound { .. }) => Ok(()),
                Err(other) => Err(map_error(other)),
            })
            .collect())
    }

    async fn copy(&self, from: &BlobKey, to: &BlobKey) -> Result<(), BlobError> {
        self.store
            .copy(&Path::from(from.as_str()), &Path::from(to.as_str()))
            .await
            .map_err(map_error)
    }

    async fn presign_get(&self, key: &BlobKey, ttl: Duration) -> Result<String, BlobError> {
        let url = self
            .store
            .signed_url(http::Method::GET, &Path::from(key.as_str()), ttl)
            .await
            .map_err(map_error)?;
        Ok(url.to_string())
    }

    fn list_older_than(&self, prefix: &str, older_than: SystemTime) -> BlobKeyStream {
        let cutoff: DateTime<Utc> = older_than.into();
        self.store
            .list(Some(&Path::from(prefix)))
            .map_err(map_error)
            .try_filter(move |meta| futures::future::ready(meta.last_modified < cutoff))
            .map_ok(|meta| BlobKey::from_stored(meta.location.to_string()))
            .boxed()
    }
}
