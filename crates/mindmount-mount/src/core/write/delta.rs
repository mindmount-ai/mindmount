//! Range deltas (large-file writes spec, "Saving"): an append or offset writes are saved as a
//! delta onto the base version, `COPY` for each range still equal to the base and `LITERAL`
//! for each range changed since, so a save costs about the size of the change.

use std::io;
use std::ops::Range;

use bytes::Bytes;
use mindmount_client::reqwest;
use mindmount_proto::delta::{
    DELTA_MAGIC, END, MAX_DELTA_COPIES, put_copy_command, put_literal_header,
};

use crate::buffer::{SaveBase, SaveKind, WriteBuffer, WriteState, off_runtime};

/// A body piece is at most this long, plus one command header: literal bytes are read from
/// the buffer this much at a time (Concurrency model rule 6).
const PIECE_BYTES: usize = 1 << 20;

/// A range delta's sizes, known before it is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RangeDelta {
    /// The delta's length on the wire.
    pub encoded_len: u64,
    /// The length of the file it builds.
    pub result_len: u64,
    /// Its COPY commands; the server refuses a delta of more than `MAX_DELTA_COPIES`.
    pub copies: u64,
}

/// How a save is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SaveChoice {
    /// A full upload of the whole file.
    Full,
    RangeDelta(RangeDelta),
    /// A delta against the base's signature (`rewrite.rs`), when one is kept or being
    /// computed; a full upload if the diff gives up.
    Rewrite,
}

/// One command of a range delta, over the file's offsets.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Command {
    /// These bytes equal the base's at the same offsets.
    Copy(Range<u64>),
    /// These bytes changed since the base: sent from the buffer.
    Literal(Range<u64>),
}

/// The commands that build the file from its base, in file order: a `LITERAL` for each
/// changed range, a `COPY` of the same offsets of the base for each range between. Copied
/// ranges lie below the kept length, so they may be holes: they are never read here.
fn commands(state: &WriteState) -> Vec<Command> {
    let len = state.size();
    let mut commands = Vec::new();
    let mut next = 0;
    for changed in state.changed_ranges().iter() {
        if changed.start > next {
            commands.push(Command::Copy(next..changed.start));
        }
        next = changed.end;
        commands.push(Command::Literal(changed));
    }
    if next < len {
        commands.push(Command::Copy(next..len));
    }
    commands
}

/// Appends the header of `command` to `out`.
fn put_header(out: &mut Vec<u8>, command: &Command) {
    match command {
        Command::Copy(range) => put_copy_command(out, range.start, range.end - range.start),
        Command::Literal(range) => put_literal_header(out, range.end - range.start),
    }
}

/// The sizes of the state's range delta, from its range sets alone (nothing is read).
pub(super) fn range_delta(state: &WriteState) -> RangeDelta {
    let mut headers = Vec::new();
    let mut literal_bytes = 0;
    let mut copies = 0;
    for command in commands(state) {
        put_header(&mut headers, &command);
        match command {
            Command::Literal(range) => literal_bytes += range.end - range.start,
            Command::Copy(_) => copies += 1,
        }
    }
    let framing = DELTA_MAGIC.len() + headers.len() + 1;
    RangeDelta {
        encoded_len: framing as u64 + literal_bytes,
        result_len: state.size(),
        copies,
    }
}

/// The state's range delta as a body stream: the magic, the commands, each literal's bytes
/// read from the buffer by position on the blocking pool, and `END`. The caller holds the
/// state's lock until the request is answered, so the buffer does not change meanwhile.
pub(super) fn range_delta_body(state: &WriteState) -> io::Result<reqwest::Body> {
    let pieces = DeltaPieces::new(state)?;
    let stream = futures::stream::try_unfold(pieces, |pieces| async move {
        let (pieces, piece) = off_runtime(move || {
            let mut pieces = pieces;
            let piece = pieces.next_piece()?;
            Ok((pieces, piece))
        })
        .await?;
        Ok::<_, io::Error>(piece.map(|piece| (piece, pieces)))
    });
    Ok(reqwest::Body::wrap_stream(stream))
}

/// Encodes a range delta piece by piece.
struct DeltaPieces {
    buffer: WriteBuffer,
    commands: std::vec::IntoIter<Command>,
    /// What is left to send of the literal being sent.
    literal: Range<u64>,
    started: bool,
    ended: bool,
}

impl DeltaPieces {
    fn new(state: &WriteState) -> io::Result<Self> {
        Ok(Self {
            buffer: state.buffer().try_clone()?,
            commands: commands(state).into_iter(),
            literal: 0..0,
            started: false,
            ended: false,
        })
    }

    /// The next piece of the delta, `None` after `END`.
    fn next_piece(&mut self) -> io::Result<Option<Bytes>> {
        if self.ended {
            return Ok(None);
        }
        let mut piece = Vec::new();
        if !self.started {
            piece.extend_from_slice(&DELTA_MAGIC);
            self.started = true;
        }
        while piece.len() < PIECE_BYTES {
            if !self.literal.is_empty() {
                self.read_literal_into(&mut piece)?;
                continue;
            }
            let Some(command) = self.commands.next() else {
                piece.push(END);
                self.ended = true;
                break;
            };
            put_header(&mut piece, &command);
            if let Command::Literal(range) = command {
                self.literal = range;
            }
        }
        Ok(Some(Bytes::from(piece)))
    }

    /// Reads as much of the current literal as fits in `piece`.
    fn read_literal_into(&mut self, piece: &mut Vec<u8>) -> io::Result<()> {
        let room = (PIECE_BYTES - piece.len()) as u64;
        let take = room.min(self.literal.end - self.literal.start);
        let take = u32::try_from(take).map_err(io::Error::other)?;
        let bytes = self.buffer.read_at(self.literal.start, take)?;
        if bytes.len() != take as usize {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the buffer is shorter than its changed ranges",
            ));
        }
        piece.extend_from_slice(&bytes);
        self.literal.start += u64::from(take);
        Ok(())
    }
}

/// How the next save is sent (spec "Saving"), rules in order:
/// 1. A pending key is resent as the request it was recorded with, whatever else holds: the
///    server replays a key only to the same operation; a `PATCH` diffs again when the state
///    has a signature. The save after a retried range delta's answer, which may be the
///    earlier attempt's, sends the changes again as a delta, unless a rewrite since started
///    a signature: rules 2 and 3 then send it with the expected content hash, never as a
///    whole-file range delta without it.
/// 2. A full upload for a new file, a base not known, a base or result within the inline
///    limit (`inline_max`; none known: no such rule).
/// 3. A rewrite delta when the state has a signature of its base.
/// 4. A full upload for a range delta of at least half the file or with more COPY commands
///    than the server accepts (`MAX_DELTA_COPIES`), else that range delta.
pub(super) fn choose_save(state: &WriteState, inline_max: Option<u64>) -> SaveChoice {
    if let Some(pending) = state.pending() {
        return match pending.kind {
            SaveKind::Put => SaveChoice::Full,
            SaveKind::Patch if state.has_signature() => SaveChoice::Rewrite,
            SaveKind::Patch => SaveChoice::RangeDelta(range_delta(state)),
        };
    }
    if state.resends_delta() && !state.has_signature() {
        return SaveChoice::RangeDelta(range_delta(state));
    }
    let base_known = matches!(state.base(), SaveBase::OnServer { etag: Some(_) });
    let Some(base_size) = state.base_size().filter(|_| base_known) else {
        return SaveChoice::Full;
    };
    let within_inline = |len: u64| inline_max.is_some_and(|max| len <= max);
    if within_inline(base_size) || within_inline(state.size()) {
        return SaveChoice::Full;
    }
    if state.has_signature() {
        return SaveChoice::Rewrite;
    }
    let delta = range_delta(state);
    if delta.encoded_len.saturating_mul(2) >= delta.result_len || delta.copies > MAX_DELTA_COPIES {
        return SaveChoice::Full;
    }
    SaveChoice::RangeDelta(delta)
}

#[cfg(test)]
mod tests {
    use mindmount_proto::delta::{DeltaDecoder, DeltaEvent};
    use mindmount_proto::ids::ETag;
    use uuid::Uuid;

    use super::*;
    use crate::attr::Ino;
    use crate::buffer::{PendingUpload, SaveKind, SignatureSlot, WriteBuffer};

    const MIB: u64 = 1024 * 1024;
    const INLINE_MAX: u64 = 256 * 1024;
    const LARGE: u64 = 20 * MIB;

    fn base_of(len: u64) -> Vec<u8> {
        (0..len)
            .map(|i| u8::try_from(i % 251 + 1).unwrap())
            .collect()
    }

    fn on_server(dir: &tempfile::TempDir, etag: Option<&str>, base_size: u64) -> WriteState {
        let buffer = WriteBuffer::new(dir.path()).unwrap();
        WriteState::on_server(Ino(16), buffer, etag.map(ETag::from), base_size).unwrap()
    }

    fn lazy(dir: &tempfile::TempDir, base_size: u64) -> WriteState {
        on_server(dir, Some("\"7:1\""), base_size)
    }

    fn pending(state: &mut WriteState, kind: SaveKind) {
        state.start_upload(PendingUpload {
            key: Uuid::new_v4(),
            sent_len: state.size(),
            kind,
            with_manifest: false,
        });
    }

    fn is_delta(choice: SaveChoice) -> bool {
        matches!(choice, SaveChoice::RangeDelta(_))
    }

    /// The bytes `range_delta_body` streams, gathered without a runtime.
    fn encoded(state: &WriteState) -> Vec<u8> {
        let mut pieces = DeltaPieces::new(state).unwrap();
        let mut out = Vec::new();
        while let Some(piece) = pieces.next_piece().unwrap() {
            out.extend_from_slice(&piece);
        }
        out
    }

    fn index(offset: u64) -> usize {
        usize::try_from(offset).unwrap()
    }

    /// Writes into the state and into `expected`, the same file kept in memory.
    fn write(state: &mut WriteState, expected: &mut Vec<u8>, at: u64, data: &[u8]) {
        state.write_at(at, data).unwrap();
        let at = index(at);
        let end = at + data.len();
        if expected.len() < end {
            expected.resize(end, 0);
        }
        expected[at..end].copy_from_slice(data);
    }

    /// Applies `delta` to `base` as the server does.
    fn applied(base: &[u8], delta: &[u8]) -> Vec<u8> {
        let mut decoder = DeltaDecoder::new();
        let mut out = Vec::new();
        for event in decoder.feed(bytes::Bytes::copy_from_slice(delta)).unwrap() {
            match event {
                DeltaEvent::Copy { offset, len } => {
                    let (from, to) = (index(offset), index(offset + len));
                    out.extend_from_slice(&base[from..to]);
                }
                DeltaEvent::Literal(bytes) => out.extend_from_slice(&bytes),
                DeltaEvent::End => {}
            }
        }
        decoder.finish().unwrap();
        out
    }

    #[test]
    fn choose_save_rules() {
        type Setup = fn(&tempfile::TempDir) -> WriteState;
        let rules: [(&str, Setup, bool); 9] = [
            (
                "a pending PATCH after a cut to a few bytes",
                |dir| {
                    let mut state = lazy(dir, LARGE);
                    state.write_at(LARGE - 10, b"tail").unwrap();
                    pending(&mut state, SaveKind::Patch);
                    state.truncate(3).unwrap();
                    state
                },
                true,
            ),
            (
                "the save after a retried PATCH's answer, over half the file",
                |dir| {
                    let mut state = lazy(dir, LARGE);
                    state
                        .write_at(0, &vec![b'x'; (LARGE * 3 / 4) as usize])
                        .unwrap();
                    pending(&mut state, SaveKind::Patch);
                    state.mark_saved();
                    state.rebase_after_replay(ETag::from("\"7:2\""), LARGE, SaveKind::Patch);
                    state
                },
                true,
            ),
            (
                "a pending PUT with a small change",
                |dir| {
                    let mut state = lazy(dir, LARGE);
                    state.write_at(LARGE - 10, b"tail").unwrap();
                    pending(&mut state, SaveKind::Put);
                    state
                },
                false,
            ),
            (
                "a new file",
                |dir| {
                    let buffer = WriteBuffer::new(dir.path()).unwrap();
                    let mut state = WriteState::plain_create(Ino(16), buffer);
                    state.write_at(MIB, b"x").unwrap();
                    state
                },
                false,
            ),
            (
                "base unknown",
                |dir| {
                    let mut state = on_server(dir, None, LARGE);
                    state.write_at(0, b"x").unwrap();
                    state
                },
                false,
            ),
            (
                "base within the inline limit",
                |dir| {
                    let mut state = lazy(dir, INLINE_MAX);
                    state.write_at(INLINE_MAX, &[b'x'; 1000]).unwrap();
                    state
                },
                false,
            ),
            (
                "result within the inline limit",
                |dir| {
                    let mut state = lazy(dir, LARGE);
                    state.truncate(INLINE_MAX).unwrap();
                    state
                },
                false,
            ),
            (
                "delta at half of the file",
                |dir| {
                    let mut state = lazy(dir, LARGE);
                    state.truncate(LARGE / 2).unwrap();
                    state.truncate(LARGE).unwrap();
                    state
                },
                false,
            ),
            (
                "a small change to a large base",
                |dir| {
                    let mut state = lazy(dir, LARGE);
                    state.write_at(MIB, b"change").unwrap();
                    state
                },
                true,
            ),
        ];
        for (name, setup, delta) in rules {
            let dir = tempfile::tempdir().unwrap();
            let state = setup(&dir);
            assert_eq!(
                is_delta(choose_save(&state, Some(INLINE_MAX))),
                delta,
                "{name}"
            );
        }
    }

    /// A state with a signature of its base: a rewrite delta, also when its pending `PATCH`
    /// is retried; the inline rules still come first.
    #[test]
    fn a_signature_makes_a_rewrite() {
        fn with_signature(state: &mut WriteState) {
            let signature = crate::signature::SignatureBuilder::new(4096).finish();
            *state.signature_slot() = SignatureSlot::Ready(signature);
        }
        let dir = tempfile::tempdir().unwrap();
        let mut rewritten = lazy(&dir, LARGE);
        rewritten.truncate(0).unwrap();
        rewritten
            .write_at(0, &vec![b'x'; usize::try_from(MIB).unwrap()])
            .unwrap();
        with_signature(&mut rewritten);
        assert_eq!(
            choose_save(&rewritten, Some(INLINE_MAX)),
            SaveChoice::Rewrite
        );
        pending(&mut rewritten, SaveKind::Patch);
        assert_eq!(
            choose_save(&rewritten, Some(INLINE_MAX)),
            SaveChoice::Rewrite,
            "a retry diffs again"
        );
        let mut small = lazy(&dir, LARGE);
        small.truncate(0).unwrap();
        small.write_at(0, b"short").unwrap();
        with_signature(&mut small);
        assert_eq!(
            choose_save(&small, Some(INLINE_MAX)),
            SaveChoice::Full,
            "a result within the inline limit"
        );
    }

    /// A range delta's lost answer, replayed as possibly the earlier attempt's: the next save
    /// resends the changes as a delta. An `O_TRUNC` after it starts a signature: the rewrite
    /// wins, sent with the expected content hash, never as a whole-file range delta without it.
    #[test]
    fn a_rewrite_after_a_replayed_range_delta_is_a_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = lazy(&dir, LARGE);
        state.write_at(MIB, b"change").unwrap();
        pending(&mut state, SaveKind::Patch);
        state.mark_saved();
        state.rebase_after_replay(ETag::from("\"7:2\""), LARGE, SaveKind::Patch);
        assert!(state.resends_delta(), "the follow-up resends the delta");

        state.truncate(0).unwrap();
        state
            .write_at(0, &vec![b'x'; usize::try_from(LARGE).unwrap()])
            .unwrap();
        let signature = crate::signature::SignatureBuilder::new(4096).finish();
        *state.signature_slot() = SignatureSlot::Ready(signature);

        assert_eq!(choose_save(&state, Some(INLINE_MAX)), SaveChoice::Rewrite);
    }

    /// A cut of a closed file keeps a prefix of its base: one `COPY`, no literal byte.
    #[test]
    fn a_cut_to_a_non_zero_length_is_one_copy() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = lazy(&dir, LARGE);
        state.truncate(LARGE / 2).unwrap();
        let mut one_copy = mindmount_proto::delta::DELTA_MAGIC.to_vec();
        mindmount_proto::delta::put_copy_command(&mut one_copy, 0, LARGE / 2);
        one_copy.push(mindmount_proto::delta::END);
        assert_eq!(encoded(&state), one_copy);
        assert_eq!(
            range_delta(&state),
            RangeDelta {
                encoded_len: one_copy.len() as u64,
                result_len: LARGE / 2,
                copies: 1,
            }
        );
    }

    /// Writes, a cut and a regrowth: the delta builds the file from the base, its holes
    /// copied (never sent), the bytes after the cut zeros, and its length is the one
    /// `range_delta` gave.
    #[test]
    fn a_range_delta_builds_the_file_from_its_base() {
        let dir = tempfile::tempdir().unwrap();
        let len = 3 * MIB + 17;
        let base = base_of(len);
        let mut state = lazy(&dir, len);
        let mut expected = base.clone();
        write(&mut state, &mut expected, 0, b"head");
        write(
            &mut state,
            &mut expected,
            MIB - 2,
            &[0xAA; 2 * 1024 * 1024 + 9],
        );
        state.truncate(3 * MIB).unwrap();
        expected.truncate(index(3 * MIB));
        write(&mut state, &mut expected, 3 * MIB + 100, b"regrown");
        let delta = encoded(&state);
        assert_eq!(applied(&base, &delta), expected);
        assert_eq!(
            range_delta(&state),
            RangeDelta {
                encoded_len: delta.len() as u64,
                result_len: expected.len() as u64,
                copies: 1,
            }
        );
    }
}
