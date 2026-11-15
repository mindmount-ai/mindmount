//! Applying a delta to its base. The path is chosen by the base: an object of at least
//! `PART_COPY_MIN_BASE_BYTES` is built with part copies (`part_copy`); any other base takes
//! the stream-copy path here, where the result is produced in order as one byte stream
//! (literals from the body, copies read from the base) and stored by `ingest`, which owns the
//! inline decision, the pending upload, the parts, the hashes and the size limit.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;

use bytes::Bytes;
use futures::stream::{self, BoxStream};
use futures::{StreamExt, TryStreamExt};
use mindmount_proto::delta::{DeltaDecoder, DeltaError, DeltaEvent};
use sha2::Digest;

use super::part_copy;
use crate::app::AppState;
use crate::blobs::{BlobError, BlobKey, BlobStore, ByteRange};
use crate::error::{AppError, AppResult};
use crate::ingest::{
    ExpectedContent, IngestLimits, Ingested, StoredObject, file_too_large, ingest,
};
use crate::store::ids::{Sha256, TenantId};
use crate::store::node::NodeRow;

/// A base object at least this large is built with part copies; below it, reading the base
/// and uploading the result costs little more than the copies would.
pub const PART_COPY_MIN_BASE_BYTES: u64 = 16 * 1024 * 1024;

/// The version a delta applies to: the file's row as it was read, and its content.
#[derive(Debug, Clone)]
pub struct BaseContent {
    pub node: NodeRow,
    pub stored: BaseStored,
}

/// Where the base's bytes are. Text and binary inline content are alike here: a delta copies
/// bytes.
#[derive(Debug, Clone)]
pub enum BaseStored {
    Inline(Bytes),
    Object(StoredObject),
}

impl BaseContent {
    /// The base's length, which every `COPY` must stay within.
    pub fn size(&self) -> u64 {
        match &self.stored {
            BaseStored::Inline(bytes) => bytes.len() as u64,
            BaseStored::Object(object) => object.size,
        }
    }
}

/// Builds the content the delta `body` makes of `base` and stores it under the same rules as
/// a `PUT` of that content: inline within `limits.inline_max`, else a new object registered as
/// a pending upload. `expected.digest` is checked over the delta body (`Content-Digest`
/// describes the bytes sent), `expected.hash` over the result. A result over `max_file_bytes`
/// is refused at the command header that would take it there. Holds no lock and no
/// transaction.
pub async fn apply_delta(
    state: &AppState,
    tenant: TenantId,
    base: &BaseContent,
    body: BoxStream<'static, AppResult<Bytes>>,
    limits: &IngestLimits,
    expected: ExpectedContent,
) -> AppResult<Ingested> {
    let reader = DeltaReader::new(body, expected.digest, limits.max_file_bytes, base.size());
    let source = BaseSource::new(state.blobs.clone(), &base.stored);
    match &base.stored {
        BaseStored::Object(object) if object.size >= PART_COPY_MIN_BASE_BYTES => {
            part_copy::compose(state, tenant, object, reader, source, limits, expected.hash).await
        }
        _ => stream_copy(state, tenant, reader, source, limits, expected.hash).await,
    }
}

/// The stream-copy path: the result as one byte stream, stored by `ingest`.
async fn stream_copy(
    state: &AppState,
    tenant: TenantId,
    reader: DeltaReader,
    base: BaseSource,
    limits: &IngestLimits,
    hash: Option<mindmount_proto::content_hash::ContentHash>,
) -> AppResult<Ingested> {
    let applier = StreamApplier {
        reader,
        base,
        reading: None,
    };
    let result = stream::try_unfold(applier, |mut applier| async move {
        Ok(applier.next_piece().await?.map(|piece| (piece, applier)))
    });
    let result_hash = ExpectedContent { digest: None, hash };
    ingest(
        Box::pin(result),
        &state.db,
        state.blobs.as_ref(),
        tenant,
        limits,
        result_hash,
        &state.upload_slots,
    )
    .await
}

/// The base as the applier reads it.
#[derive(Clone)]
pub(super) enum BaseSource {
    Inline(Bytes),
    Object {
        blobs: Arc<dyn BlobStore>,
        key: BlobKey,
    },
}

impl BaseSource {
    pub(super) fn new(blobs: Arc<dyn BlobStore>, stored: &BaseStored) -> Self {
        match stored {
            BaseStored::Inline(bytes) => Self::Inline(bytes.clone()),
            BaseStored::Object(object) => Self::Object {
                blobs,
                key: object.key.clone(),
            },
        }
    }

    /// The bytes of `range`, which lies within the base.
    pub(super) fn read(&self, range: Range<u64>) -> BoxStream<'static, AppResult<Bytes>> {
        match self {
            Self::Inline(bytes) => {
                let slice = usize::try_from(range.start)
                    .and_then(|start| Ok(start..usize::try_from(range.end)?))
                    .map(|range| bytes.slice(range))
                    .map_err(|_| AppError::internal("an inline base range does not fit usize"));
                stream::once(async move { slice }).boxed()
            }
            Self::Object { blobs, key } => {
                let (blobs, key) = (blobs.clone(), key.clone());
                let range = ByteRange {
                    start: range.start,
                    end_exclusive: range.end,
                };
                stream::once(async move {
                    match blobs.get(&key, Some(range)).await {
                        Ok(object) => object.map_err(base_read_error).boxed(),
                        Err(error) => {
                            stream::once(async move { Err(base_read_error(error)) }).boxed()
                        }
                    }
                })
                .flatten()
                .boxed()
            }
        }
    }
}

/// A base object that is gone (`NoSuchKey`) was replaced and its delete grace has passed: the
/// delta's base is no longer the file's version, which is `412`, not a server error.
pub(super) fn base_read_error(error: BlobError) -> AppError {
    match error {
        BlobError::NotFound => AppError::changed_since_read(),
        other => other.into(),
    }
}

fn delta_error(error: DeltaError, max_file_bytes: u64) -> AppError {
    match error {
        DeltaError::TooLarge => file_too_large(max_file_bytes),
        malformed => AppError::invalid_request(format!("malformed delta: {malformed}")),
    }
}

/// A stretch of the result as the delta gives it: adjacent copies already joined.
pub(super) enum Span {
    Copy(Range<u64>),
    Literal(Bytes),
}

/// Reads and decodes the delta body, checks its digest once it ends, and yields the result's
/// spans in order. Adjacent copies are joined, so a run of copies is one span.
pub(super) struct DeltaReader {
    body: BoxStream<'static, AppResult<Bytes>>,
    /// The `Content-Digest` sent, and the SHA-256 of the body so far.
    digest: Option<(Sha256, sha2::Sha256)>,
    decoder: DeltaDecoder,
    max_file_bytes: u64,
    body_ended: bool,
    events: VecDeque<DeltaEvent>,
    /// A copy not given out yet, which the next copy may extend.
    joined: Option<Range<u64>>,
    base_size: u64,
}

impl DeltaReader {
    fn new(
        body: BoxStream<'static, AppResult<Bytes>>,
        digest: Option<Sha256>,
        max_file_bytes: u64,
        base_size: u64,
    ) -> Self {
        Self {
            body,
            digest: digest.map(|digest| (digest, sha2::Sha256::new())),
            decoder: DeltaDecoder::with_result_limit(max_file_bytes),
            max_file_bytes,
            body_ended: false,
            events: VecDeque::new(),
            joined: None,
            base_size,
        }
    }

    /// The next span of the result, or `None` once the delta has ended and been checked.
    pub(super) async fn next_span(&mut self) -> AppResult<Option<Span>> {
        loop {
            let Some(event) = self.next_event().await? else {
                return Ok(self.joined.take().map(Span::Copy));
            };
            match event {
                DeltaEvent::Copy { offset, len } => {
                    if let Some(previous) = self.copy(offset, len)? {
                        return Ok(Some(Span::Copy(previous)));
                    }
                }
                DeltaEvent::Literal(bytes) => {
                    let Some(range) = self.joined.take() else {
                        return Ok(Some(Span::Literal(bytes)));
                    };
                    self.events.push_front(DeltaEvent::Literal(bytes));
                    return Ok(Some(Span::Copy(range)));
                }
                DeltaEvent::End => {}
            }
        }
    }

    /// Joins the copy to the one before when it continues it; otherwise keeps this one and
    /// gives out the one before.
    fn copy(&mut self, offset: u64, len: u64) -> AppResult<Option<Range<u64>>> {
        let end = offset
            .checked_add(len)
            .filter(|end| *end <= self.base_size)
            .ok_or_else(|| {
                AppError::invalid_request(format!(
                    "a delta COPY runs past the end of the {}-byte base",
                    self.base_size
                ))
            })?;
        match &mut self.joined {
            Some(joined) if joined.end == offset => {
                joined.end = end;
                Ok(None)
            }
            _ => Ok(self.joined.replace(offset..end)),
        }
    }

    /// The next decoded event, reading the body as needed; `None` once the body has ended,
    /// its digest matched and the delta reached END.
    async fn next_event(&mut self) -> AppResult<Option<DeltaEvent>> {
        loop {
            if let Some(event) = self.events.pop_front() {
                return Ok(Some(event));
            }
            if self.body_ended {
                return Ok(None);
            }
            let Some(chunk) = self.body.next().await else {
                self.body_ended = true;
                self.check_digest()?;
                self.decoder
                    .finish()
                    .map_err(|error| delta_error(error, self.max_file_bytes))?;
                continue;
            };
            let chunk = chunk?;
            if let Some((_, hasher)) = &mut self.digest {
                hasher.update(&chunk);
            }
            let events = self
                .decoder
                .feed(chunk)
                .map_err(|error| delta_error(error, self.max_file_bytes))?;
            self.events.extend(events);
        }
    }

    fn check_digest(&mut self) -> AppResult<()> {
        let Some((expected, hasher)) = self.digest.take() else {
            return Ok(());
        };
        if Sha256::from_bytes(hasher.finalize().into()) != expected {
            return Err(AppError::invalid_request(
                "Content-Digest does not match the request body",
            ));
        }
        Ok(())
    }
}

/// Produces the result's bytes in order for the stream-copy path: each copy span is one
/// ranged read of the base.
struct StreamApplier {
    reader: DeltaReader,
    base: BaseSource,
    /// The base range being read.
    reading: Option<BoxStream<'static, AppResult<Bytes>>>,
}

impl StreamApplier {
    /// The next piece of the result, or `None` once the delta has ended and been checked.
    async fn next_piece(&mut self) -> AppResult<Option<Bytes>> {
        loop {
            if let Some(reading) = &mut self.reading {
                match reading.next().await {
                    Some(piece) => return piece.map(Some),
                    None => self.reading = None,
                }
            }
            match self.reader.next_span().await? {
                Some(Span::Copy(range)) => self.reading = Some(self.base.read(range)),
                Some(Span::Literal(bytes)) => return Ok(Some(bytes)),
                None => return Ok(None),
            }
        }
    }
}
