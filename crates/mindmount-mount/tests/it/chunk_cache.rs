//! The chunk cache (chunked-storage spec, "6. The mount"): a file over `whole_file_max_bytes`
//! is cached by (chunk id, 1 MiB range). Its manifest is fetched at the first range or hole
//! read, never at open; a range of a chunk another mount did not change is not fetched again;
//! and this mount's own saves leave the ranges they fully hold cached.

use crate::common;

use std::time::Duration;

use bytes::Bytes;
use common::{Harness, PAST_FRESHNESS, p, short_freshness, wait_until, write_mode};
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;
use mindmount_mount::{OpenMode, RANGE_BYTES, RANGES_PER_CHUNK};
use mindmount_proto::content_hash::BLOCK_BYTES;
use mindmount_proto::types::Manifest;

const MIB: usize = 1024 * 1024;
/// Three chunks: over `whole_file_max_bytes` (8 MiB), so read by ranges.
const FILE_LEN: usize = 12 * MIB;
/// Inside chunk 1 (bytes 4 MiB to 8 MiB), away from its edges.
const IN_CHUNK_1: usize = 5 * MIB + 100;
/// How long a test waits for a request it holds to arrive.
const ARRIVAL_LIMIT: Duration = Duration::from_secs(5);

/// A pattern with no zero byte, so a zero read back is never a file byte.
fn content(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from(i % 251 + 1).unwrap() ^ seed)
        .collect()
}

fn read_write() -> OpenMode {
    OpenMode {
        read: true,
        write: true,
        ..OpenMode::default()
    }
}

/// The file's manifest as the server holds it now, fetched through the API (not counted).
async fn server_manifest(h: &Harness, path: &str) -> Manifest {
    let etag = h.api().stat(&p(path)).await.unwrap().etag.unwrap();
    h.api().manifest(&p(path), &etag).await.unwrap()
}

/// Every (chunk id, range index) of `manifest`.
fn ranges_of(manifest: &Manifest) -> Vec<(uuid::Uuid, u8)> {
    let mut ranges = Vec::new();
    for (index, chunk) in manifest.chunks.iter().enumerate() {
        let start = index as u64 * BLOCK_BYTES;
        let len = (manifest.size - start).min(BLOCK_BYTES);
        for range in 0..len.div_ceil(RANGE_BYTES) {
            ranges.push((chunk.id, u8::try_from(range).unwrap()));
        }
    }
    ranges
}

/// Waits until the range fetches the reads started have stored their ranges.
async fn ranges_settled(h: &Harness) {
    wait_until("the fetched ranges are cached", || {
        h.core.range_fetches_in_flight() == 0
    })
    .await;
}

/// `w` without truncation, one write at `at`, close (flush, release), and the save sent and
/// answered.
async fn write_through(h: &Harness, path: &str, at: usize, data: &[u8]) {
    let ino = h.ino(path).await;
    let before = h.api().stat(&p(path)).await.unwrap().etag;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, at as u64, Bytes::copy_from_slice(data))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    let after = h.api().stat(&p(path)).await.unwrap().etag;
    assert_ne!(before, after, "the save made a new version");
}

#[tokio::test]
async fn opening_a_large_file_fetches_nothing() {
    let h = Harness::new().await;
    h.put("/big.bin", content(FILE_LEN, 0)).await;
    let ino = h.ino("/big.bin").await;
    let before = h.counts();
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let spent = h.counts().since(&before);
    assert_eq!(spent.total(), 0, "{spent}");
    h.core.release(opened.fh).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_read_fetches_the_manifest_once() {
    let h = Harness::new().await;
    let data = content(FILE_LEN, 1);
    h.put("/big.bin", data.clone()).await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let before = h.counts();
    let hold = h.core.hold_requests(RequestKind::Manifest);
    let mut reads = tokio::task::JoinSet::new();
    for at in [0, IN_CHUNK_1, 9 * MIB] {
        let (core, fh) = (h.core.clone(), opened.fh);
        reads.spawn(async move { (at, core.read(fh, at as u64, 4096).await) });
    }
    tokio::time::timeout(ARRIVAL_LIMIT, hold.entered())
        .await
        .expect("a manifest request");
    tokio::time::sleep(Duration::from_millis(100)).await;
    hold.release();
    while let Some(joined) = reads.join_next().await {
        let (at, read) = joined.unwrap();
        assert_eq!(&read.unwrap()[..], &data[at..at + 4096]);
    }
    h.core.release(opened.fh).await;
    let again = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    h.core.read(again.fh, 11 * MIB as u64, 4096).await.unwrap();
    h.core.release(again.fh).await;
    assert_eq!(
        h.counts().since(&before)[RequestKind::Manifest],
        1,
        "one manifest for the version, joined by every read and kept for the next open"
    );
}

#[tokio::test]
async fn a_second_mount_fetches_only_changed_ranges() {
    let a = Harness::with_config(short_freshness).await;
    let mut model = content(FILE_LEN, 2);
    a.put("/big.bin", model.clone()).await;
    assert_eq!(a.read_file("/big.bin").await.unwrap(), model);
    ranges_settled(&a).await;

    let b = a.second_mount();
    let line = vec![b'B'; 4096];
    write_through(&b, "/big.bin", IN_CHUNK_1, &line).await;
    model[IN_CHUNK_1..IN_CHUNK_1 + line.len()].copy_from_slice(&line);

    tokio::time::sleep(PAST_FRESHNESS).await;
    let before = a.counts();
    assert!(
        a.read_file("/big.bin").await.unwrap() == model,
        "bytes equal"
    );
    ranges_settled(&a).await;
    let spent = a.counts().since(&before);
    assert_eq!(
        (spent[RequestKind::Manifest], spent[RequestKind::Range]),
        (1, RANGES_PER_CHUNK),
        "the new version's manifest and the ranges of its new chunk 1, no others: {spent}"
    );
}

#[tokio::test]
async fn a_version_change_drops_the_kernel_copy() {
    let a = Harness::with_config(short_freshness).await;
    a.put("/big.bin", content(FILE_LEN, 3)).await;
    let ino = a.ino("/big.bin").await;
    a.read_file("/big.bin").await.unwrap();
    let dropped_before = a.notifier.invalidated_inodes().len();

    let b = a.second_mount();
    write_through(&b, "/big.bin", IN_CHUNK_1, b"changed").await;

    tokio::time::sleep(PAST_FRESHNESS).await;
    let opened = a.core.open(ino, OpenMode::read_only()).await.unwrap();
    assert!(
        !opened.keep_cache,
        "the kernel's pages are of the old version"
    );
    assert!(
        a.notifier.invalidated_inodes()[dropped_before..].contains(&ino),
        "the kernel's attributes are dropped"
    );
    a.core.release(opened.fh).await;
}

#[tokio::test]
async fn own_save_warms_the_cache() {
    let h = Harness::new().await;
    let data = content(FILE_LEN, 4);
    h.write_file("/big.bin", &data).await.unwrap();
    h.settle().await;
    let manifest = server_manifest(&h, "/big.bin").await;
    wait_until("the saved ranges are cached", || {
        ranges_of(&manifest)
            .iter()
            .all(|(chunk, index)| h.core.range_is_cached(*chunk, *index))
    })
    .await;

    let before = h.counts();
    assert!(
        h.read_file("/big.bin").await.unwrap() == data,
        "bytes equal"
    );
    let spent = h.counts().since(&before);
    assert_eq!(
        (
            spent[RequestKind::Manifest],
            spent[RequestKind::Range],
            spent[RequestKind::Get]
        ),
        (0, 0, 0),
        "the save's manifest and ranges serve the read: {spent}"
    );
}

/// A range the save holds only partly (a 4 KiB write) is cached when the rest of it is base
/// bytes this mount holds in its cache; a range it holds nothing of is not.
#[tokio::test]
async fn own_save_warms_a_range_from_written_and_cached_base_bytes() {
    let h = Harness::with_config(short_freshness).await;
    let mut model = content(FILE_LEN, 5);
    h.put("/big.bin", model.clone()).await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    h.core
        .read(opened.fh, IN_CHUNK_1 as u64, 4096)
        .await
        .unwrap();
    h.core.release(opened.fh).await;
    ranges_settled(&h).await;

    let line = vec![b'W'; 4096];
    write_through(&h, "/big.bin", IN_CHUNK_1, &line).await;
    model[IN_CHUNK_1..IN_CHUNK_1 + line.len()].copy_from_slice(&line);
    let manifest = server_manifest(&h, "/big.bin").await;
    let new_chunk = manifest.chunks[1].id;
    let written = u8::try_from((IN_CHUNK_1 as u64 % BLOCK_BYTES) / RANGE_BYTES).unwrap();
    wait_until("the written range is cached", || {
        h.core.range_is_cached(new_chunk, written)
    })
    .await;
    let unread = (written + 1) % u8::try_from(RANGES_PER_CHUNK).unwrap();
    assert!(
        !h.core.range_is_cached(new_chunk, unread),
        "a range of only unread base bytes is not cached"
    );

    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let before = h.counts();
    let read = h
        .core
        .read(opened.fh, IN_CHUNK_1 as u64 - 10, 4096 + 20)
        .await
        .unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(&read[..], &model[IN_CHUNK_1 - 10..IN_CHUNK_1 + 4096 + 10]);
    let spent = h.counts().since(&before);
    assert_eq!(spent[RequestKind::Range], 0, "{spent}");
}

#[tokio::test]
async fn an_r_plus_open_fetches_nothing_and_its_first_hole_read_fetches_the_manifest() {
    let h = Harness::new().await;
    let data = content(FILE_LEN, 6);
    h.put("/big.bin", data.clone()).await;
    let ino = h.ino("/big.bin").await;
    let before = h.counts();
    let opened = h.core.open(ino, read_write()).await.unwrap();
    assert_eq!(h.counts().since(&before).total(), 0, "the open is free");

    let first = h.core.read(opened.fh, IN_CHUNK_1 as u64, 16).await.unwrap();
    assert_eq!(&first[..], &data[IN_CHUNK_1..IN_CHUNK_1 + 16]);
    let second = h.core.read(opened.fh, 9 * MIB as u64, 16).await.unwrap();
    assert_eq!(&second[..], &data[9 * MIB..9 * MIB + 16]);
    let spent = h.counts().since(&before);
    assert_eq!(
        (spent[RequestKind::Manifest], spent[RequestKind::Range]),
        (1, 2),
        "one manifest, one range per hole read: {spent}"
    );
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn a_manifest_with_another_chunk_bytes_fails_with_eio() {
    let h = Harness::new().await;
    h.put("/big.bin", content(FILE_LEN, 7)).await;
    let mut manifest = server_manifest(&h, "/big.bin").await;
    manifest.chunk_bytes = BLOCK_BYTES / 2;
    h.core.replace_next_manifest(manifest);
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    assert_eq!(h.core.read(opened.fh, 0, 4096).await, Err(Errno::EIO));
    h.core.release(opened.fh).await;
    let log = h.core.error_log_text();
    assert_eq!(
        log.lines()
            .filter(|line| line.contains("chunk_bytes"))
            .count(),
        1,
        "one line: {log}"
    );
    assert_eq!(h.counts()[RequestKind::Range], 0, "no range is read");
}
