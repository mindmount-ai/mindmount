mod s3;

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;

use crate::chunks::key::ChunkKey;
use crate::config::{BlobBackend, BlobConfig};
use crate::error::AppError;
pub use s3::S3BlobStore;

const STORAGE_UNAVAILABLE: &str = "object storage unavailable";

#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    #[error("object not found")]
    NotFound,
    #[error("object storage error")]
    Storage(#[source] object_store::Error),
}

impl From<BlobError> for AppError {
    fn from(error: BlobError) -> Self {
        match error {
            BlobError::NotFound => AppError::internal("an object is missing from storage"),
            BlobError::Storage(source) => {
                // The cause can name the endpoint, the bucket and tenant-bearing keys: it is
                // logged with the error (`AppError::report`) and never sent to the client.
                AppError::unavailable(STORAGE_UNAVAILABLE).with_source(source)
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

/// Object storage as chunked storage uses it: whole objects written with one plain `PUT`,
/// ranged reads and bulk deletes, the same on every backend. A backend counts the requests
/// it sends (`telemetry::count_object_requests`), except listings: only the check command
/// lists (`chunks::check`), no API request does, and the backend does not say how many pages
/// a listing took.
#[async_trait]
pub trait BlobStore: Send + Sync {
    /// Writes `bytes` as the whole object `key`.
    async fn put(&self, key: &ChunkKey, bytes: Bytes) -> Result<(), BlobError>;
    async fn get(&self, key: &ChunkKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError>;
    async fn head(&self, key: &ChunkKey) -> Result<Option<BlobMeta>, BlobError>;
    /// Deletes every key (S3 `DeleteObjects`, up to 1,000 keys a call) and answers for each
    /// one. A key already gone counts as deleted.
    async fn delete_many(&self, keys: &[ChunkKey]) -> Vec<(ChunkKey, Result<(), BlobError>)>;
    /// Every key under the folder `prefix` (S3 `ListObjectsV2`, paged as the stream is read),
    /// in key order.
    fn list(&self, prefix: &str) -> BoxStream<'static, Result<ChunkKey, BlobError>>;
}

pub fn build_blob_store(config: &BlobConfig) -> Result<Arc<dyn BlobStore>, BlobError> {
    match config.backend {
        BlobBackend::S3 => Ok(Arc::new(S3BlobStore::new(config)?)),
    }
}

#[cfg(test)]
mod tests {
    use mindmount_proto::error::ErrorCode;

    use super::*;

    #[test]
    fn storage_errors_do_not_reach_the_client() {
        let detail =
            "dispatch failure: http://s3.internal:9000/bucket/mindmount/tenants/t1/chunks/k";
        let cause = object_store::Error::Generic {
            store: "S3",
            source: detail.into(),
        };
        let error = AppError::from(BlobError::Storage(cause));
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert!(error.retry_after_secs.is_some());
        assert_eq!(error.message, "object storage unavailable");
        assert!(error.report().contains(detail), "{}", error.report());
    }

    #[test]
    fn converting_a_storage_error_logs_nothing_and_rendering_it_logs_the_endpoint() {
        use crate::log_capture::capture_logs;
        use axum::response::IntoResponse;

        let detail = "dispatch failure: http://s3.internal:9000/bucket";
        let cause = object_store::Error::Generic {
            store: "S3",
            source: detail.into(),
        };
        let (error, converted) = capture_logs(|| AppError::from(BlobError::Storage(cause)));
        assert!(converted.is_empty(), "{converted}");
        let (_response, rendered) = capture_logs(|| error.into_response());
        assert!(rendered.contains(detail), "{rendered}");
    }
}
