//! Rewrites (large-file writes spec, "A rewrite's signature"): `O_TRUNC` of a large file whose
//! every byte is in the content cache starts the base's signature in the background, and the
//! save sends a delta against it with the expected content hash. Without a cached base, with
//! a diff of half the file or more, or after a `422`, the save is one full upload.

use crate::common;

use bytes::Bytes;
use common::proxy::Proxy;
use common::{Harness, p, truncate_mode, wait_until};
use mindmount_mount::attr::Fh;
use mindmount_mount::remote::RequestKind;
use mindmount_proto::content_hash::ContentHasher;
use mindmount_proto::error::{ApiError, ErrorCode};

const MIB: usize = 1024 * 1024;
/// Large enough that a one-line change is far below half of it, and over the inline limit.
const FILE_LEN: usize = 20 * MIB;
/// The hard gate of the spec: at most 2 × the changed bytes plus this much per save.
const SAVE_OVERHEAD_BYTES: u64 = 64 * 1024;
/// The kernel's usual write size.
const WRITE_BYTES: usize = 128 * 1024;
/// The row the rewrites change or insert next to: in the middle of the file.
const CHANGED_ROW: usize = 100_000;

fn row(index: usize) -> String {
    format!(
        "{index:08},item-{index:08},{:010}\n",
        index * 7919 % 1_000_003
    )
}

/// A CSV file of `FILE_LEN` bytes or a little more, one row per line.
fn csv() -> Vec<u8> {
    let mut out = Vec::with_capacity(FILE_LEN + 64);
    let mut index = 0;
    while out.len() < FILE_LEN {
        out.extend_from_slice(row(index).as_bytes());
        index += 1;
    }
    out
}

/// The byte offset where row `index` starts.
fn row_start(index: usize) -> usize {
    index * row(0).len()
}

/// `csv` with row `CHANGED_ROW` changed in place; also the changed line's length.
fn one_line_changed(base: &[u8]) -> (Vec<u8>, usize) {
    let mut out = base.to_vec();
    let line = format!("{CHANGED_ROW:08},CHANGED-{CHANGED_ROW:06},{:010}\n", 42);
    let at = row_start(CHANGED_ROW);
    out[at..at + line.len()].copy_from_slice(line.as_bytes());
    (out, line.len())
}

/// `csv` with a new line inserted before row `CHANGED_ROW`; also the line's length.
fn one_line_inserted(base: &[u8]) -> (Vec<u8>, usize) {
    let at = row_start(CHANGED_ROW);
    let line = b"99999999,an inserted row,0000000000\n";
    let mut out = base[..at].to_vec();
    out.extend_from_slice(line);
    out.extend_from_slice(&base[at..]);
    (out, line.len())
}

/// Seeds `/data.csv` through the API and reads it once through the mount, so every chunk of
/// its version is in the content cache.
async fn seeded_and_read(h: &Harness, base: &[u8]) {
    h.put("/data.csv", base.to_vec()).await;
    read_and_cache(h, base).await;
}

/// Reads `/data.csv` through the mount, checks it holds `expected`, and waits until the
/// read-ahead's chunks are stored.
async fn read_and_cache(h: &Harness, expected: &[u8]) {
    let read = h.read_file("/data.csv").await.unwrap();
    assert!(read == expected, "read back the file");
    wait_until("the read chunks are cached", || {
        h.core.chunk_fetches_in_flight() == 0
    })
    .await;
}

/// `O_TRUNC`, the new content written in kernel-sized pieces, `fsync`, close: an editor's
/// save. Returns the save's result.
async fn rewrite(h: &Harness, content: &[u8]) -> Result<(), mindmount_mount::errno::Errno> {
    let fh = open_truncated(h).await;
    write_all(h, fh, content).await;
    let saved = h.core.fsync(fh).await;
    h.core.release(fh).await;
    saved
}

async fn open_truncated(h: &Harness) -> Fh {
    let ino = h.ino("/data.csv").await;
    h.core.open(ino, truncate_mode()).await.unwrap().fh
}

async fn write_all(h: &Harness, fh: Fh, content: &[u8]) {
    for (index, piece) in content.chunks(WRITE_BYTES).enumerate() {
        h.core
            .write(
                fh,
                (index * WRITE_BYTES) as u64,
                Bytes::copy_from_slice(piece),
            )
            .await
            .unwrap();
    }
}

fn content_hash_hex(content: &[u8]) -> String {
    let mut hasher = ContentHasher::new();
    hasher.update(content);
    hasher.finish().0.to_hex()
}

/// The heads of the requests of `method` the proxy forwarded, in order.
fn heads_of(proxy: &Proxy, method: &str) -> Vec<String> {
    let prefix = format!("{method} ");
    proxy
        .request_heads()
        .into_iter()
        .filter(|head| head.starts_with(&prefix))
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

/// Counts of (`PATCH`, `PUT`) since `before`.
fn saves_since(h: &Harness, before: &mindmount_mount::remote::RequestCounts) -> (u64, u64) {
    let used = h.counts().since(before);
    (used[RequestKind::Patch], used[RequestKind::Put])
}

/// A rewrite with a small change, behind the proxy: one `PATCH` carrying the expected content
/// hash, and the bytes sent stay within the spec's gate for the changed line.
async fn assert_small_rewrite_delta(change: fn(&[u8]) -> (Vec<u8>, usize)) {
    let (h, proxy) = Harness::behind_proxy().await;
    let base = csv();
    seeded_and_read(&h, &base).await;
    let (model, line_len) = change(&base);
    let before = (h.counts(), proxy.client_bytes());
    rewrite(&h, &model).await.unwrap();
    h.settle().await;
    let sent = proxy.client_bytes() - before.1;
    assert_eq!(saves_since(&h, &before.0), (1, 0), "one delta");
    let patches = heads_of(&proxy, "patch");
    assert_eq!(patches.len(), 1, "{patches:#?}");
    assert_eq!(
        header(&patches[0], "x-mindmount-content-hash"),
        Some(content_hash_hex(&model).as_str())
    );
    assert!(
        sent < 2 * line_len as u64 + SAVE_OVERHEAD_BYTES,
        "sent {sent} bytes"
    );
    assert_same_bytes(&h.server_bytes("/data.csv").await, &model, "server");
}

#[tokio::test]
async fn a_rewrite_after_a_read_sends_a_small_delta() {
    assert_small_rewrite_delta(one_line_changed).await;
}

#[tokio::test]
async fn an_inserted_line_sends_a_small_delta() {
    assert_small_rewrite_delta(one_line_inserted).await;
}

/// The mount never downloads a base to diff it: a file not read through this mount is
/// rewritten with one full upload.
#[tokio::test]
async fn a_rewrite_without_a_cached_base_is_a_full_upload() {
    let h = Harness::new().await;
    let base = csv();
    h.put("/data.csv", base.clone()).await;
    let (model, _) = one_line_changed(&base);
    let before = h.counts();
    rewrite(&h, &model).await.unwrap();
    let used = h.counts().since(&before);
    assert_eq!(
        (
            used[RequestKind::Patch],
            used[RequestKind::Put],
            used[RequestKind::Range],
            used[RequestKind::Get]
        ),
        (0, 1, 0, 0),
        "{used}"
    );
    assert_same_bytes(&h.server_bytes("/data.csv").await, &model, "server");
}

/// Review focus: a chunk evicted between `O_TRUNC` and the signature's read of it cancels the
/// signature: the save is a full upload, never a delta against a partly read base.
#[tokio::test]
async fn an_evicted_chunk_cancels_the_signature() {
    let h = Harness::new().await;
    let base = csv();
    seeded_and_read(&h, &base).await;
    let meta = h.api().stat(&p("/data.csv")).await.unwrap();
    let (node_id, version) = (meta.node_id.unwrap(), meta.version.unwrap());
    let hold = h.core.hold_signature_at(1);
    let fh = open_truncated(&h).await;
    hold.entered().await;
    assert!(
        h.core.remove_cached_chunk(node_id, version, 1),
        "chunk 1 was cached"
    );
    hold.release();
    let (model, _) = one_line_changed(&base);
    write_all(&h, fh, &model).await;
    let before = h.counts();
    h.core.fsync(fh).await.unwrap();
    h.core.release(fh).await;
    assert_eq!(saves_since(&h, &before), (0, 1), "a full upload");
    assert_same_bytes(&h.server_bytes("/data.csv").await, &model, "server");
}

/// A diff that reaches half the file is stopped there: the save is a full upload. The same
/// mount first sends a small rewrite as a delta (the positive control), and the second
/// rewrite's signature is seen to start (the hold), so the full upload comes from the refused
/// diff, not from a missing signature.
#[tokio::test]
async fn a_rewrite_of_unrelated_content_is_a_full_upload() {
    let h = Harness::new().await;
    let base = csv();
    seeded_and_read(&h, &base).await;
    let (control, _) = one_line_changed(&base);
    let before = h.counts();
    rewrite(&h, &control).await.unwrap();
    assert_eq!(
        saves_since(&h, &before),
        (1, 0),
        "control: a small rewrite is a delta"
    );
    read_and_cache(&h, &control).await;
    let model: Vec<u8> = (0..FILE_LEN)
        .map(|i| u8::try_from((i * 31 + i / 4099) % 256).unwrap())
        .collect();
    let hold = h.core.hold_signature_at(0);
    let fh = open_truncated(&h).await;
    hold.entered().await;
    hold.release();
    write_all(&h, fh, &model).await;
    let before = h.counts();
    h.core.fsync(fh).await.unwrap();
    h.core.release(fh).await;
    assert_eq!(saves_since(&h, &before), (0, 1), "a full upload");
    assert_same_bytes(&h.server_bytes("/data.csv").await, &model, "server");
}

/// The answer to a retried rewrite delta carries another content hash than the retry sent
/// (the buffer changed after the lost attempt): the answered version becomes the base, and
/// the follow-up is one full upload with the expected hash, never an all-literal range delta.
#[tokio::test]
async fn a_replayed_rewrite_answer_is_followed_by_a_full_upload_with_the_hash() {
    let (h, proxy) = Harness::behind_proxy().await;
    let base = csv();
    seeded_and_read(&h, &base).await;
    let (mut model, _) = one_line_changed(&base);
    let fh = open_truncated(&h).await;
    write_all(&h, fh, &model).await;
    let lose = h.core.lose_answers(RequestKind::Patch);
    assert!(h.core.fsync(fh).await.is_err(), "the answer is lost");
    lose.release();
    let answered = h.api().stat(&p("/data.csv")).await.unwrap().etag.unwrap();
    let at = row_start(CHANGED_ROW + 1000);
    model[at..at + 4].copy_from_slice(b"MORE");
    h.core
        .write(fh, at as u64, Bytes::from_static(b"MORE"))
        .await
        .unwrap();
    let before = h.counts();
    assert_eq!(
        h.core.fsync(fh).await,
        Ok(()),
        "{}",
        h.core.error_log_text()
    );
    assert_eq!(
        saves_since(&h, &before),
        (1, 1),
        "the retried delta, then one full upload"
    );
    h.core.release(fh).await;
    let puts = heads_of(&proxy, "put");
    assert_eq!(puts.len(), 1, "{puts:#?}");
    assert_eq!(
        header(&puts[0], "x-mindmount-content-hash"),
        Some(content_hash_hex(&model).as_str())
    );
    assert_eq!(
        header(&puts[0], "if-match"),
        Some(answered.as_str().to_lowercase().as_str()),
        "on the answered version"
    );
    assert_same_bytes(&h.server_bytes("/data.csv").await, &model, "server");
}

/// A `422 content_mismatch` on a rewrite delta is a mount bug: logged with the base and the
/// expected hash, then the file is saved by one full upload on the same base, under a new key.
#[tokio::test]
async fn a_422_falls_back_to_a_full_upload_with_a_new_key() {
    let (h, proxy) = Harness::behind_proxy().await;
    let base = csv();
    seeded_and_read(&h, &base).await;
    let base_etag = h.api().stat(&p("/data.csv")).await.unwrap().etag.unwrap();
    let (model, _) = one_line_changed(&base);
    h.core.refuse_next(
        RequestKind::Patch,
        422,
        ApiError {
            code: ErrorCode::ContentMismatch,
            message: "the content does not have the expected content hash".into(),
            path: Some("/data.csv".into()),
            request_id: "test".into(),
            item_index: None,
        },
    );
    let before = h.counts();
    assert_eq!(rewrite(&h, &model).await, Ok(()));
    assert_eq!(
        saves_since(&h, &before),
        (1, 1),
        "the refused delta, then a full upload"
    );
    let log = h.core.error_log_text();
    assert!(log.contains("mount bug"), "{log}");
    assert!(log.contains(base_etag.as_str()), "names the base: {log}");
    let expected_hash = content_hash_hex(&model);
    assert!(log.contains(&expected_hash), "names the hash: {log}");
    let puts = heads_of(&proxy, "put");
    let put = puts.last().unwrap();
    assert_eq!(
        header(put, "if-match"),
        Some(base_etag.as_str().to_lowercase().as_str())
    );
    let key = header(put, "idempotency-key").unwrap();
    let refused_key = log
        .split("key=")
        .nth(1)
        .and_then(|rest| rest.split([' ', ')', ';', ',']).next())
        .unwrap();
    assert_ne!(key, refused_key, "a new key");
    assert_eq!(
        header(put, "x-mindmount-content-hash"),
        Some(expected_hash.as_str())
    );
    assert_same_bytes(&h.server_bytes("/data.csv").await, &model, "server");
}

/// A rewrite delta whose answer was lost is retried as a delta under its key, diffed again;
/// the replayed answer carries the hash the retry sent, so nothing more is saved.
#[tokio::test]
async fn a_lost_rewrite_answer_with_a_matching_hash_needs_no_extra_save() {
    let (h, proxy) = Harness::behind_proxy().await;
    let base = csv();
    seeded_and_read(&h, &base).await;
    let (model, _) = one_line_changed(&base);
    let fh = open_truncated(&h).await;
    write_all(&h, fh, &model).await;
    let lose = h.core.lose_answers(RequestKind::Patch);
    assert!(h.core.fsync(fh).await.is_err(), "the answer is lost");
    lose.release();
    let before = h.counts();
    assert_eq!(
        h.core.fsync(fh).await,
        Ok(()),
        "{}",
        h.core.error_log_text()
    );
    assert_eq!(saves_since(&h, &before), (1, 0), "only the retry");
    h.core.release(fh).await;
    h.settle().await;
    let patches = heads_of(&proxy, "patch");
    assert_eq!(patches.len(), 2, "{patches:#?}");
    let key = |at: usize| header(&patches[at], "idempotency-key").unwrap().to_owned();
    assert_eq!(key(1), key(0), "the retry reuses the key");
    let expected = content_hash_hex(&model);
    for patch in &patches {
        assert_eq!(
            header(patch, "x-mindmount-content-hash"),
            Some(expected.as_str())
        );
    }
    assert_same_bytes(&h.server_bytes("/data.csv").await, &model, "server");
}

/// Cache chunks whose size is not a multiple of the signature's block size still give the
/// signature of the whole base: the delta applies.
#[tokio::test]
async fn range_chunk_bytes_not_a_multiple_of_the_block_size() {
    let h = Harness::with_config(|config| config.range_chunk_bytes = 3 * MIB as u64 + 1).await;
    let base = csv();
    seeded_and_read(&h, &base).await;
    let (model, _) = one_line_inserted(&base);
    let before = h.counts();
    rewrite(&h, &model).await.unwrap();
    assert_eq!(saves_since(&h, &before), (1, 0), "one delta");
    assert_same_bytes(&h.server_bytes("/data.csv").await, &model, "server");
}
