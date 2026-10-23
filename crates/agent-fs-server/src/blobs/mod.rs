mod s3;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use uuid::Uuid;

use crate::config::{BlobBackend, BlobConfig, Limits};
use crate::error::AppError;
pub use s3::S3BlobStore;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BlobKey(String);

impl BlobKey {
    /// A fresh random key. Content is addressed by the `blobs` table, not by the key.
    pub fn for_new_blob(prefix: &str, tenant: Uuid) -> Self {
        Self(format!(
            "{prefix}/tenants/{tenant}/blobs/{}",
            Uuid::new_v4()
        ))
    }

    pub fn from_stored(key: String) -> Self {
        Self(key)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

const STORAGE_UNAVAILABLE: &str = "object storage unavailable";

#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    #[error("object not found")]
    NotFound,
    #[error("object storage error: {0}")]
    Storage(String),
}

impl From<BlobError> for AppError {
    fn from(error: BlobError) -> Self {
        match error {
            BlobError::NotFound => AppError::internal("blob object missing from storage"),
            BlobError::Storage(message) => {
                // The message can name the endpoint, the bucket and tenant-bearing keys.
                tracing::error!(%message, "object storage error");
                AppError::unavailable(STORAGE_UNAVAILABLE)
            }
        }
    }
}

pub type ByteStream = BoxStream<'static, Result<Bytes, BlobError>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end_exclusive: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobMeta {
    pub size: u64,
}

#[async_trait]
pub trait BlobUpload: Send {
    async fn write(&mut self, chunk: Bytes) -> Result<(), BlobError>;
    async fn finish(self: Box<Self>) -> Result<(), BlobError>;
    async fn abort(self: Box<Self>) -> Result<(), BlobError>;
}

#[async_trait]
pub trait BlobStore: Send + Sync {
    async fn start_upload(&self, key: &BlobKey) -> Result<Box<dyn BlobUpload>, BlobError>;
    async fn get(&self, key: &BlobKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError>;
    async fn head(&self, key: &BlobKey) -> Result<Option<BlobMeta>, BlobError>;
    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError>;
    async fn presign_get(&self, key: &BlobKey, ttl: Duration) -> Result<String, BlobError>;
    /// Keys under `prefix` (no trailing slash) last modified before `older_than`.
    async fn list_older_than(
        &self,
        prefix: &str,
        older_than: SystemTime,
    ) -> Result<Vec<BlobKey>, BlobError>;
}

pub fn build_blob_store(
    config: &BlobConfig,
    limits: &Limits,
) -> Result<Arc<dyn BlobStore>, BlobError> {
    match config.backend {
        BlobBackend::S3 => Ok(Arc::new(S3BlobStore::new(config, limits)?)),
    }
}

#[cfg(test)]
mod tests {
    use agent_fs_proto::error::ErrorCode;

    use super::*;

    #[test]
    fn storage_errors_do_not_reach_the_client() {
        let detail = "dispatch failure: http://s3.internal:9000/bucket/agent-fs/tenants/t1/blobs/k";
        let error = AppError::from(BlobError::Storage(detail.to_owned()));
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert!(error.retry_after_secs.is_some());
        assert_eq!(error.message, "object storage unavailable");
    }
}
