use std::fmt::Display;
use std::time::Duration;

use bytes::Bytes;
use futures::{Stream, StreamExt};
use sha2::Digest;
use tokio::sync::Semaphore;

use crate::blobs::{BlobKey, BlobStore, BlobUpload};
use crate::config::{Config, UPLOAD_HEARTBEAT};
use crate::db::Db;
use crate::error::{AppError, AppResult, error_chain};
use crate::store::ids::{Sha256, TenantId};
use crate::store::objects::{abandon_upload, register_upload, with_heartbeat};

#[derive(Debug)]
pub enum Stored {
    Inline(String),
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
    /// How long a released upload's object waits in the delete queue.
    pub delete_grace: Duration,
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
            delete_grace: config.jobs.object_delete_grace,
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

/// Valid UTF-8, but PostgreSQL `TEXT` cannot store it, so such content goes to a blob.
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
/// storage, hashed chunk by chunk. The object's key gets a pending row (`object_uploads`)
/// before the first byte and a heartbeat while it uploads; the write that commits the key
/// claims the row. Any failure after the row exists aborts the multipart upload and queues
/// the key at once; a heartbeat that finds the row gone is such a failure (see
/// `with_heartbeat`). A failed `finish`, a failed abort, or a cancelled request leaves the parts
/// to the bucket's abort-incomplete-uploads lifecycle rule (`migrate --s3-lifecycle`); a
/// cancelled request's row goes stale.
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

    if overflow.is_none() && !head.contains(&NUL) {
        match String::from_utf8(head) {
            Ok(text) => {
                let sha256 = Sha256::from_bytes(progress.hasher.finalize().into());
                verify_digest(&sha256, expected_sha256)?;
                return Ok(Ingested {
                    stored: Stored::Inline(text),
                    sha256,
                    size: progress.size,
                });
            }
            Err(not_utf8) => head = not_utf8.into_bytes(),
        }
    }

    let _permit = tokio::time::timeout(limits.slot_wait, upload_slots.acquire())
        .await
        .map_err(|_| AppError::unavailable("all upload slots are busy"))?
        .map_err(|_| AppError::unavailable("server shutting down"))?;
    let key = BlobKey::for_new_blob(&limits.key_prefix, tenant);
    register_upload(db, tenant, &key).await?;
    let upload = BlobUploadRun {
        db,
        blobs,
        tenant,
        key: &key,
        part_bytes: limits.part_bytes,
        expected_sha256,
    };
    let uploaded = upload
        .run(Bytes::from(head), overflow, &mut body, &mut progress)
        .await;
    match uploaded {
        Ok(sha256) => Ok(Ingested {
            stored: Stored::Blob(key),
            sha256,
            size: progress.size,
        }),
        Err(error) => {
            abandon_upload(db, tenant, &key, limits.delete_grace).await;
            Err(error)
        }
    }
}

/// One object upload of `ingest`, under its pending row.
struct BlobUploadRun<'a> {
    db: &'a Db,
    blobs: &'a dyn BlobStore,
    tenant: TenantId,
    key: &'a BlobKey,
    part_bytes: usize,
    expected_sha256: Option<Sha256>,
}

impl BlobUploadRun<'_> {
    /// Sends the buffered prefix and the rest of `body` and completes the object, answering
    /// its hash, with the pending row's heartbeat running. On an error before `finish`,
    /// including a heartbeat that found the row gone, the multipart upload is aborted.
    async fn run<S>(
        self,
        head: Bytes,
        overflow: Option<Bytes>,
        body: &mut S,
        progress: &mut Progress,
    ) -> AppResult<Sha256>
    where
        S: Stream<Item = AppResult<Bytes>> + Unpin,
    {
        let mut upload = self.blobs.start_upload(self.key).await?;
        let pumped = with_heartbeat(
            self.db,
            self.tenant,
            self.key,
            UPLOAD_HEARTBEAT,
            pump(
                upload.as_mut(),
                self.part_bytes,
                head,
                overflow,
                body,
                progress,
            ),
        )
        .await;
        let sha256 = Sha256::from_bytes(progress.hasher.finalize_reset().into());
        if let Err(error) = pumped.and_then(|()| verify_digest(&sha256, self.expected_sha256)) {
            if let Err(abort) = upload.abort().await {
                tracing::warn!(error = %error_chain(&abort), "multipart abort failed; the bucket's abort-incomplete-uploads rule will reap it");
            }
            return Err(error);
        }
        with_heartbeat(self.db, self.tenant, self.key, UPLOAD_HEARTBEAT, async {
            upload.finish().await.map_err(AppError::from)
        })
        .await?;
        Ok(sha256)
    }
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
