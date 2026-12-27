//! Range deltas (large-file writes spec, "Saving"): appends and offset writes to a large file
//! are saved as a `PATCH` of the changed bytes onto the base version, never a full upload, and
//! a lost answer is retried as the same kind of request under the same key.

use crate::common;

use bytes::Bytes;
use common::proxy::Proxy;
use common::{Harness, append_mode, p};
use mindmount_mount::attr::{Fh, Ino};
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;
use mindmount_mount::{OpenMode, SetAttr};
use mindmount_proto::delta::MAX_DELTA_COPIES;

const MIB: usize = 1024 * 1024;
/// Large enough that a small change is far below half of it, and over the inline limit.
const FILE_LEN: usize = 20 * MIB;
/// One appended line of the benchmark's log scenario.
const LINE_LEN: usize = 1000;
/// The hard gate of the spec: at most 2 × the changed bytes plus this much per save.
const SAVE_OVERHEAD_BYTES: u64 = 64 * 1024;

/// A pattern with no zero byte, so a zero read back is never a base byte.
fn base_bytes() -> Vec<u8> {
    base_of(FILE_LEN)
}

fn base_of(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from(i % 251 + 1).unwrap())
        .collect()
}

fn read_write() -> OpenMode {
    OpenMode {
        read: true,
        write: true,
        ..OpenMode::default()
    }
}

/// A file of `base_bytes()` on the server, written through the API (so never in the mount's
/// content cache), and its inode.
async fn seeded(h: &Harness) -> (Vec<u8>, Ino) {
    let base = base_bytes();
    h.put("/f.bin", base.clone()).await;
    (base, h.ino("/f.bin").await)
}

/// Writes through the mount and into `model`, the same file kept in memory.
async fn write(h: &Harness, fh: Fh, at: usize, data: &[u8], model: &mut Vec<u8>) {
    h.core
        .write(fh, at as u64, Bytes::copy_from_slice(data))
        .await
        .unwrap();
    if model.len() < at + data.len() {
        model.resize(at + data.len(), 0);
    }
    model[at..at + data.len()].copy_from_slice(data);
}

/// `truncate(2)` through the open handle, and on `model`.
async fn cut(h: &Harness, ino: Ino, fh: Fh, len: usize, model: &mut Vec<u8>) {
    h.core
        .setattr(
            ino,
            Some(fh),
            SetAttr {
                size: Some(len as u64),
                ..SetAttr::default()
            },
        )
        .await
        .unwrap();
    model.resize(len, 0);
}

/// The heads of the `PATCH` requests the proxy forwarded, in order.
fn patch_heads(proxy: &Proxy) -> Vec<String> {
    proxy
        .request_heads()
        .into_iter()
        .filter(|head| head.starts_with("patch "))
        .collect()
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
        .map(str::trim)
}

fn assert_same_bytes(actual: &[u8], expected: &[u8], what: &str) {
    assert_eq!(actual.len(), expected.len(), "{what}: length");
    let first_difference = actual.iter().zip(expected).position(|(a, b)| a != b);
    assert_eq!(first_difference, None, "{what}: first differing byte");
}

#[tokio::test]
async fn append_sends_only_the_new_bytes() {
    let (h, proxy) = Harness::behind_proxy().await;
    let (mut model, ino) = seeded(&h).await;
    let before = proxy.client_bytes();
    let counts = h.counts();
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    write(&h, opened.fh, FILE_LEN, &[b'L'; LINE_LEN], &mut model).await;
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    let sent = proxy.client_bytes() - before;
    let used = h.counts().since(&counts);
    assert_eq!(
        (
            used[RequestKind::Patch],
            used[RequestKind::Put],
            used[RequestKind::Range]
        ),
        (1, 0, 0),
        "one delta, nothing read: {used}"
    );
    assert!(
        sent < 2 * LINE_LEN as u64 + SAVE_OVERHEAD_BYTES,
        "sent {sent} bytes"
    );
    assert_same_bytes(&h.server_bytes("/f.bin").await, &model, "server");
}

#[tokio::test]
async fn offset_writes_send_a_delta() {
    let h = Harness::new().await;
    let (mut model, ino) = seeded(&h).await;
    let opened = h.core.open(ino, read_write()).await.unwrap();
    let before = h.counts();
    for at in [0, 7 * MIB + 3, FILE_LEN - 4096] {
        write(&h, opened.fh, at, &[0xEE; 4096], &mut model).await;
    }
    h.core.fsync(opened.fh).await.unwrap();
    let used = h.counts().since(&before);
    assert_eq!(
        (
            used[RequestKind::Patch],
            used[RequestKind::Put],
            used[RequestKind::Range]
        ),
        (1, 0, 0),
        "{used}"
    );
    h.core.release(opened.fh).await;
    assert_same_bytes(&h.server_bytes("/f.bin").await, &model, "server");
}

/// Review focus: the bytes between a cut and a later write past it are sent as zeros, and
/// the base's bytes that were there are never copied back.
#[tokio::test]
async fn cut_and_regrow_delta_applies_to_zeros() {
    let h = Harness::new().await;
    let (mut model, ino) = seeded(&h).await;
    let opened = h.core.open(ino, read_write()).await.unwrap();
    cut(&h, ino, opened.fh, 15 * MIB, &mut model).await;
    write(&h, opened.fh, 18 * MIB, b"END", &mut model).await;
    let before = h.counts();
    h.core.fsync(opened.fh).await.unwrap();
    let used = h.counts().since(&before);
    assert_eq!(
        (used[RequestKind::Patch], used[RequestKind::Put]),
        (1, 0),
        "{used}"
    );
    h.core.release(opened.fh).await;
    let saved = h.server_bytes("/f.bin").await;
    assert!(
        saved[15 * MIB..18 * MIB].iter().all(|&byte| byte == 0),
        "zeros, not base bytes"
    );
    assert_same_bytes(&saved, &model, "server");
}

#[tokio::test]
async fn half_the_file_or_more_is_a_full_upload() {
    let h = Harness::new().await;
    let (mut model, ino) = seeded(&h).await;
    let opened = h.core.open(ino, read_write()).await.unwrap();
    write(&h, opened.fh, 0, &vec![0xEE; FILE_LEN / 2], &mut model).await;
    let before = h.counts();
    h.core.fsync(opened.fh).await.unwrap();
    let used = h.counts().since(&before);
    assert_eq!(
        (used[RequestKind::Patch], used[RequestKind::Put]),
        (0, 1),
        "{used}"
    );
    h.core.release(opened.fh).await;
    assert_same_bytes(&h.server_bytes("/f.bin").await, &model, "server");
}

#[tokio::test]
async fn base_within_inline_limit_is_a_full_upload() {
    let h = Harness::new().await;
    let base = vec![b'.'; mindmount_proto::DEFAULT_INLINE_MAX_BYTES];
    h.put("/f.bin", base.clone()).await;
    let ino = h.ino("/f.bin").await;
    let mut model = base.clone();
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    let before = h.counts();
    write(&h, opened.fh, base.len(), &[b'L'; LINE_LEN], &mut model).await;
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    let used = h.counts().since(&before);
    assert_eq!(
        (used[RequestKind::Patch], used[RequestKind::Put]),
        (0, 1),
        "{used}"
    );
    assert_same_bytes(&h.server_bytes("/f.bin").await, &model, "server");
}

/// Spec decision 1: a range delta copies exactly what was written, so it carries no
/// expected content hash.
#[tokio::test]
async fn no_expected_hash_on_range_deltas() {
    let (h, proxy) = Harness::behind_proxy().await;
    let (mut model, ino) = seeded(&h).await;
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    write(&h, opened.fh, FILE_LEN, &[b'L'; LINE_LEN], &mut model).await;
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    let patches = patch_heads(&proxy);
    assert_eq!(patches.len(), 1);
    assert_eq!(header(&patches[0], "x-mindmount-content-hash"), None);
    assert!(header(&patches[0], "if-match").is_some());
}

/// Review focus: a `PATCH` whose answer was lost is retried as a `PATCH` under its key, even
/// once the change has grown past half the file. The server replays the first attempt's
/// answer, so one more delta follows under a new key, on the answered version; the server
/// ends up with the local file. The retry's body stays under the server's drain cap (8 MiB):
/// the replay is answered before the body is read, and the proxy resets a refused send.
#[tokio::test]
async fn a_retried_patch_stays_a_patch_and_converges() {
    const LEN: usize = 12 * MIB;
    let (h, proxy) = Harness::behind_proxy().await;
    let mut model = base_of(LEN);
    h.put("/f.bin", model.clone()).await;
    let ino = h.ino("/f.bin").await;
    let base_etag = h.api().stat(&p("/f.bin")).await.unwrap().etag.unwrap();
    let opened = h.core.open(ino, read_write()).await.unwrap();
    write(&h, opened.fh, LEN - 4096, b"first", &mut model).await;
    let lose = h.core.lose_answers(RequestKind::Patch);
    assert!(h.core.fsync(opened.fh).await.is_err(), "the answer is lost");
    lose.release();
    let answered = h.api().stat(&p("/f.bin")).await.unwrap().etag.unwrap();
    assert_ne!(answered, base_etag, "the lost save was applied");
    // Over half the file: a save choosing freely would be a full upload.
    write(&h, opened.fh, 0, &vec![b'x'; 7 * MIB], &mut model).await;
    let before = h.counts();
    let saved = h.core.fsync(opened.fh).await;
    assert_eq!(saved, Ok(()), "{}", h.core.error_log_text());
    let used = h.counts().since(&before);
    assert_eq!(
        (used[RequestKind::Patch], used[RequestKind::Put]),
        (2, 0),
        "the retry and one more delta: {used}"
    );
    let patches = patch_heads(&proxy);
    assert_eq!(patches.len(), 3, "{patches:#?}");
    let key = |at: usize| header(&patches[at], "idempotency-key").unwrap().to_owned();
    let if_match = |at: usize| header(&patches[at], "if-match").unwrap().to_owned();
    assert_eq!(key(1), key(0), "the retry reuses the key");
    assert_eq!(if_match(1), if_match(0), "and its base");
    assert_eq!(if_match(0), base_etag.as_str().to_lowercase());
    assert_ne!(key(2), key(0), "one more delta under a new key");
    assert_eq!(
        if_match(2),
        answered.as_str().to_lowercase(),
        "on the answered version"
    );
    h.core.release(opened.fh).await;
    assert_same_bytes(&h.server_bytes("/f.bin").await, &model, "server");
}

/// The retry is answered with the first attempt's result; the delta that follows meets
/// another writer's version: the save is lost.
#[tokio::test]
async fn a_412_after_replay_is_a_lost_save() {
    let h = Harness::new().await;
    let (mut model, ino) = seeded(&h).await;
    let opened = h.core.open(ino, read_write()).await.unwrap();
    write(&h, opened.fh, FILE_LEN - 4096, b"mine", &mut model).await;
    let lose = h.core.lose_answers(RequestKind::Patch);
    assert!(h.core.fsync(opened.fh).await.is_err(), "the answer is lost");
    lose.release();
    h.put("/f.bin", "replaced elsewhere").await;
    let before = h.counts();
    assert_eq!(h.core.fsync(opened.fh).await, Err(Errno::ESTALE));
    assert_eq!(
        h.counts().since(&before)[RequestKind::Patch],
        2,
        "the replayed retry, then the delta that meets the other writer"
    );
    assert!(h.core.error_log_text().contains("ESTALE"));
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/f.bin").await, b"replaced elsewhere");
}

/// `truncate(2)` of a closed file to a non-zero length keeps a prefix of its base: a delta
/// of one `COPY`, nothing read and no byte of content sent.
#[tokio::test]
async fn a_closed_file_truncate_is_a_delta() {
    let (h, proxy) = Harness::behind_proxy().await;
    let (base, ino) = seeded(&h).await;
    let before = (h.counts(), proxy.client_bytes());
    h.core
        .setattr(
            ino,
            None,
            SetAttr {
                size: Some((FILE_LEN / 2) as u64),
                ..SetAttr::default()
            },
        )
        .await
        .unwrap();
    let used = h.counts().since(&before.0);
    let sent = proxy.client_bytes() - before.1;
    assert_eq!(
        (
            used[RequestKind::Patch],
            used[RequestKind::Put],
            used[RequestKind::Range],
            used[RequestKind::Get]
        ),
        (1, 0, 0, 0),
        "{used}"
    );
    assert!(sent < 8 * 1024, "headers and one command: {sent} bytes");
    assert_same_bytes(
        &h.server_bytes("/f.bin").await,
        &base[..FILE_LEN / 2],
        "server",
    );
}

/// Review focus: every handle on the file shares one write state, so a delta saved through
/// one handle rebases the state the other reads through: its hole read is pinned to the new
/// version, not the replaced one.
#[tokio::test]
async fn a_save_by_one_handle_rebases_the_other() {
    let h = Harness::new().await;
    let (mut model, ino) = seeded(&h).await;
    let writer = h.core.open(ino, read_write()).await.unwrap();
    let other = h.core.open(ino, read_write()).await.unwrap();
    write(&h, writer.fh, FILE_LEN - 4096, b"near the end", &mut model).await;
    let before = h.counts();
    h.core.fsync(writer.fh).await.unwrap();
    assert_eq!(h.counts().since(&before)[RequestKind::Patch], 1);
    let at = 7 * MIB;
    let read = h.core.read(other.fh, at as u64, 4096).await.unwrap();
    assert_eq!(&read[..], &model[at..at + 4096]);
    let tail = h.core.read(other.fh, (FILE_LEN - 4096) as u64, 12).await;
    assert_eq!(tail.unwrap(), Bytes::from_static(b"near the end"));
    h.core.release(writer.fh).await;
    h.core.release(other.fh).await;
    assert_same_bytes(&h.server_bytes("/f.bin").await, &model, "server");
}

/// Spec "Reading and writing": a hole read on a state whose save's answer was lost settles
/// that save first, then reads pinned to the version the server answered.
#[tokio::test]
async fn a_hole_read_settles_a_lost_save_first() {
    let h = Harness::new().await;
    let (mut model, ino) = seeded(&h).await;
    let opened = h.core.open(ino, read_write()).await.unwrap();
    write(&h, opened.fh, FILE_LEN - 4096, b"mine", &mut model).await;
    let lose = h.core.lose_answers(RequestKind::Patch);
    assert!(h.core.fsync(opened.fh).await.is_err(), "the answer is lost");
    lose.release();
    let before = h.counts();
    let at = 5 * MIB;
    let read = h.core.read(opened.fh, at as u64, 4096).await.unwrap();
    assert_eq!(&read[..], &model[at..at + 4096]);
    let used = h.counts().since(&before);
    assert_eq!(
        used[RequestKind::Patch],
        2,
        "settled first: the retry, then the delta onto its answer: {used}"
    );
    assert!(!h.core.error_log_text().contains("ESTALE"));
    h.core.release(opened.fh).await;
    assert_same_bytes(&h.server_bytes("/f.bin").await, &model, "server");
}

/// A small, seeded generator: the same operations on every run.
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        usize::try_from(self.next() % bound.max(1) as u64).unwrap()
    }
}

/// Random writes, cuts, regrowths, reads and saves through the mount give the same file as
/// on a local disk, and the server holds it.
#[tokio::test]
async fn parity_random_writes_cuts_and_saves() {
    random_steps_match_a_local_file(0x9E37_79B9_7F4A_7C15, false).await;
}

/// The same with the answers of some saves lost: each is retried under its key and followed
/// by one more delta, and the file still matches.
#[tokio::test]
async fn parity_random_writes_cuts_and_saves_with_lost_answers() {
    random_steps_match_a_local_file(0xD1B5_4A32_D192_ED03, true).await;
}

/// Seeded random steps on a 20 MiB file through the mount and on `model`; with `lose_some`,
/// every second save loses its `PATCH` answers (the save fails, its key stays pending).
async fn random_steps_match_a_local_file(seed: u64, lose_some: bool) {
    const STEPS: usize = 60;
    const MAX_WRITE: usize = 64 * 1024;
    let h = Harness::new().await;
    let (mut model, ino) = seeded(&h).await;
    let opened = h.core.open(ino, read_write()).await.unwrap();
    let fh = opened.fh;
    let mut rng = XorShift(seed);
    let before = h.counts();
    let mut saves = 0;
    let mut lost = 0;
    for step in 0..STEPS {
        let len = model.len();
        match rng.below(10) {
            0..=4 => {
                let at = rng.below(len + MAX_WRITE);
                let data: Vec<u8> = (0..=rng.below(MAX_WRITE))
                    .map(|_| u8::try_from(rng.next() & 0xFF).unwrap())
                    .collect();
                write(&h, fh, at, &data, &mut model).await;
            }
            5 => cut(&h, ino, fh, len - rng.below(len / 4), &mut model).await,
            6 => cut(&h, ino, fh, len + rng.below(MIB), &mut model).await,
            7 | 8 => {
                let at = rng.below(len);
                let size = rng.below(256 * 1024) + 1;
                let read = h
                    .core
                    .read(fh, at as u64, u32::try_from(size).unwrap())
                    .await
                    .unwrap();
                let end = (at + size).min(len);
                assert_same_bytes(&read, &model[at..end], &format!("read at step {step}"));
            }
            _ => {
                saves += 1;
                if lose_some && saves % 2 == 0 {
                    let lose = h.core.lose_answers(RequestKind::Patch);
                    if h.core.fsync(fh).await.is_err() {
                        lost += 1;
                    }
                    lose.release();
                } else {
                    let saved = h.core.fsync(fh).await;
                    assert_eq!(saved, Ok(()), "step {step}: {}", h.core.error_log_text());
                }
            }
        }
    }
    h.core.fsync(fh).await.unwrap();
    h.core.release(fh).await;
    let used = h.counts().since(&before);
    assert!(used[RequestKind::Patch] > 0, "deltas were sent: {used}");
    if lose_some {
        assert!(lost >= 2, "{lost} saves lost their answers");
    }
    assert!(!h.core.error_log_text().contains("ESTALE"));
    assert_same_bytes(&h.server_bytes("/f.bin").await, &model, "server");
}

/// A delta leaves the bytes it copied unread here: the saved version is not cached whole from
/// the buffer (its holes are not the version's bytes), so a later read gets that version's
/// bytes from the server.
#[tokio::test]
async fn a_file_saved_by_a_delta_reads_back_whole() {
    let h = Harness::new().await;
    let mut model: Vec<u8> = base_bytes()[..3 * MIB].to_vec();
    h.put("/f.bin", model.clone()).await;
    let ino = h.ino("/f.bin").await;
    let opened = h.core.open(ino, read_write()).await.unwrap();
    write(&h, opened.fh, MIB, b"XYZ", &mut model).await;
    let before = h.counts();
    h.core.fsync(opened.fh).await.unwrap();
    assert_eq!(h.counts().since(&before)[RequestKind::Patch], 1);
    h.core.release(opened.fh).await;
    assert_same_bytes(&h.read_file("/f.bin").await.unwrap(), &model, "read back");
}

/// A delta of more COPY commands than the server accepts is never sent: the save is one full
/// upload (the server would refuse the delta, and the save would fail with `EIO`).
#[tokio::test]
async fn a_save_with_more_copies_than_the_server_accepts_is_a_full_upload() {
    let (h, _proxy) = Harness::behind_proxy().await;
    let (mut model, ino) = seeded(&h).await;
    let counts = h.counts();
    let opened = h.core.open(ino, read_write()).await.unwrap();
    // One changed byte at every second offset: a COPY of one byte between each pair.
    let writes = usize::try_from(MAX_DELTA_COPIES).unwrap() + 4;
    for index in 0..writes {
        write(&h, opened.fh, 2 * index, b"\0", &mut model).await;
    }
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    let used = h.counts().since(&counts);
    assert_eq!(
        (used[RequestKind::Patch], used[RequestKind::Put]),
        (0, 1),
        "{used}"
    );
    assert_same_bytes(&h.server_bytes("/f.bin").await, &model, "server");
}
