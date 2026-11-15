//! The part planner of the part-copy path: cuts a delta's result, in output order, into the
//! parts of one multipart upload (large-file writes spec, "Part-copy path"). It works on
//! lengths only; the caller holds the literal bytes and reads the base.

use crate::blobs::{S3_MAX_COPY_PART_BYTES, S3_MIN_PART_BYTES};

/// A stretch of the result, as the delta makes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Segment {
    /// Bytes of the base at `offset`.
    Copy { offset: u64, len: u64 },
    /// Literal bytes from the delta body, `len` of them.
    Literal(u64),
}

impl Segment {
    pub fn len(&self) -> u64 {
        match *self {
            Self::Copy { len, .. } | Self::Literal(len) => len,
        }
    }
}

/// One part of the multipart upload, in part order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlannedPart {
    /// A range of the base, copied inside object storage.
    Copy { offset: u64, len: u64 },
    /// Bytes the server sends: literals and base bytes it reads.
    Upload(Vec<Piece>),
}

impl PlannedPart {
    pub fn len(&self) -> u64 {
        match self {
            Self::Copy { len, .. } => *len,
            Self::Upload(pieces) => pieces.iter().map(Piece::len).sum(),
        }
    }
}

/// A stretch of an upload part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Piece {
    /// Base bytes the server reads.
    Base { offset: u64, len: u64 },
    /// The next `len` literal bytes, in output order.
    Literal { len: u64 },
}

impl Piece {
    pub fn len(&self) -> u64 {
        match *self {
            Self::Base { len, .. } | Self::Literal { len } => len,
        }
    }

    /// The first `len` bytes of the piece, and the rest.
    fn split(self, len: u64) -> (Self, Self) {
        match self {
            Self::Base { offset, len: all } => (
                Self::Base { offset, len },
                Self::Base {
                    offset: offset + len,
                    len: all - len,
                },
            ),
            Self::Literal { len: all } => (Self::Literal { len }, Self::Literal { len: all - len }),
        }
    }

    /// The piece that is `self` followed by `next`, when the two are one stretch.
    fn joined(self, next: Self) -> Option<Self> {
        match (self, next) {
            (Self::Literal { len }, Self::Literal { len: more }) => {
                Some(Self::Literal { len: len + more })
            }
            (
                Self::Base { offset, len },
                Self::Base {
                    offset: at,
                    len: more,
                },
            ) if offset + len == at => Some(Self::Base {
                offset,
                len: len + more,
            }),
            _ => None,
        }
    }
}

/// Every part but the last is at least `S3_MIN_PART_BYTES`, so a result of at most
/// `MAX_FILE_BYTES_CEILING` never needs more than S3's 10,000 parts. An upload part is cut at
/// `part_bytes`, so the bytes held for one stay bounded. A copy span becomes a copy part only
/// when at least `S3_MIN_PART_BYTES` of it is left after the bytes that bring the pending
/// upload part to `S3_MIN_PART_BYTES` are taken from its front; a shorter span is read into
/// the upload part. Copy parts are cut only at S3's own copy-part limit.
pub struct PartPlanner {
    part_bytes: u64,
    pending: Vec<Piece>,
    pending_len: u64,
}

impl PartPlanner {
    /// `part_bytes` below S3's minimum part size is raised to it: an upload part followed by
    /// another part may not be shorter.
    pub fn new(part_bytes: u64) -> Self {
        Self {
            part_bytes: part_bytes.max(S3_MIN_PART_BYTES),
            pending: Vec::new(),
            pending_len: 0,
        }
    }

    /// The parts `segment` completes. Parts are returned in order and never revised.
    pub fn push(&mut self, segment: Segment) -> Vec<PlannedPart> {
        let mut parts = Vec::new();
        match segment {
            Segment::Literal(0) | Segment::Copy { len: 0, .. } => {}
            Segment::Literal(len) => self.fill(Piece::Literal { len }, &mut parts),
            Segment::Copy { offset, len } => {
                let topping = match self.pending_len {
                    0 => 0,
                    pending => S3_MIN_PART_BYTES.saturating_sub(pending),
                };
                if len < topping + S3_MIN_PART_BYTES {
                    self.fill(Piece::Base { offset, len }, &mut parts);
                    return parts;
                }
                if topping > 0 {
                    let topping = Piece::Base {
                        offset,
                        len: topping,
                    };
                    self.fill(topping, &mut parts);
                }
                self.flush(&mut parts);
                copy_parts(offset + topping, len - topping, &mut parts);
            }
        }
        parts
    }

    /// The last part, if bytes are pending.
    pub fn finish(mut self) -> Vec<PlannedPart> {
        let mut parts = Vec::new();
        self.flush(&mut parts);
        parts
    }

    /// Adds `piece` to the pending upload part, sending the part each time it reaches
    /// `part_bytes`.
    fn fill(&mut self, mut piece: Piece, parts: &mut Vec<PlannedPart>) {
        while piece.len() > 0 {
            let room = self.part_bytes - self.pending_len;
            let (now, later) = piece.split(piece.len().min(room));
            self.pending_len += now.len();
            match self.pending.last_mut().and_then(|last| last.joined(now)) {
                Some(joined) => *self.pending.last_mut().expect("joined to a last piece") = joined,
                None => self.pending.push(now),
            }
            if self.pending_len == self.part_bytes {
                self.flush(parts);
            }
            piece = later;
        }
    }

    fn flush(&mut self, parts: &mut Vec<PlannedPart>) {
        if self.pending.is_empty() {
            return;
        }
        parts.push(PlannedPart::Upload(std::mem::take(&mut self.pending)));
        self.pending_len = 0;
    }
}

/// A copy span of at least `S3_MIN_PART_BYTES` as copy parts within S3's copy-part limit, cut
/// into equal shares so that none is short.
fn copy_parts(offset: u64, len: u64, parts: &mut Vec<PlannedPart>) {
    let count = len.div_ceil(S3_MAX_COPY_PART_BYTES);
    let share = len.div_ceil(count);
    let mut at = 0;
    while at < len {
        let take = share.min(len - at);
        parts.push(PlannedPart::Copy {
            offset: offset + at,
            len: take,
        });
        at += take;
    }
}

#[cfg(test)]
mod tests {
    use rand::rngs::StdRng;
    use rand::{RngExt, SeedableRng};

    use super::*;
    use crate::blobs::{MAX_FILE_BYTES_CEILING, S3_MAX_PARTS};

    const MIB: u64 = 1024 * 1024;
    const PART_BYTES: u64 = 8 * MIB;

    fn plan(segments: &[Segment]) -> Vec<PlannedPart> {
        let mut planner = PartPlanner::new(PART_BYTES);
        let mut parts: Vec<PlannedPart> = segments
            .iter()
            .flat_map(|segment| planner.push(*segment))
            .collect();
        parts.extend(planner.finish());
        parts
    }

    fn copy(offset: u64, len: u64) -> Segment {
        Segment::Copy { offset, len }
    }

    /// What the result is made of, in order, adjacent stretches joined: the base range or
    /// the literal count of each stretch.
    fn stretches(pieces: impl IntoIterator<Item = Piece>) -> Vec<Piece> {
        let mut joined: Vec<Piece> = Vec::new();
        for piece in pieces.into_iter().filter(|piece| piece.len() > 0) {
            match joined.last().and_then(|last| last.joined(piece)) {
                Some(both) => *joined.last_mut().unwrap() = both,
                None => joined.push(piece),
            }
        }
        joined
    }

    fn segment_stretches(segments: &[Segment]) -> Vec<Piece> {
        stretches(segments.iter().map(|segment| match *segment {
            Segment::Copy { offset, len } => Piece::Base { offset, len },
            Segment::Literal(len) => Piece::Literal { len },
        }))
    }

    fn part_stretches(parts: &[PlannedPart]) -> Vec<Piece> {
        stretches(parts.iter().flat_map(|part| match part {
            PlannedPart::Copy { offset, len } => vec![Piece::Base {
                offset: *offset,
                len: *len,
            }],
            PlannedPart::Upload(pieces) => pieces.clone(),
        }))
    }

    /// The rules every plan keeps: the parts make the result, every part but the last is at
    /// least S3's minimum, upload parts are within `part_bytes`, copy parts within S3's limit.
    fn assert_legal(segments: &[Segment], parts: &[PlannedPart]) {
        assert_eq!(part_stretches(parts), segment_stretches(segments));
        if let Some((_, all_but_last)) = parts.split_last() {
            for part in all_but_last {
                assert!(part.len() >= S3_MIN_PART_BYTES, "a short part: {part:?}");
            }
        }
        for part in parts {
            match part {
                PlannedPart::Upload(_) => assert!(part.len() <= PART_BYTES, "{part:?}"),
                PlannedPart::Copy { len, .. } => assert!(*len <= S3_MAX_COPY_PART_BYTES),
            }
        }
    }

    #[test]
    fn a_long_copy_is_one_copy_part() {
        let segments = [copy(0, 3 * 1024 * MIB)];
        let parts = plan(&segments);
        assert_eq!(
            parts,
            [PlannedPart::Copy {
                offset: 0,
                len: 3 * 1024 * MIB
            }]
        );
        assert_legal(&segments, &parts);
    }

    #[test]
    fn a_copy_past_s3s_copy_part_limit_is_cut_into_equal_shares() {
        let len = S3_MAX_COPY_PART_BYTES + MIB;
        let segments = [copy(0, len)];
        let parts = plan(&segments);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert_legal(&segments, &parts);
    }

    #[test]
    fn a_short_copy_between_literals_is_read_into_the_upload_part() {
        let segments = [
            Segment::Literal(100),
            copy(40, 2 * MIB),
            Segment::Literal(7),
        ];
        let parts = plan(&segments);
        assert_eq!(
            parts,
            [PlannedPart::Upload(vec![
                Piece::Literal { len: 100 },
                Piece::Base {
                    offset: 40,
                    len: 2 * MIB
                },
                Piece::Literal { len: 7 },
            ])]
        );
        assert_legal(&segments, &parts);
    }

    #[test]
    fn a_pending_part_under_5_mib_is_filled_from_the_next_copy() {
        let segments = [Segment::Literal(MIB), copy(0, 20 * MIB)];
        let parts = plan(&segments);
        assert_eq!(
            parts,
            [
                PlannedPart::Upload(vec![
                    Piece::Literal { len: MIB },
                    Piece::Base {
                        offset: 0,
                        len: 4 * MIB
                    }
                ]),
                PlannedPart::Copy {
                    offset: 4 * MIB,
                    len: 16 * MIB
                },
            ]
        );
        assert_legal(&segments, &parts);
    }

    /// Taking the topping from a copy would leave less than a part: the copy is read whole.
    #[test]
    fn a_copy_too_short_after_the_topping_is_read() {
        let segments = [Segment::Literal(MIB), copy(0, 8 * MIB), Segment::Literal(1)];
        let parts = plan(&segments);
        assert!(
            parts
                .iter()
                .all(|part| matches!(part, PlannedPart::Upload(_))),
            "{parts:?}"
        );
        assert_legal(&segments, &parts);
    }

    #[test]
    fn upload_parts_cut_at_part_bytes() {
        let segments = [Segment::Literal(20 * MIB + 3)];
        let parts = plan(&segments);
        let lens: Vec<u64> = parts.iter().map(PlannedPart::len).collect();
        assert_eq!(lens, [PART_BYTES, PART_BYTES, 4 * MIB + 3]);
        assert_legal(&segments, &parts);
    }

    #[test]
    fn only_the_last_part_may_be_short() {
        let segments = [
            copy(0, 6 * MIB),
            Segment::Literal(10),
            copy(10 * MIB, 7 * MIB),
            Segment::Literal(3 * MIB),
            copy(0, 4 * MIB),
            copy(30 * MIB, 12 * MIB),
            Segment::Literal(1),
        ];
        let parts = plan(&segments);
        assert_eq!(parts.last().map(PlannedPart::len), Some(1));
        assert_legal(&segments, &parts);
    }

    #[test]
    fn parts_never_exceed_ten_thousand_at_max_file_bytes() {
        for seed in 0..4 {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut segments = Vec::new();
            let mut total = 0;
            while total < MAX_FILE_BYTES_CEILING {
                let len = rng
                    .random_range(1..=12 * MIB)
                    .min(MAX_FILE_BYTES_CEILING - total);
                let segment = if rng.random_bool(0.5) {
                    Segment::Literal(len)
                } else {
                    copy(rng.random_range(0..=GIB_FOR_OFFSETS), len)
                };
                segments.push(segment);
                total += len;
            }
            let parts = plan(&segments);
            assert!(
                parts.len() as u64 <= S3_MAX_PARTS,
                "seed {seed}: {} parts",
                parts.len()
            );
            assert_legal(&segments, &parts);
        }
    }

    const GIB_FOR_OFFSETS: u64 = 1024 * MIB;
}
