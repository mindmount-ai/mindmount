use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt, stream};
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::path::Path;
use object_store::{GetOptions, GetRange, ObjectStore, ObjectStoreExt, PutPayload};

use super::{BlobError, BlobMeta, BlobStore, ByteRange, ByteStream};
use crate::chunks::key::ChunkKey;
use crate::config::BlobConfig;
use crate::error::error_chain;
use crate::telemetry::{self, ObjectRequest};

/// The store named in an error built here.
const STORE_NAME: &str = "S3";
/// The error of a key that no answer of a bulk delete named.
const UNANSWERED_DELETE: &str = "the delete request did not answer for this key";
/// Keys per S3 `DeleteObjects` request.
const KEYS_PER_DELETE_REQUEST: usize = 1_000;

pub struct S3BlobStore {
    store: Arc<AmazonS3>,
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
    pub fn new(config: &BlobConfig) -> Result<Self, BlobError> {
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
        })
    }
}

#[async_trait]
impl BlobStore for S3BlobStore {
    async fn put(&self, key: &ChunkKey, bytes: Bytes) -> Result<(), BlobError> {
        telemetry::count_object_requests(ObjectRequest::Put, 1);
        self.store
            .put(&Path::from(key.as_str()), PutPayload::from(bytes))
            .await
            .map(|_| ())
            .map_err(map_error)
    }

    async fn get(&self, key: &ChunkKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError> {
        telemetry::count_object_requests(ObjectRequest::Get, 1);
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

    async fn head(&self, key: &ChunkKey) -> Result<Option<BlobMeta>, BlobError> {
        match self.store.head(&Path::from(key.as_str())).await {
            Ok(meta) => Ok(Some(BlobMeta { size: meta.size })),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(other) => Err(map_error(other)),
        }
    }

    /// A failure of a whole request names no key, and a key's own error may not either, so
    /// each key the answers did not confirm gets every error seen.
    async fn delete_many(&self, keys: &[ChunkKey]) -> Vec<(ChunkKey, Result<(), BlobError>)> {
        telemetry::count_object_requests(
            ObjectRequest::Delete,
            keys.len().div_ceil(KEYS_PER_DELETE_REQUEST),
        );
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
}
