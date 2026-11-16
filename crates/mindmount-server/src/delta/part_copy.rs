//! The part-copy path (large-file writes spec, "Part-copy path"): the result of a delta on a
//! large base object is one multipart upload whose parts are ranges of the base copied inside
//! object storage, and upload parts of the literals plus the base bytes too short to copy.
//! The result's first bytes go through `hold_inline_head`, so a result within the tenant's
//! inline limit is stored inline, as `ingest` stores a body.

use std::collections::VecDeque;
use std::ops::Range;
use std::pin::pin;

use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use futures::stream::{self, BoxStream};
use mindmount_proto::content_hash::{BlockHashes, ContentHash};

use super::apply::{BaseSource, DeltaReader, Span, base_read_error};
use super::plan::{PartPlanner, Piece, PlannedPart, Segment};
use super::rehash::Rehasher;
use crate::app::AppState;
use crate::blobs::{BlobError, BlobKey, ByteRange, ComposedUpload, S3_MAX_PARTS};
use crate::error::{AppError, AppResult, error_chain};
use crate::ingest::{
    ExpectedContent, IngestLimits, Ingested, InlineHead, Progress, Stored, StoredObject,
    hold_inline_head, ingested_inline, upload_slot,
};
use crate::store::ids::TenantId;
use crate::store::object_queue::register_upload;
use crate::telemetry::{self, ObjectWrite};

/// Builds the delta's result on `object` with part copies. The pending upload is registered
/// before the first part; the result's content hash is checked against `hash` before the
/// upload completes, and a mismatch aborts it (no object is created) and queues the key.
pub(super) async fn compose(
    state: &AppState,
    tenant: TenantId,
    object: &StoredObject,
    mut reader: DeltaReader,
    base: BaseSource,
    limits: &IngestLimits,
    hash: Option<ContentHash>,
) -> AppResult<Ingested> {
    let expected = ExpectedContent { digest: None, hash };
    let mut progress = Progress::new(limits.max_file_bytes, &expected);
    let mut head = HeadSource {
        reader: &mut reader,
        base: &base,
        wanted: limits.inline_max as u64 + 1,
        given: 0,
        leftover: None,
        reading: None,
    };
    let held = {
        let mut chunks = pin!(stream::unfold(&mut head, |head| async move {
            head.next_chunk()
                .await
                .transpose()
                .map(|chunk| (chunk, head))
        }));
        hold_inline_head(&mut chunks, limits.inline_max, &mut progress).await?
    };
    let leftover = head.leftover.take();
    let (head_bytes, overflow) = match held {
        InlineHead::Whole(whole) => return ingested_inline(whole, progress, &expected),
        InlineHead::Overflow { head, overflow } => (head, overflow),
    };

    let _permit = upload_slot(&state.upload_slots, limits.slot_wait).await?;
    let key = BlobKey::for_new_blob(&limits.key_prefix, tenant);
    let pending = register_upload(&state.db, tenant, &key).await?;
    let mut upload = state.blobs.compose_upload(&key).await?;
    let composer = Composer {
        upload: upload.as_mut(),
        planner: PartPlanner::new(limits.part_bytes as u64),
        literals: VecDeque::new(),
        rehash: Rehasher::new(base.clone(), object),
        base,
        source: object.key.clone(),
        parts: 0,
        size: 0,
    };
    let built = composer
        .run(Bytes::from(head_bytes), overflow, leftover, &mut reader)
        .await;
    let checked = built.and_then(|(size, hash, blocks)| match expected.hash {
        Some(wanted) if wanted != hash => Err(AppError::content_mismatch()),
        _ => Ok((size, hash, blocks)),
    });
    let (size, hash, blocks) = match checked {
        Ok(built) => built,
        Err(error) => {
            if let Err(abort) = upload.abort().await {
                tracing::warn!(error = %error_chain(&abort), "multipart abort failed; the bucket's abort-incomplete-uploads rule will reap it");
            }
            return Err(error);
        }
    };
    upload.complete().await.map_err(base_read_error)?;
    Ok(Ingested {
        stored: Stored::Blob(StoredObject {
            key,
            size,
            hash,
            blocks,
        }),
        hash,
        size,
        upload: Some(pending),
    })
}

/// The result's first bytes, for `hold_inline_head`: spans in order, a copy read only as far
/// as the inline limit needs (`wanted` bytes in all), the rest of it kept as `leftover`.
struct HeadSource<'a> {
    reader: &'a mut DeltaReader,
    base: &'a BaseSource,
    wanted: u64,
    given: u64,
    leftover: Option<Range<u64>>,
    reading: Option<BoxStream<'static, AppResult<Bytes>>>,
}

impl HeadSource<'_> {
    /// `hold_inline_head` stops at the chunk that passes the limit. A copy is read only up to
    /// `wanted`, so that chunk is its last and nothing read is left behind.
    async fn next_chunk(&mut self) -> AppResult<Option<Bytes>> {
        loop {
            if let Some(reading) = &mut self.reading {
                match reading.next().await {
                    Some(chunk) => return Ok(Some(self.give(chunk?))),
                    None => self.reading = None,
                }
            }
            let span = match self.leftover.take() {
                Some(range) => Some(Span::Copy(range)),
                None => self.reader.next_span().await?,
            };
            match span {
                None => return Ok(None),
                Some(Span::Literal(bytes)) => return Ok(Some(self.give(bytes))),
                Some(Span::Copy(range)) => {
                    let take =
                        (range.end - range.start).min(self.wanted.saturating_sub(self.given));
                    let split = range.start + take;
                    if split < range.end {
                        self.leftover = Some(split..range.end);
                    }
                    self.reading = Some(self.base.read(range.start..split));
                }
            }
        }
    }

    fn give(&mut self, chunk: Bytes) -> Bytes {
        self.given += chunk.len() as u64;
        chunk
    }
}

/// Plans the parts as the delta is read, sends each as soon as it is planned, and hashes the
/// result in output order.
struct Composer<'a> {
    upload: &'a mut dyn ComposedUpload,
    planner: PartPlanner,
    /// Literal bytes planned into upload parts and not sent yet, in output order.
    literals: VecDeque<Bytes>,
    rehash: Rehasher,
    base: BaseSource,
    source: BlobKey,
    parts: u16,
    size: u64,
}

impl Composer<'_> {
    /// Sends every part; answers the result's size, content hash and block hashes.
    async fn run(
        mut self,
        head: Bytes,
        overflow: Bytes,
        leftover: Option<Range<u64>>,
        reader: &mut DeltaReader,
    ) -> AppResult<(u64, ContentHash, BlockHashes)> {
        for bytes in [head, overflow] {
            self.literal(bytes).await?;
        }
        if let Some(range) = leftover {
            self.copy(range).await?;
        }
        while let Some(span) = reader.next_span().await? {
            match span {
                Span::Copy(range) => self.copy(range).await?,
                Span::Literal(bytes) => self.literal(bytes).await?,
            }
        }
        let planner = std::mem::replace(&mut self.planner, PartPlanner::new(0));
        for part in planner.finish() {
            self.send(part).await?;
        }
        let (hash, blocks) = self.rehash.finish().await?;
        Ok((self.size, hash, blocks))
    }

    async fn literal(&mut self, bytes: Bytes) -> AppResult<()> {
        let len = bytes.len() as u64;
        self.literals.push_back(bytes);
        self.plan(Segment::Literal(len)).await
    }

    async fn copy(&mut self, range: Range<u64>) -> AppResult<()> {
        self.plan(Segment::Copy {
            offset: range.start,
            len: range.end - range.start,
        })
        .await
    }

    async fn plan(&mut self, segment: Segment) -> AppResult<()> {
        self.size += segment.len();
        for part in self.planner.push(segment) {
            self.send(part).await?;
        }
        Ok(())
    }

    async fn send(&mut self, part: PlannedPart) -> AppResult<()> {
        let number = u64::from(self.parts) + 1;
        if number > S3_MAX_PARTS {
            return Err(AppError::internal(format!(
                "a part-copy plan passed S3's {S3_MAX_PARTS} parts"
            )));
        }
        self.parts = u16::try_from(number)
            .map_err(|_| AppError::internal("a part number does not fit u16"))?;
        let len = part.len();
        match part {
            PlannedPart::Copy { offset, len } => {
                let range = ByteRange {
                    start: offset,
                    end_exclusive: offset + len,
                };
                send_copy_part(self.upload, self.parts, &self.source, range)
                    .await
                    .map_err(base_read_error)?;
                self.rehash.copy(offset, len).await
            }
            PlannedPart::Upload(pieces) => {
                let mut bytes = BytesMut::with_capacity(usize::try_from(len).unwrap_or(0));
                for piece in pieces {
                    for chunk in self.piece_bytes(piece).await? {
                        self.rehash.bytes(&chunk).await?;
                        bytes.extend_from_slice(&chunk);
                    }
                }
                send_upload_part(self.upload, self.parts, bytes.freeze())
                    .await
                    .map_err(base_read_error)
            }
        }
    }

    /// The bytes of one piece of an upload part: the next literal bytes, or a base range read
    /// now (the only read of those base bytes in this save).
    async fn piece_bytes(&mut self, piece: Piece) -> AppResult<Vec<Bytes>> {
        match piece {
            Piece::Literal { len } => self.take_literal(len),
            Piece::Base { offset, len } => {
                let mut chunks = self.base.read(offset..offset + len);
                let mut read = Vec::new();
                while let Some(chunk) = chunks.next().await {
                    read.push(chunk?);
                }
                Ok(read)
            }
        }
    }

    fn take_literal(&mut self, mut len: u64) -> AppResult<Vec<Bytes>> {
        let mut taken = Vec::new();
        while len > 0 {
            let front = self
                .literals
                .front_mut()
                .ok_or_else(|| AppError::internal("a planned literal has no bytes"))?;
            let take = usize::try_from(len).unwrap_or(usize::MAX).min(front.len());
            taken.push(front.split_to(take));
            if front.is_empty() {
                self.literals.pop_front();
            }
            len -= take as u64;
        }
        Ok(taken)
    }
}

async fn send_upload_part(
    upload: &mut dyn ComposedUpload,
    number: u16,
    bytes: Bytes,
) -> Result<(), BlobError> {
    let len = bytes.len() as u64;
    upload.upload_part(number, bytes).await?;
    telemetry::record_object_bytes(ObjectWrite::Uploaded, len);
    Ok(())
}

async fn send_copy_part(
    upload: &mut dyn ComposedUpload,
    number: u16,
    source: &BlobKey,
    range: ByteRange,
) -> Result<(), BlobError> {
    upload.copy_part(number, source, range).await?;
    telemetry::record_object_bytes(ObjectWrite::Copied, range.end_exclusive - range.start);
    Ok(())
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use metrics_exporter_prometheus::PrometheusBuilder;

    use super::*;

    const MIB: u64 = 1024 * 1024;

    /// Takes every part and keeps nothing.
    struct Discarding;

    #[async_trait]
    impl ComposedUpload for Discarding {
        async fn upload_part(&mut self, _: u16, _: Bytes) -> Result<(), BlobError> {
            Ok(())
        }
        async fn copy_part(&mut self, _: u16, _: &BlobKey, _: ByteRange) -> Result<(), BlobError> {
            Ok(())
        }
        async fn complete(self: Box<Self>) -> Result<(), BlobError> {
            Ok(())
        }
        async fn abort(self: Box<Self>) -> Result<(), BlobError> {
            Ok(())
        }
    }

    fn series(rendered: &str, how: &str) -> u64 {
        let name = format!("mindmount_object_bytes_written_total{{how=\"{how}\"}}");
        rendered
            .lines()
            .find_map(|line| line.strip_prefix(&name))
            .map_or(0, |value| value.trim().parse().unwrap())
    }

    /// A literal and a long copy after it: the copy's front tops the literal up to a 5 MiB
    /// upload part and the rest is one copy part, counted exactly by kind.
    #[test]
    fn a_planned_composition_counts_uploaded_and_copied_bytes() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let source = BlobKey::from_stored("base".into());
        metrics::with_local_recorder(&recorder, || {
            runtime.block_on(async {
                let mut planner = PartPlanner::new(8 * MIB);
                let mut parts = planner.push(Segment::Literal(MIB));
                parts.extend(planner.push(Segment::Copy {
                    offset: 0,
                    len: 20 * MIB,
                }));
                parts.extend(planner.finish());
                let mut upload = Discarding;
                for (number, part) in (1..).zip(parts) {
                    match part {
                        PlannedPart::Copy { offset, len } => {
                            let range = ByteRange {
                                start: offset,
                                end_exclusive: offset + len,
                            };
                            send_copy_part(&mut upload, number, &source, range).await
                        }
                        upload_part @ PlannedPart::Upload(_) => {
                            let len = upload_part.len();
                            let bytes = Bytes::from(vec![0; usize::try_from(len).unwrap()]);
                            send_upload_part(&mut upload, number, bytes).await
                        }
                    }
                    .unwrap();
                }
            });
        });
        let rendered = handle.render();
        assert_eq!(series(&rendered, "uploaded"), 5 * MIB, "{rendered}");
        assert_eq!(series(&rendered, "copied"), 16 * MIB, "{rendered}");
    }
}
