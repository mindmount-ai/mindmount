use std::fmt::Display;
use std::time::Duration;

use bytes::Bytes;
use futures::{Stream, StreamExt};
use sha2::Digest;
use tokio::sync::Semaphore;

use crate::blobs::{BlobKey, BlobStore, BlobUpload};
use crate::config::Config;
use crate::db::Db;
use crate::error::{AppError, AppResult, error_chain};
use crate::store::ids::{Sha256, TenantId};
use crate::store::object_queue::{UploadGuard, register_upload};

#[derive(Debug)]
pub enum Stored {
    /// Text kept in Postgres (`content_text`): UTF-8 without a NUL byte.
    Text(String),
    /// Any other content kept in Postgres (`content_bytes`).
    Bytes(Bytes),
    /// Content in object storage (`object_key`).
    Blob(BlobKey),
}

impl Stored {
    /// The upload rule for a body within the inline limit: text is valid UTF-8 without a NUL
    /// byte, which is what a Postgres `TEXT` column accepts, so grep, edit and read-batch can
    /// read it as a string; anything else is kept as bytes. Upload and restore both decide
    /// here, so the two never disagree.
    pub fn inline(bytes: Vec<u8>) -> Self {
        if bytes.contains(&NUL) {
            return Self::Bytes(Bytes::from(bytes));
        }
        match String::from_utf8(bytes) {
            Ok(text) => Self::Text(text),
            Err(not_utf8) => Self::Bytes(Bytes::from(not_utf8.into_bytes())),
        }
    }

    /// `inline` for a body already in a shared buffer: bytes keep that buffer, uncopied.
    pub fn inline_shared(bytes: &Bytes) -> Self {
        match std::str::from_utf8(bytes) {
            Ok(text) if !bytes.contains(&NUL) => Self::Text(text.to_owned()),
            _ => Self::Bytes(bytes.clone()),
        }
    }
}

#[derive(Debug)]
pub struct Ingested {
    pub stored: Stored,
    pub sha256: Sha256,
    pub size: u64,
    /// The pending upload of `Stored::Blob` content: its heartbeat runs until the request's
    /// write ends, lock waits and commit included, and a write that does not commit queues it.
    pub upload: Option<UploadGuard>,
}

impl Ingested {
    /// The write that stores this content committed: its upload is adopted.
    pub fn adopted(&mut self) {
        if let Some(upload) = self.upload.take() {
            upload.adopted();
        }
    }
}

pub struct IngestLimits {
    pub inline_max: usize,
    pub max_file_bytes: u64,
    /// The blob store bounds its memory only for writes of at most this size.
    pub part_bytes: usize,
    pub key_prefix: String,
    /// How long a large upload waits for an upload slot before it is told to retry.
    pub slot_wait: Duration,
}

impl IngestLimits {
    /// The server's upload limits with the tenant's inline threshold. The caller supplies
    /// `inline_max` because it comes from the tenant's settings, which `edit` already holds
    /// inside its transaction and `PUT` fetches on its own.
    pub fn new(config: &Config, inline_max: usize) -> Self {
        Self {
            inline_max,
            max_file_bytes: config.limits.upload.max_file_bytes,
            part_bytes: config.limits.upload.upload_part_bytes,
            key_prefix: config.blobs.prefix.clone(),
            slot_wait: config.limits.upload.upload_slot_wait,
        }
    }
}

struct Progress {
    hasher: sha2::Sha256,
    size: u64,
    max_file_bytes: u64,
}

impl Progress {
    fn absorb(&mut self, chunk: &[u8]) -> AppResult<()> {
        self.size += chunk.len() as u64;
        if self.size > self.max_file_bytes {
            return Err(AppError::too_large(format!(
                "file exceeds {} bytes",
                self.max_file_bytes
            )));
        }
        self.hasher.update(chunk);
        Ok(())
    }
}

const NUL: u8 = 0;

/// A body that broke off mid-upload is the client's fault. A caller maps its client body
/// stream with this; a stream with another source yields that source's own `AppError`.
pub(crate) fn interrupted(error: impl Display) -> AppError {
    AppError::invalid_request(format!("upload interrupted: {error}"))
}

fn verify_digest(actual: &Sha256, expected: Option<Sha256>) -> AppResult<()> {
    match expected {
        Some(expected) if &expected != actual => Err(AppError::invalid_request(
            "Content-Digest does not match the uploaded content",
        )),
        _ => Ok(()),
    }
}

/// Buffers at most `inline_max` bytes. A body that ends within that is stored in Postgres,
/// whatever its content, as text or bytes by the upload rule (`Stored::inline`). Otherwise
/// the buffered prefix and the rest of the stream go to object storage, hashed chunk by chunk,
/// under a new key registered as a pending upload (`register_upload`) before the first byte.
/// On an error while uploading, the multipart upload is aborted and the key queued. A failed
/// `finish`, a failed abort, or a cancelled request leaves the parts to the bucket's
/// abort-incomplete-uploads lifecycle rule (`migrate --s3-lifecycle`).
pub async fn ingest<S>(
    mut body: S,
    db: &Db,
    blobs: &dyn BlobStore,
    tenant: TenantId,
    limits: &IngestLimits,
    expected_sha256: Option<Sha256>,
    upload_slots: &Semaphore,
) -> AppResult<Ingested>
where
    S: Stream<Item = AppResult<Bytes>> + Unpin,
{
    let mut progress = Progress {
        hasher: sha2::Sha256::new(),
        size: 0,
        max_file_bytes: limits.max_file_bytes,
    };
    let mut head: Vec<u8> = Vec::new();
    let mut overflow: Option<Bytes> = None;

    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        progress.absorb(&chunk)?;
        if head.len() + chunk.len() > limits.inline_max {
            overflow = Some(chunk);
            break;
        }
        head.extend_from_slice(&chunk);
    }

    if overflow.is_none() {
        let sha256 = Sha256::from_bytes(progress.hasher.finalize().into());
        verify_digest(&sha256, expected_sha256)?;
        return Ok(Ingested {
            stored: Stored::inline(head),
            sha256,
            size: progress.size,
            upload: None,
        });
    }

    let _permit = tokio::time::timeout(limits.slot_wait, upload_slots.acquire())
        .await
        .map_err(|_| AppError::unavailable("all upload slots are busy"))?
        .map_err(|_| AppError::unavailable("server shutting down"))?;
    let key = BlobKey::for_new_blob(&limits.key_prefix, tenant);
    let pending = register_upload(db, tenant, &key).await?;
    let mut upload = blobs.start_upload(&key).await?;
    let pumped = pump(
        upload.as_mut(),
        limits.part_bytes,
        Bytes::from(head),
        overflow,
        &mut body,
        &mut progress,
    )
    .await;
    let sha256 = Sha256::from_bytes(progress.hasher.finalize().into());
    if let Err(error) = pumped.and_then(|()| verify_digest(&sha256, expected_sha256)) {
        if let Err(abort) = upload.abort().await {
            tracing::warn!(error = %error_chain(&abort), "multipart abort failed; the bucket's abort-incomplete-uploads rule will reap it");
        }
        return Err(error);
    }
    upload.finish().await?;
    Ok(Ingested {
        stored: Stored::Blob(key),
        sha256,
        size: progress.size,
        upload: Some(pending),
    })
}

async fn write_in_parts(
    upload: &mut dyn BlobUpload,
    part_bytes: usize,
    mut chunk: Bytes,
) -> AppResult<()> {
    while !chunk.is_empty() {
        let part = chunk.split_to(part_bytes.min(chunk.len()));
        upload.write(part).await?;
    }
    Ok(())
}

async fn pump<S>(
    upload: &mut dyn BlobUpload,
    part_bytes: usize,
    head: Bytes,
    overflow: Option<Bytes>,
    body: &mut S,
    progress: &mut Progress,
) -> AppResult<()>
where
    S: Stream<Item = AppResult<Bytes>> + Unpin,
{
    write_in_parts(upload, part_bytes, head).await?;
    if let Some(chunk) = overflow {
        write_in_parts(upload, part_bytes, chunk).await?;
    }
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        progress.absorb(&chunk)?;
        write_in_parts(upload, part_bytes, chunk).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::Stored;

    #[test]
    fn nul_bytes_are_not_text() {
        assert!(matches!(Stored::inline(b"a\0b".to_vec()), Stored::Bytes(_)));
    }

    #[test]
    fn utf8_is_text() {
        assert!(matches!(Stored::inline("héllo".into()), Stored::Text(text) if text == "héllo"));
    }

    #[test]
    fn invalid_utf8_without_nul_is_not_text() {
        assert!(matches!(Stored::inline(vec![0xff, 0xfe]), Stored::Bytes(_)));
    }

    #[test]
    fn empty_bytes_are_text() {
        assert!(matches!(Stored::inline(Vec::new()), Stored::Text(text) if text.is_empty()));
    }

    /// The shared-buffer form decides by the same rule.
    #[test]
    fn a_shared_body_follows_the_same_rule() {
        for body in [&b"a\0b"[..], "héllo".as_bytes(), &[0xff, 0xfe], b""] {
            let shared = Stored::inline_shared(&Bytes::copy_from_slice(body));
            match (Stored::inline(body.to_vec()), shared) {
                (Stored::Text(a), Stored::Text(b)) => assert_eq!(a, b),
                (Stored::Bytes(a), Stored::Bytes(b)) => assert_eq!(a, b),
                (owned, shared) => panic!("{body:?}: {owned:?} but {shared:?}"),
            }
        }
    }
}
