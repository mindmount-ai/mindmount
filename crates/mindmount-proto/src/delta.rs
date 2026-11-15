//! The librsync delta format, the one wire format for every write that is not a full upload.
//! A delta is the magic, commands, then END. `COPY` takes a range of the base version, in any
//! order; `LITERAL` carries new bytes. The decoder is streaming and never holds a literal
//! longer than the chunk it was fed, so a large literal costs no memory.

use bytes::{Buf, Bytes, BytesMut};

/// librsync's delta magic.
pub const DELTA_MAGIC: [u8; 4] = [0x72, 0x73, 0x02, 0x36];
/// The command that ends a delta.
pub const END: u8 = 0;

const LITERAL_SHORT_MAX: u64 = 64;
const LITERAL_LONG_BASE: u8 = 0x40;
const COPY_BASE: u8 = 0x45;
const COPY_LAST: u8 = 0x54;
const WIDTHS: [usize; 4] = [1, 2, 4, 8];
const LONGEST_HEADER: usize = 1 + 8 + 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaEvent {
    Copy {
        offset: u64,
        len: u64,
    },
    /// Part of a literal; one literal may arrive as several pieces.
    Literal(Bytes),
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DeltaError {
    #[error("not a librsync delta (bad magic)")]
    BadMagic,
    #[error("reserved delta command {0:#04x}")]
    ReservedOpcode(u8),
    #[error("a delta command has length zero")]
    ZeroLength,
    #[error("data after the end of the delta")]
    DataAfterEnd,
    #[error("the delta ends before its END command")]
    Truncated,
}

/// The smallest width (index into `WIDTHS`) that holds `value`.
fn width_index(value: u64) -> u8 {
    match value {
        0..=0xff => 0,
        0x100..=0xffff => 1,
        0x1_0000..=0xffff_ffff => 2,
        _ => 3,
    }
}

fn push_big_endian(out: &mut Vec<u8>, value: u64, width: usize) {
    out.extend_from_slice(&value.to_be_bytes()[8 - width..]);
}

/// A `COPY` of `len` bytes (at least 1) from `offset` of the base, in the smallest widths.
pub fn copy_command(offset: u64, len: u64) -> Vec<u8> {
    let (offset_idx, len_idx) = (width_index(offset), width_index(len));
    let mut out = vec![COPY_BASE + 4 * offset_idx + len_idx];
    push_big_endian(&mut out, offset, WIDTHS[usize::from(offset_idx)]);
    push_big_endian(&mut out, len, WIDTHS[usize::from(len_idx)]);
    out
}

/// The header of a `LITERAL` of `len` bytes (at least 1); the bytes follow it.
pub fn literal_header(len: u64) -> Vec<u8> {
    if let Ok(short) = u8::try_from(len)
        && len <= LITERAL_SHORT_MAX
    {
        return vec![short];
    }
    let idx = width_index(len);
    let mut out = vec![LITERAL_LONG_BASE + 1 + idx];
    push_big_endian(&mut out, len, WIDTHS[usize::from(idx)]);
    out
}

/// What the decoder expects next. Only a command header is ever buffered (at most 17 bytes).
enum State {
    Magic,
    Command,
    Literal { remaining: u64 },
    Done,
}

pub struct DeltaDecoder {
    state: State,
    pending: BytesMut,
}

impl DeltaDecoder {
    pub fn new() -> Self {
        Self {
            state: State::Magic,
            pending: BytesMut::with_capacity(LONGEST_HEADER),
        }
    }

    /// Takes the next piece of the body, in any size, and returns the events it completes.
    pub fn feed(&mut self, chunk: Bytes) -> Result<Vec<DeltaEvent>, DeltaError> {
        let mut input = chunk;
        let mut events = Vec::new();
        loop {
            match self.state {
                State::Done => {
                    return if input.is_empty() && self.pending.is_empty() {
                        Ok(events)
                    } else {
                        Err(DeltaError::DataAfterEnd)
                    };
                }
                State::Literal { remaining } => {
                    if input.is_empty() {
                        return Ok(events);
                    }
                    let take =
                        usize::try_from(remaining).map_or(input.len(), |r| r.min(input.len()));
                    events.push(DeltaEvent::Literal(input.split_to(take)));
                    let remaining =
                        remaining - u64::try_from(take).expect("a chunk length fits u64");
                    self.state = if remaining == 0 {
                        State::Command
                    } else {
                        State::Literal { remaining }
                    };
                }
                State::Magic => {
                    if !self.fill(&mut input, DELTA_MAGIC.len()) {
                        return self.partial_magic(events);
                    }
                    if self.pending[..] != DELTA_MAGIC {
                        return Err(DeltaError::BadMagic);
                    }
                    self.pending.clear();
                    self.state = State::Command;
                }
                State::Command => {
                    if !self.fill(&mut input, 1) {
                        return Ok(events);
                    }
                    let opcode = self.pending[0];
                    let header_len = 1 + header_payload_len(opcode)?;
                    if !self.fill(&mut input, header_len) {
                        return Ok(events);
                    }
                    let header = self.pending.split().freeze();
                    self.state = State::Command;
                    match parse_command(&header)? {
                        Command::End => {
                            events.push(DeltaEvent::End);
                            self.state = State::Done;
                        }
                        Command::Copy { offset, len } => {
                            events.push(DeltaEvent::Copy { offset, len });
                        }
                        Command::Literal { len } => self.state = State::Literal { remaining: len },
                    }
                }
            }
        }
    }

    /// Call after the last chunk: the delta must have reached END.
    pub fn finish(&self) -> Result<(), DeltaError> {
        match self.state {
            State::Done => Ok(()),
            _ => Err(DeltaError::Truncated),
        }
    }

    /// Moves bytes from `input` into the header buffer until it holds `want`; false when the
    /// input ran out first.
    fn fill(&mut self, input: &mut Bytes, want: usize) -> bool {
        let missing = want.saturating_sub(self.pending.len());
        let take = missing.min(input.len());
        self.pending.extend_from_slice(&input[..take]);
        input.advance(take);
        self.pending.len() >= want
    }

    /// Short magic input: reject early when what has arrived already differs.
    fn partial_magic(&self, events: Vec<DeltaEvent>) -> Result<Vec<DeltaEvent>, DeltaError> {
        if self.pending[..] == DELTA_MAGIC[..self.pending.len()] {
            Ok(events)
        } else {
            Err(DeltaError::BadMagic)
        }
    }
}

impl Default for DeltaDecoder {
    fn default() -> Self {
        Self::new()
    }
}

enum Command {
    End,
    Copy { offset: u64, len: u64 },
    Literal { len: u64 },
}

/// Bytes after the opcode, which also rejects the reserved opcodes.
fn header_payload_len(opcode: u8) -> Result<usize, DeltaError> {
    match opcode {
        END..=0x40 => Ok(0),
        0x41..=0x44 => Ok(WIDTHS[(opcode - 0x41) as usize]),
        COPY_BASE..=COPY_LAST => {
            let index = (opcode - COPY_BASE) as usize;
            Ok(WIDTHS[index / 4] + WIDTHS[index % 4])
        }
        _ => Err(DeltaError::ReservedOpcode(opcode)),
    }
}

fn read_big_endian(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0, |value, byte| (value << 8) | u64::from(*byte))
}

fn parse_command(header: &[u8]) -> Result<Command, DeltaError> {
    let opcode = header[0];
    let command = match opcode {
        END => return Ok(Command::End),
        0x01..=0x40 => Command::Literal {
            len: u64::from(opcode),
        },
        0x41..=0x44 => Command::Literal {
            len: read_big_endian(&header[1..]),
        },
        _ => {
            let index = (opcode - COPY_BASE) as usize;
            let (offset, len) = header[1..].split_at(WIDTHS[index / 4]);
            Command::Copy {
                offset: read_big_endian(offset),
                len: read_big_endian(len),
            }
        }
    };
    match command {
        Command::Literal { len: 0 } | Command::Copy { len: 0, .. } => Err(DeltaError::ZeroLength),
        command => Ok(command),
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use rand::rngs::StdRng;
    use rand::{RngExt, SeedableRng};

    use super::*;

    fn to_usize(value: u64) -> usize {
        usize::try_from(value).unwrap()
    }

    fn random_bytes(rng: &mut StdRng, len: usize) -> Vec<u8> {
        (0..len).map(|_| rng.random()).collect()
    }

    /// Replays events over the base, the way the server's applier will.
    fn replay(base: &[u8], events: &[DeltaEvent]) -> Vec<u8> {
        let mut out = Vec::new();
        for event in events {
            match event {
                DeltaEvent::Copy { offset, len } => {
                    let (start, end) = (to_usize(*offset), to_usize(*offset + *len));
                    out.extend_from_slice(&base[start..end]);
                }
                DeltaEvent::Literal(bytes) => out.extend_from_slice(bytes),
                DeltaEvent::End => {}
            }
        }
        out
    }

    fn decode_all(delta: &[u8], piece: usize) -> Result<Vec<DeltaEvent>, DeltaError> {
        let mut decoder = DeltaDecoder::new();
        let mut events = Vec::new();
        for chunk in delta.chunks(piece) {
            events.extend(decoder.feed(Bytes::copy_from_slice(chunk))?);
        }
        decoder.finish()?;
        Ok(events)
    }

    fn literal(bytes: &[u8]) -> Vec<u8> {
        let mut out = literal_header(bytes.len() as u64);
        out.extend_from_slice(bytes);
        out
    }

    fn delta_of(parts: &[Vec<u8>]) -> Vec<u8> {
        let mut out = DELTA_MAGIC.to_vec();
        parts.iter().for_each(|part| out.extend_from_slice(part));
        out.push(END);
        out
    }

    fn merged_literals(events: Vec<DeltaEvent>) -> Vec<DeltaEvent> {
        let mut merged: Vec<DeltaEvent> = Vec::new();
        for event in events {
            match (merged.last_mut(), event) {
                (Some(DeltaEvent::Literal(last)), DeltaEvent::Literal(next)) => {
                    let mut joined = last.to_vec();
                    joined.extend_from_slice(&next);
                    *last = Bytes::from(joined);
                }
                (_, event) => merged.push(event),
            }
        }
        merged
    }

    #[test]
    fn each_opcode_width_round_trips() {
        let mut rng = StdRng::seed_from_u64(1);
        for len in [1usize, 64, 65, 256, 65_536] {
            let data = random_bytes(&mut rng, len);
            let events = decode_all(&delta_of(&[literal(&data)]), 7).unwrap();
            assert_eq!(
                merged_literals(events),
                vec![DeltaEvent::Literal(Bytes::from(data)), DeltaEvent::End],
                "literal {len}"
            );
        }
        assert_eq!(literal_header(1), vec![0x01]);
        assert_eq!(literal_header(64), vec![0x40]);
        assert_eq!(literal_header(65), vec![0x41, 65]);
        assert_eq!(literal_header(256), vec![0x42, 1, 0]);
        assert_eq!(literal_header(65_536), vec![0x43, 0, 1, 0, 0]);
        assert_eq!(literal_header(1 << 32), vec![0x44, 0, 0, 0, 1, 0, 0, 0, 0]);

        let widths = [
            0u64,
            255,
            256,
            65_535,
            65_536,
            u32::MAX as u64,
            1 << 32,
            u64::MAX - 1,
        ];
        for offset in widths {
            for len in [1u64, 255, 256, 65_535, 65_536, u32::MAX as u64, 1 << 32] {
                let events = decode_all(&delta_of(&[copy_command(offset, len)]), 3).unwrap();
                assert_eq!(
                    events,
                    vec![DeltaEvent::Copy { offset, len }, DeltaEvent::End]
                );
            }
        }
        assert_eq!(copy_command(0, 1), vec![0x45, 0, 1]);
        assert_eq!(copy_command(256, 1), vec![0x49, 1, 0, 1]);
        assert_eq!(copy_command(0, 256), vec![0x46, 0, 1, 0]);
        assert_eq!(copy_command(1 << 32, 1 << 32).len(), 17);
        assert_eq!(copy_command(1 << 32, 1 << 32)[0], 0x54);
    }

    #[test]
    fn our_encoding_applies_with_fast_rsync() {
        let mut rng = StdRng::seed_from_u64(2);
        let base = random_bytes(&mut rng, 100_000);
        let lit_a = random_bytes(&mut rng, 10);
        let lit_b = random_bytes(&mut rng, 300);
        let delta = delta_of(&[
            copy_command(70_000, 30_000),
            literal(&lit_a),
            copy_command(0, 1),
            literal(&lit_b),
            copy_command(99_999, 1),
        ]);
        let mut out = Vec::new();
        fast_rsync::apply(&base, &delta, &mut out).unwrap();
        let mut expected = base[70_000..].to_vec();
        expected.extend_from_slice(&lit_a);
        expected.push(base[0]);
        expected.extend_from_slice(&lit_b);
        expected.push(base[99_999]);
        assert_eq!(out, expected);
        assert_eq!(replay(&base, &decode_all(&delta, 1000).unwrap()), expected);
    }

    #[test]
    fn fast_rsync_diff_decodes_with_ours() {
        let mut rng = StdRng::seed_from_u64(3);
        for case in 0..5 {
            let old = random_bytes(&mut rng, 200_000);
            let mut new = old.clone();
            new.splice(50_000..50_100, random_bytes(&mut rng, 5000));
            new.truncate(150_000 + case * 1000);
            new.extend(random_bytes(&mut rng, 777));
            let signature = fast_rsync::Signature::calculate(
                &old,
                fast_rsync::SignatureOptions {
                    block_size: 2048,
                    crypto_hash_size: 8,
                },
            );
            let indexed = signature.index();
            let mut delta = Vec::new();
            fast_rsync::diff(&indexed, &new, &mut delta).unwrap();
            let events = decode_all(&delta, 513).unwrap();
            assert_eq!(replay(&old, &events), new, "case {case}");
        }
    }

    #[test]
    fn decoder_accepts_any_chunking() {
        let mut rng = StdRng::seed_from_u64(4);
        let data = random_bytes(&mut rng, 5000);
        let delta = delta_of(&[copy_command(5, 70_000), literal(&data), copy_command(1, 1)]);
        let whole = merged_literals(decode_all(&delta, delta.len()).unwrap());
        for piece in [1, 2, 3, 100] {
            assert_eq!(
                merged_literals(decode_all(&delta, piece).unwrap()),
                whole,
                "piece {piece}"
            );
        }
    }

    #[test]
    fn a_large_literal_arrives_in_pieces_never_buffered() {
        let data = vec![7u8; 1_000_000];
        let delta = delta_of(&[literal(&data)]);
        let mut decoder = DeltaDecoder::new();
        let mut pieces = 0;
        for chunk in delta.chunks(10_000) {
            for event in decoder.feed(Bytes::copy_from_slice(chunk)).unwrap() {
                if let DeltaEvent::Literal(bytes) = event {
                    assert!(bytes.len() <= 10_000);
                    pieces += 1;
                }
            }
        }
        assert!(pieces >= 100);
        decoder.finish().unwrap();
    }

    #[test]
    fn bad_magic() {
        let mut delta = delta_of(&[]);
        delta[3] = 0x37;
        assert_eq!(decode_all(&delta, 2).unwrap_err(), DeltaError::BadMagic);
        let mut decoder = DeltaDecoder::new();
        assert_eq!(
            decoder.feed(Bytes::from_static(&[0x72, 0x00])).unwrap_err(),
            DeltaError::BadMagic
        );
    }

    #[test]
    fn reserved_opcode_0x55() {
        let delta = delta_of(&[vec![0x55]]);
        assert_eq!(
            decode_all(&delta, 1).unwrap_err(),
            DeltaError::ReservedOpcode(0x55)
        );
        let delta = delta_of(&[vec![0xff]]);
        assert_eq!(
            decode_all(&delta, 1).unwrap_err(),
            DeltaError::ReservedOpcode(0xff)
        );
    }

    #[test]
    fn zero_length_copy() {
        let delta = delta_of(&[vec![0x45, 3, 0]]);
        assert_eq!(decode_all(&delta, 1).unwrap_err(), DeltaError::ZeroLength);
    }

    #[test]
    fn zero_length_literal_0x41() {
        let delta = delta_of(&[vec![0x41, 0]]);
        assert_eq!(decode_all(&delta, 1).unwrap_err(), DeltaError::ZeroLength);
    }

    #[test]
    fn data_after_end() {
        let mut delta = delta_of(&[copy_command(0, 1)]);
        delta.push(0x01);
        assert_eq!(decode_all(&delta, 4).unwrap_err(), DeltaError::DataAfterEnd);
    }

    #[test]
    fn truncated_before_end() {
        let full = delta_of(&[copy_command(0, 70_000), literal(b"hello")]);
        for cut in 0..full.len() {
            let result = decode_all(&full[..cut], 2);
            assert_eq!(result.unwrap_err(), DeltaError::Truncated, "cut at {cut}");
        }
    }

    #[test]
    fn random_writes_encode_decode_apply() {
        let mut rng = StdRng::seed_from_u64(5);
        for _ in 0..50 {
            let base_len = rng.random_range(1..20_000);
            let base = random_bytes(&mut rng, base_len);
            let mut local = base.clone();
            // Each kept range is (base offset, len) of unchanged bytes; changed ranges are literals.
            let mut parts: Vec<Vec<u8>> = Vec::new();
            let mut expected = Vec::new();
            let mut cursor = 0usize;
            while cursor < base.len() {
                let keep = rng.random_range(1..=(base.len() - cursor).min(5000));
                parts.push(copy_command(cursor as u64, keep as u64));
                expected.extend_from_slice(&base[cursor..cursor + keep]);
                cursor += keep;
                if rng.random_bool(0.6) {
                    let skipped = rng.random_range(0..=(base.len() - cursor).min(500));
                    cursor += skipped;
                    let fresh_len = rng.random_range(1..400);
                    let fresh = random_bytes(&mut rng, fresh_len);
                    parts.push(literal(&fresh));
                    expected.extend_from_slice(&fresh);
                }
            }
            local.clear();
            local.extend_from_slice(&expected);
            let delta = delta_of(&parts);
            let events = decode_all(&delta, rng.random_range(1..300)).unwrap();
            assert_eq!(replay(&base, &events), local);
            let mut applied = Vec::new();
            fast_rsync::apply(&base, &delta, &mut applied).unwrap();
            assert_eq!(applied, local);
        }
    }
}
