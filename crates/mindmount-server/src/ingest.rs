use std::fmt::Display;
use std::time::Duration;

use bytes::Bytes;
use futures::{Stream, StreamExt};
use mindmount_proto::content_hash::{BlockHashes, ContentHash, ContentHasher};
use sha2::Digest;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::blobs::{BlobKey, BlobStore, BlobUpload};
use crate::config::Config;
use crate::db::Db;
use crate::error::{AppError, AppResult, error_chain};
use crate::store::ids::{Sha256, TenantId};
use crate::store::object_queue::{UploadGuard, register_upload};
use crate::telemetry::{self, ObjectWrite};

/// Content in object storage: its key, with what every row that names the key stores next to
/// it. Copying a key means copying this whole value, so a key never travels without its
/// block hashes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredObject {
    pub key: BlobKey,
    pub size: u64,
    pub hash: ContentHash,
    pub blocks: BlockHashes,
}

#[derive(Debug)]
pub enum Stored {
    /// Text kept in Postgres (`content_text`): UTF-8 without a NUL byte.
    Text(String),
    /// Any other content kept in Postgres (`content_bytes`).
    Bytes(Bytes),
    /// Content in object storage (`object_key`, `content_blocks`).
    Blob(StoredObject),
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

/// The content hash of content held whole in memory (inline content).
pub fn content_hash_of(bytes: &[u8]) -> ContentHash {
    let mut hasher = ContentHasher::new();
    hasher.update(bytes);
    hasher.finish().0
}

#[derive(Debug)]
pub struct Ingested {
    pub stored: Stored,
    pub hash: ContentHash,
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

/// What a request says its content must be. Each is checked only when sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExpectedContent {
    /// `Content-Digest`: the plain SHA-256 of the body (RFC 9530); a mismatch is
    /// `invalid_request`.
    pub digest: Option<Sha256>,
    /// `x-mindmount-content-hash`: the content hash of the stored content; a mismatch is
    /// `content_mismatch`.
    pub hash: Option<ContentHash>,
}

impl ExpectedContent {
    fn check(&self, hashes: &Hashes) -> AppResult<()> {
        if let (Some(expected), Some(actual)) = (self.digest, hashes.sha256)
            && expected != actual
        {
            return Err(AppError::invalid_request(
                "Content-Digest does not match the uploaded content",
            ));
        }
        match self.hash {
            Some(expected) if expected != hashes.hash => Err(AppError::content_mismatch()),
            _ => Ok(()),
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

/// The bytes a body has delivered so far: their count, against the file size limit, and their
/// hashes. The plain SHA-256 is computed only when the request sent a `Content-Digest`.
pub(crate) struct Progress {
    hasher: ContentHasher,
    sha256: Option<sha2::Sha256>,
    size: u64,
    max_file_bytes: u64,
}

/// What `Progress` computed over the whole body.
struct Hashes {
    hash: ContentHash,
    blocks: BlockHashes,
    sha256: Option<Sha256>,
}

impl Progress {
    pub(crate) fn new(max_file_bytes: u64, expected: &ExpectedContent) -> Self {
        Self {
            hasher: ContentHasher::new(),
            sha256: expected.digest.map(|_| sha2::Sha256::new()),
            size: 0,
            max_file_bytes,
        }
    }

    fn absorb(&mut self, chunk: &[u8]) -> AppResult<()> {
        self.size += chunk.len() as u64;
        if self.size > self.max_file_bytes {
            return Err(file_too_large(self.max_file_bytes));
        }
        self.hasher.update(chunk);
        if let Some(sha256) = &mut self.sha256 {
            sha256.update(chunk);
        }
        Ok(())
    }

    fn finish(self) -> Hashes {
        let (hash, blocks) = self.hasher.finish();
        Hashes {
            hash,
            blocks,
            sha256: self
                .sha256
                .map(|sha256| Sha256::from_bytes(sha256.finalize().into())),
        }
    }
}

const NUL: u8 = 0;

/// The `413` of content past `max_file_bytes`, whichever path found it.
pub(crate) fn file_too_large(max_file_bytes: u64) -> AppError {
    AppError::too_large(format!("file exceeds {max_file_bytes} bytes"))
}

/// A body that broke off mid-upload is the client's fault. A caller maps its client body
/// stream with this; a stream with another source yields that source's own `AppError`.
pub(crate) fn interrupted(error: impl Display) -> AppError {
    AppError::invalid_request(format!("upload interrupted: {error}"))
}

/// The first `inline_max` bytes of a body, held in memory while the rest is still unread.
pub(crate) enum InlineHead {
    /// The body ended within `inline_max`: it is kept in Postgres.
    Whole(Vec<u8>),
    /// The body goes on: `head`, then `overflow` (the chunk that crossed the limit), then
    /// the rest of the stream.
    Overflow { head: Vec<u8>, overflow: Bytes },
}

/// Holds the first `inline_max` bytes of `body`, then decides: the body ended within them
/// (inline content) or goes on (object storage). Every bytes-in path decides here, so the
/// inline decision has one owner. Each chunk is counted and hashed by `progress`.
pub(crate) async fn hold_inline_head<S>(
    body: &mut S,
    inline_max: usize,
    progress: &mut Progress,
) -> AppResult<InlineHead>
where
    S: Stream<Item = AppResult<Bytes>> + Unpin,
{
    let mut head: Vec<u8> = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        progress.absorb(&chunk)?;
        if head.len() + chunk.len() > inline_max {
            return Ok(InlineHead::Overflow {
                head,
                overflow: chunk,
            });
        }
        head.extend_from_slice(&chunk);
    }
    Ok(InlineHead::Whole(head))
}

/// A body `hold_inline_head` found whole, stored inline once `expected` matched.
pub(crate) fn ingested_inline(
    head: Vec<u8>,
    progress: Progress,
    expected: &ExpectedContent,
) -> AppResult<Ingested> {
    let size = progress.size;
    let hashes = progress.finish();
    expected.check(&hashes)?;
    Ok(Ingested {
        stored: Stored::inline(head),
        hash: hashes.hash,
        size,
        upload: None,
    })
}

/// Waits for one of the server's upload slots, which every write to object storage holds.
pub(crate) async fn upload_slot<'a>(
    upload_slots: &'a Semaphore,
    slot_wait: Duration,
) -> AppResult<SemaphorePermit<'a>> {
    tokio::time::timeout(slot_wait, upload_slots.acquire())
        .await
        .map_err(|_| AppError::unavailable("all upload slots are busy"))?
        .map_err(|_| AppError::unavailable("server shutting down"))
}

/// Buffers at most `inline_max` bytes (`hold_inline_head`). A body that ends within that is
/// stored in Postgres, whatever its content, as text or bytes by the upload rule
/// (`Stored::inline`). Otherwise the buffered prefix and the rest of the stream go to object
/// storage, hashed chunk by chunk, under a new key registered as a pending upload
/// (`register_upload`) before the first byte. The content hash and block hashes are always
/// computed; `expected` is checked once the body has ended. On an error while uploading,
/// including a mismatch, the multipart upload is aborted and the key queued. A failed
/// `finish`, a failed abort, or a cancelled request leaves the parts to the bucket's
/// abort-incomplete-uploads lifecycle rule (`migrate --s3-lifecycle`).
pub async fn ingest<S>(
    mut body: S,
    db: &Db,
    blobs: &dyn BlobStore,
    tenant: TenantId,
    limits: &IngestLimits,
    expected: ExpectedContent,
    upload_slots: &Semaphore,
) -> AppResult<Ingested>
where
    S: Stream<Item = AppResult<Bytes>> + Unpin,
{
    let mut progress = Progress::new(limits.max_file_bytes, &expected);
    let (head, overflow) =
        match hold_inline_head(&mut body, limits.inline_max, &mut progress).await? {
            InlineHead::Whole(head) => return ingested_inline(head, progress, &expected),
            InlineHead::Overflow { head, overflow } => (head, overflow),
        };

    let _permit = upload_slot(upload_slots, limits.slot_wait).await?;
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
    let size = progress.size;
    let hashes = progress.finish();
    if let Err(error) = pumped.and_then(|()| expected.check(&hashes)) {
        if let Err(abort) = upload.abort().await {
            tracing::warn!(error = %error_chain(&abort), "multipart abort failed; the bucket's abort-incomplete-uploads rule will reap it");
        }
        return Err(error);
    }
    upload.finish().await?;
    Ok(Ingested {
        stored: Stored::Blob(StoredObject {
            key,
            size,
            hash: hashes.hash,
            blocks: hashes.blocks,
        }),
        hash: hashes.hash,
        size,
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
        let part_len = part.len() as u64;
        upload.write(part).await?;
        telemetry::record_object_bytes(ObjectWrite::Uploaded, part_len);
    }
    Ok(())
}

async fn pump<S>(
    upload: &mut dyn BlobUpload,
    part_bytes: usize,
    head: Bytes,
    overflow: Bytes,
    body: &mut S,
    progress: &mut Progress,
) -> AppResult<()>
where
    S: Stream<Item = AppResult<Bytes>> + Unpin,
{
    write_in_parts(upload, part_bytes, head).await?;
    write_in_parts(upload, part_bytes, overflow).await?;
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
