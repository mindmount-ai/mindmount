use std::fmt::Display;
use std::time::Duration;

use bytes::Bytes;
use futures::{Stream, StreamExt};
use sha2::Digest;
use tokio::sync::Semaphore;

use crate::blobs::{BlobKey, BlobStore, BlobUpload};
use crate::config::Config;
use crate::error::{AppError, AppResult, error_chain};
use crate::store::ids::{Sha256, TenantId};

#[derive(Debug)]
pub enum Stored {
    /// Content kept in Postgres; `is_text` when the upload rule found it to be UTF-8 text
    /// without NUL, which grep, edit and read-batch rely on.
    Inline {
        bytes: Bytes,
        is_text: bool,
    },
    Blob(BlobKey),
}

#[derive(Debug)]
pub struct Ingested {
    pub stored: Stored,
    pub sha256: Sha256,
    pub size: u64,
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

/// Valid UTF-8, but text content never holds it (`convert_from` refuses it), so such
/// content goes to a blob.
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

/// Buffers at most `inline_max` bytes. If the body ends within that and is UTF-8 without a
/// NUL byte, it is stored inline. Otherwise the buffered prefix and the rest of the stream go to object
/// storage, hashed chunk by chunk. On an error while uploading, the multipart upload is
/// aborted. A failed `finish`, a failed abort, or a cancelled request leaves it to the bucket's
/// abort-incomplete-uploads lifecycle rule (`migrate --s3-lifecycle`).
pub async fn ingest<S>(
    mut body: S,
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

    if overflow.is_none() && !head.contains(&NUL) && std::str::from_utf8(&head).is_ok() {
        let sha256 = Sha256::from_bytes(progress.hasher.finalize().into());
        verify_digest(&sha256, expected_sha256)?;
        return Ok(Ingested {
            stored: Stored::Inline {
                bytes: Bytes::from(head),
                is_text: true,
            },
            sha256,
            size: progress.size,
        });
    }

    let _permit = tokio::time::timeout(limits.slot_wait, upload_slots.acquire())
        .await
        .map_err(|_| AppError::unavailable("all upload slots are busy"))?
        .map_err(|_| AppError::unavailable("server shutting down"))?;
    let key = BlobKey::for_new_blob(&limits.key_prefix, tenant);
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
