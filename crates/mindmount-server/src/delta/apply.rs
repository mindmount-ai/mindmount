//! Applying a delta to its base. A chunked base is built block by block
//! (`chunks::build`), keeping the base's chunks the delta leaves in place. An inline base is
//! small: the result is produced in order as one byte stream (literals from the body, copies
//! sliced from the base's bytes) and stored by `ingest`, which owns the inline decision, the
//! chunks and their pending uploads, the hashes and the size limit.

use std::collections::VecDeque;
use std::ops::Range;

use bytes::Bytes;
use futures::StreamExt;
use futures::stream::{self, BoxStream};
use mindmount_proto::delta::{DeltaDecoder, DeltaError, DeltaEvent};
use sha2::Digest;

use crate::app::AppState;
use crate::chunks::build::build_from_delta;
use crate::chunks::manifest::Manifest;
use crate::error::{AppError, AppResult};
use crate::ingest::{ExpectedContent, IngestLimits, Ingested, file_too_large, ingest};
use crate::store::ids::{Sha256, TenantId};
use crate::store::node::NodeRow;

/// Most COPY commands one delta may hold. Each COPY that does not continue the one before
/// costs the server one ranged read of a chunked base, so an unbounded count lets a ~12 MB
/// delta of 3-byte COPYs force millions of S3 reads. A legitimate edit gives about two COPYs
/// per changed region, so this allows tens of thousands of regions.
const MAX_DELTA_COPIES: u64 = 65_536;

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
    Chunks(Manifest),
}

impl BaseContent {
    /// The base's length, which every `COPY` must stay within.
    pub fn size(&self) -> u64 {
        match &self.stored {
            BaseStored::Inline(bytes) => bytes.len() as u64,
            BaseStored::Chunks(manifest) => manifest.size,
        }
    }
}

/// Builds the content the delta `body` makes of `base` and stores it under the same rules as
/// a `PUT` of that content: inline within `limits.inline_max`, else chunks, the new ones
/// registered as pending uploads. A chunked base keeps every chunk the delta copies whole at
/// its own position (`build_from_delta`). The base's manifest was read with its version and
/// no lock: the write transaction refuses (`412`) if the version moved, and an unchanged
/// version means the locked row still holds the ids it read. `expected.digest` is checked
/// over the delta body (`Content-Digest` describes the bytes sent), `expected.hash` over the
/// result. A result over `max_file_bytes` is refused at the command header that would take
/// it there. Holds no lock and no transaction.
pub async fn apply_delta(
    state: &AppState,
    tenant: TenantId,
    base: &BaseContent,
    body: BoxStream<'static, AppResult<Bytes>>,
    limits: &IngestLimits,
    expected: ExpectedContent,
) -> AppResult<Ingested> {
    let reader = DeltaReader::new(body, expected.digest, limits.max_file_bytes, base.size());
    match &base.stored {
        BaseStored::Chunks(manifest) => {
            build_from_delta(state, tenant, manifest, reader, limits, expected).await
        }
        BaseStored::Inline(bytes) => {
            stream_copy(state, tenant, reader, bytes.clone(), limits, expected).await
        }
    }
}

/// The stream-copy path of an inline base: the result as one byte stream, stored by
/// `ingest`.
async fn stream_copy(
    state: &AppState,
    tenant: TenantId,
    reader: DeltaReader,
    base: Bytes,
    limits: &IngestLimits,
    expected: ExpectedContent,
) -> AppResult<Ingested> {
    let applier = StreamApplier { reader, base };
    let result = stream::try_unfold(applier, |mut applier| async move {
        Ok(applier.next_piece().await?.map(|piece| (piece, applier)))
    });
    let result_hash = ExpectedContent {
        digest: None,
        hash: expected.hash,
    };
    ingest(
        Box::pin(result),
        &state.db,
        &state.blobs,
        tenant,
        limits,
        result_hash,
        &state.upload_slots,
    )
    .await
}

fn delta_error(error: DeltaError, max_file_bytes: u64) -> AppError {
    match error {
        DeltaError::TooLarge => file_too_large(max_file_bytes),
        malformed => AppError::invalid_request(format!("malformed delta: {malformed}")),
    }
}

/// A stretch of the result as the delta gives it: adjacent copies already joined.
pub enum Span {
    Copy(Range<u64>),
    Literal(Bytes),
}

/// Reads and decodes the delta body, checks its digest once it ends, and yields the result's
/// spans in order. Adjacent copies are joined, so a run of copies is one span.
pub struct DeltaReader {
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
    copies: u64,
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
            copies: 0,
        }
    }

    /// The next span of the result, or `None` once the delta has ended and been checked.
    pub async fn next_span(&mut self) -> AppResult<Option<Span>> {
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
        self.copies += 1;
        if self.copies > MAX_DELTA_COPIES {
            return Err(AppError::invalid_request(format!(
                "a delta may hold at most {MAX_DELTA_COPIES} COPY commands"
            )));
        }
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

/// Produces the result's bytes in order for the stream-copy path: each copy span is a slice
/// of the inline base.
struct StreamApplier {
    reader: DeltaReader,
    base: Bytes,
}

impl StreamApplier {
    /// The next piece of the result, or `None` once the delta has ended and been checked.
    async fn next_piece(&mut self) -> AppResult<Option<Bytes>> {
        match self.reader.next_span().await? {
            Some(Span::Copy(range)) => slice(&self.base, range).map(Some),
            Some(Span::Literal(bytes)) => Ok(Some(bytes)),
            None => Ok(None),
        }
    }
}

/// The bytes of `range`, which the delta reader checked lies within `base`.
fn slice(base: &Bytes, range: Range<u64>) -> AppResult<Bytes> {
    usize::try_from(range.start)
        .and_then(|start| Ok(start..usize::try_from(range.end)?))
        .map(|range| base.slice(range))
        .map_err(|_| AppError::internal("an inline base range does not fit usize"))
}

#[cfg(test)]
mod tests {
    use mindmount_proto::delta::{DELTA_MAGIC, END, put_copy_command};

    use super::*;

    /// A delta of `copies` one-byte COPYs, each leaving a gap so none joins the one before.
    fn delta_of_copies(copies: u64) -> Bytes {
        let mut delta = DELTA_MAGIC.to_vec();
        for index in 0..copies {
            put_copy_command(&mut delta, index * 2, 1);
        }
        delta.push(END);
        Bytes::from(delta)
    }

    async fn read_all(copies: u64) -> AppResult<u64> {
        let body = stream::once(async move { Ok(delta_of_copies(copies)) }).boxed();
        let mut reader = DeltaReader::new(body, None, u64::MAX, copies * 2);
        let mut spans = 0;
        while reader.next_span().await?.is_some() {
            spans += 1;
        }
        Ok(spans)
    }

    #[tokio::test]
    async fn a_delta_at_the_copy_limit_is_read() {
        assert_eq!(read_all(MAX_DELTA_COPIES).await.unwrap(), MAX_DELTA_COPIES);
    }

    #[tokio::test]
    async fn a_delta_over_the_copy_limit_is_refused() {
        let error = read_all(MAX_DELTA_COPIES + 1).await.unwrap_err();
        assert!(error.to_string().contains("COPY commands"), "{error}");
    }
}
