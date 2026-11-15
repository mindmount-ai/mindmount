use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt, stream};
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::path::Path;
use object_store::signer::Signer;
use object_store::{GetOptions, GetRange, ObjectStore, ObjectStoreExt, WriteMultipart};
use tokio::sync::OnceCell;

use super::s3_compose::S3ComposedUpload;
use super::{
    BlobError, BlobKey, BlobMeta, BlobStore, BlobUpload, ByteRange, ByteStream, ComposedUpload,
};
use crate::config::{BlobConfig, UploadLimits};
use crate::error::error_chain;

/// The store named in an error built here.
pub(super) const STORE_NAME: &str = "S3";
/// The error of a key that no answer of a bulk delete named.
const UNANSWERED_DELETE: &str = "the delete request did not answer for this key";

pub struct S3BlobStore {
    store: Arc<AmazonS3>,
    /// The AWS SDK client, for what `object_store` lacks (part copies). Its configuration
    /// loads asynchronously and the store is built synchronously, so it is built on first use.
    sdk: OnceCell<aws_sdk_s3::Client>,
    config: BlobConfig,
    part_bytes: usize,
    parts_in_flight: usize,
}

/// An AWS SDK client for the configured bucket: the endpoint, region and path style of
/// `config`, credentials from the standard AWS chain (never the config file). Checksums are
/// sent only where S3 requires them, as `object_store` does, so every S3-compatible store
/// accepts the requests.
pub async fn sdk_client(config: &BlobConfig) -> aws_sdk_s3::Client {
    use aws_sdk_s3::config::{
        Builder, Region, RequestChecksumCalculation, ResponseChecksumValidation,
    };
    let shared = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(Region::new(config.region.clone()))
        .load()
        .await;
    let mut builder = Builder::from(&shared)
        .force_path_style(config.force_path_style)
        .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
        .response_checksum_validation(ResponseChecksumValidation::WhenRequired);
    if let Some(endpoint) = config.endpoint_str() {
        builder = builder.endpoint_url(endpoint);
    }
    aws_sdk_s3::Client::from_conf(builder.build())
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
            sdk: OnceCell::new(),
            config: config.clone(),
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

    async fn compose_upload(&self, key: &BlobKey) -> Result<Box<dyn ComposedUpload>, BlobError> {
        let client = self
            .sdk
            .get_or_init(|| sdk_client(&self.config))
            .await
            .clone();
        let upload = S3ComposedUpload::start(
            client,
            self.config.bucket.clone(),
            key,
            self.parts_in_flight,
        )
        .await?;
        Ok(Box::new(upload))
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

    /// A failure of a whole request names no key, and a key's own error may not either, so
    /// each key the answers did not confirm gets every error seen.
    async fn delete_many(&self, keys: &[BlobKey]) -> Vec<(BlobKey, Result<(), BlobError>)> {
        let locations: Vec<object_store::Result<Path>> = keys
            .iter()
            .map(|key| Ok(Path::from(key.as_str())))
            .collect();
        let answers: Vec<object_store::Result<Path>> = self
            .store
            .delete_stream(stream::iter(locations).boxed())
            .collect()
            .await;
        let mut deleted: HashSet<String> = HashSet::new();
        let mut errors: Vec<String> = Vec::new();
        for answer in answers {
            match answer {
                Ok(path) => {
                    deleted.insert(path.to_string());
                }
                Err(object_store::Error::NotFound { path, .. }) => {
                    deleted.insert(path);
                }
                Err(other) => errors.push(error_chain(&other)),
            }
        }
        let failure = if errors.is_empty() {
            UNANSWERED_DELETE.to_owned()
        } else {
            errors.join("; ")
        };
        keys.iter()
            .map(|key| {
                let result = if deleted.contains(key.as_str()) {
                    Ok(())
                } else {
                    Err(BlobError::Storage(object_store::Error::Generic {
                        store: STORE_NAME,
                        source: failure.clone().into(),
                    }))
                };
                (key.clone(), result)
            })
            .collect()
    }

    async fn presign_get(&self, key: &BlobKey, ttl: Duration) -> Result<String, BlobError> {
        let url = self
            .store
            .signed_url(http::Method::GET, &Path::from(key.as_str()), ttl)
            .await
            .map_err(map_error)?;
        Ok(url.to_string())
    }
}
