mod s3;
mod s3_compose;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use uuid::Uuid;

use crate::config::{BlobBackend, BlobConfig, UploadLimits};
use crate::error::AppError;
use crate::store::ids::TenantId;
pub use s3::{S3BlobStore, sdk_client};

/// S3 refuses a multipart part below this size, except the last one.
pub const S3_MIN_PART_BYTES: u64 = 5 * 1024 * 1024;
/// S3 refuses a multipart upload of more parts than this.
pub const S3_MAX_PARTS: u64 = 10_000;
/// S3 refuses a copy part (`UploadPartCopy`) larger than this.
pub const S3_MAX_COPY_PART_BYTES: u64 = 5 * 1024 * 1024 * 1024;
/// The largest file whose parts all fit S3's part count at S3's minimum part size: the
/// ceiling of `max_file_bytes`, so a part-copy plan of any file has at most `S3_MAX_PARTS`.
pub const MAX_FILE_BYTES_CEILING: u64 = S3_MAX_PARTS * S3_MIN_PART_BYTES;

/// An S3 object's key, as `nodes.object_key` and `versions.object_key` store it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, sqlx::Type, serde::Deserialize)]
#[sqlx(transparent)]
#[serde(transparent)]
pub struct BlobKey(String);

impl BlobKey {
    /// A fresh random key under the tenant's prefix, in object storage's canonical form, so
    /// the key a listing returns is the key stored. Every upload gets its own: content is never
    /// shared by hash.
    pub fn for_new_blob(prefix: &str, tenant: TenantId) -> Self {
        let raw = format!("{prefix}/tenants/{tenant}/blobs/{}", Uuid::new_v4());
        Self(object_store::path::Path::from(raw).to_string())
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
    #[error("object storage error")]
    Storage(#[source] object_store::Error),
}

impl From<BlobError> for AppError {
    fn from(error: BlobError) -> Self {
        match error {
            BlobError::NotFound => AppError::internal("blob object missing from storage"),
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

#[async_trait]
pub trait BlobUpload: Send {
    async fn write(&mut self, chunk: Bytes) -> Result<(), BlobError>;
    async fn finish(self: Box<Self>) -> Result<(), BlobError>;
    async fn abort(self: Box<Self>) -> Result<(), BlobError>;
}

/// A multipart upload whose parts are given one by one, each either bytes or a range of an
/// existing object copied inside the store. Parts are numbered from 1 in result order; every
/// part but the last must be at least `S3_MIN_PART_BYTES`. `upload_part` and `copy_part`
/// queue the part and return once a slot is free (at most `upload_parts_in_flight` parts in
/// flight), or with the error of a part already failed. Nothing is visible under the key
/// before `complete`.
#[async_trait]
pub trait ComposedUpload: Send {
    async fn upload_part(&mut self, number: u16, bytes: Bytes) -> Result<(), BlobError>;
    /// `NotFound` when `source` is gone.
    async fn copy_part(
        &mut self,
        number: u16,
        source: &BlobKey,
        range: ByteRange,
    ) -> Result<(), BlobError>;
    /// Waits for every part; if one failed, aborts the upload and answers that failure.
    /// Otherwise the object exists.
    async fn complete(self: Box<Self>) -> Result<(), BlobError>;
    async fn abort(self: Box<Self>) -> Result<(), BlobError>;
}

#[async_trait]
pub trait BlobStore: Send + Sync {
    async fn start_upload(&self, key: &BlobKey) -> Result<Box<dyn BlobUpload>, BlobError>;
    /// A new object built from uploaded and copied parts: the part-copy path of a delta write.
    /// S3 is the only backend; a later backend implements this with its own part copy (Azure:
    /// Put Block From URL), or brings back a choice of path for a backend without one.
    async fn compose_upload(&self, key: &BlobKey) -> Result<Box<dyn ComposedUpload>, BlobError>;
    async fn get(&self, key: &BlobKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError>;
    async fn head(&self, key: &BlobKey) -> Result<Option<BlobMeta>, BlobError>;
    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError>;
    /// Deletes every key (S3 `DeleteObjects`, up to 1,000 keys a call) and answers for each
    /// one. A key already gone counts as deleted.
    async fn delete_many(&self, keys: &[BlobKey]) -> Vec<(BlobKey, Result<(), BlobError>)>;
    async fn presign_get(&self, key: &BlobKey, ttl: Duration) -> Result<String, BlobError>;
}

pub fn build_blob_store(
    config: &BlobConfig,
    limits: &UploadLimits,
) -> Result<Arc<dyn BlobStore>, BlobError> {
    match config.backend {
        BlobBackend::S3 => Ok(Arc::new(S3BlobStore::new(config, limits)?)),
    }
}

#[cfg(test)]
mod tests {
    use mindmount_proto::error::ErrorCode;

    use super::*;

    #[test]
    fn new_keys_are_canonical_and_under_the_tenant_prefix() {
        let tenant = TenantId::new_v4();
        for prefix in ["mindmount", "a/b.c/d_e-1"] {
            let key = BlobKey::for_new_blob(prefix, tenant);
            let canonical = object_store::path::Path::from(key.as_str()).to_string();
            assert_eq!(canonical, key.as_str(), "{prefix}");
            let tenant_prefix = format!("{prefix}/tenants/{tenant}/blobs/");
            assert!(
                key.as_str().starts_with(&tenant_prefix),
                "{prefix}: {key:?} is not under {tenant_prefix}"
            );
            assert_ne!(key, BlobKey::for_new_blob(prefix, tenant), "{prefix}");
        }
    }

    #[test]
    fn storage_errors_do_not_reach_the_client() {
        let detail =
            "dispatch failure: http://s3.internal:9000/bucket/mindmount/tenants/t1/blobs/k";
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
