mod s3;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use uuid::Uuid;

use crate::config::{BlobBackend, BlobConfig, UploadLimits};
use crate::error::AppError;
use crate::store::ids::TenantId;
pub use s3::S3BlobStore;

/// An object's key, as stored in `versions.object_key` and the upload and delete tables.
#[derive(Debug, Clone, PartialEq, Eq, Hash, sqlx::Type)]
#[sqlx(transparent)]
pub struct BlobKey(String);

/// Where a tenant's blob objects live (no trailing slash): every key `for_new_blob` makes for
/// the tenant starts with it.
pub fn tenant_blob_prefix(prefix: &str, tenant: TenantId) -> String {
    format!("{prefix}/tenants/{tenant}/blobs")
}

impl BlobKey {
    /// A fresh random key, in object storage's canonical form, so the key stored is the key
    /// object storage names. Each key belongs to one version; `content_sha256` is not a key.
    pub fn for_new_blob(prefix: &str, tenant: TenantId) -> Self {
        let raw = format!("{}/{}", tenant_blob_prefix(prefix, tenant), Uuid::new_v4());
        Self(object_store::path::Path::from(raw).to_string())
    }

    pub fn from_stored(key: String) -> Self {
        Self(key)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The key as object storage names it: empty segments dropped, reserved characters
    /// percent-encoded. Listings return this form.
    pub fn canonical(&self) -> String {
        object_store::path::Path::from(self.0.as_str()).to_string()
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

/// The largest object one S3 `CopyObject` copies (5 GiB); S3 refuses a larger source, so
/// restore checks a version's size against it before calling `copy`.
pub const COPY_OBJECT_MAX_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// What one `DeleteObjects` request accepts; `delete_many` takes at most this many keys.
pub const MAX_KEYS_PER_DELETE: usize = 1_000;

#[async_trait]
pub trait BlobStore: Send + Sync {
    async fn start_upload(&self, key: &BlobKey) -> Result<Box<dyn BlobUpload>, BlobError>;
    async fn get(&self, key: &BlobKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError>;
    async fn head(&self, key: &BlobKey) -> Result<Option<BlobMeta>, BlobError>;
    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError>;
    /// Deletes up to `MAX_KEYS_PER_DELETE` keys in one `DeleteObjects` call; more is a caller
    /// bug. The outer `Err` means the whole call failed; otherwise there is one result per key,
    /// in input order, so the caller retries only the keys that failed. A key already gone is
    /// `Ok(())`: deleting is idempotent.
    async fn delete_many(&self, keys: &[BlobKey]) -> Result<Vec<Result<(), BlobError>>, BlobError>;
    /// Server-side copy: the bytes never pass through this process. A missing source is
    /// `BlobError::NotFound`.
    async fn copy(&self, from: &BlobKey, to: &BlobKey) -> Result<(), BlobError>;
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
    use agent_fs_proto::error::ErrorCode;

    use super::*;

    #[test]
    fn stored_and_listed_keys_agree_for_every_valid_prefix() {
        let tenant = TenantId::new_v4();
        for prefix in ["agent-fs", "a/b.c/d_e-1"] {
            let key = BlobKey::for_new_blob(prefix, tenant);
            assert_eq!(key.canonical(), key.as_str(), "{prefix}");
            let listed_prefix =
                object_store::path::Path::from(tenant_blob_prefix(prefix, tenant)).to_string();
            assert!(
                key.as_str().starts_with(&format!("{listed_prefix}/")),
                "{prefix}: {key:?} is not under {listed_prefix}"
            );
        }
    }

    #[test]
    fn a_stored_key_is_compared_in_canonical_form() {
        let raw = BlobKey::from_stored("agent-fs//tenants/t/blobs/k".to_owned());
        assert_eq!(raw.canonical(), "agent-fs/tenants/t/blobs/k");
    }

    #[test]
    fn storage_errors_do_not_reach_the_client() {
        let detail = "dispatch failure: http://s3.internal:9000/bucket/agent-fs/tenants/t1/blobs/k";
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
