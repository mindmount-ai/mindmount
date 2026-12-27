use crate::common;

use std::time::Duration;

use common::{Harness, PAST_FRESHNESS, short_freshness};
use mindmount_mount::attr::ROOT_INO;
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;
use mindmount_mount::{MountConfig, OpenMode, RANGE_BYTES};

const MIB: usize = 1024 * 1024;
const RANGE_U32: u32 = 1024 * 1024;
const RANGE: u64 = RANGE_BYTES;
/// Three chunks of four ranges: room for a read-ahead window past two ranges read.
const FILE_LEN: usize = 12 * MIB;
/// The two ranges a sequential test reads, then the default read-ahead window of four.
const READ_AND_WINDOW: u64 = 2 + 4;

pub(crate) fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from(i % 251).unwrap() ^ seed)
        .collect()
}

fn large_config(c: &mut MountConfig) {
    c.whole_file_max_bytes = MIB as u64;
}

async fn large_harness() -> Harness {
    Harness::with_config(large_config).await
}

fn index(offset: u64) -> usize {
    usize::try_from(offset).unwrap()
}

#[tokio::test]
async fn opening_a_large_file_fetches_nothing_and_head_reads_one_range() {
    let h = large_harness().await;
    let data = pattern(FILE_LEN, 0);
    h.put("/big.bin", data.clone()).await;
    let ino = h.ino("/big.bin").await;
    let before = h.counts();
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    assert_eq!(h.counts().since(&before).total(), 0);
    let head = h.core.read(opened.fh, 0, 4096).await.unwrap();
    assert_eq!(&head[..], &data[..4096]);
    assert_eq!(h.counts().since(&before)[RequestKind::Range], 1);
    h.core.release(opened.fh).await;
}

/// A reader of a large file is not cut off when the file is renamed over another: ranges not
/// read yet are asked for with the version it opened, and so are those of reads in flight.
#[tokio::test]
async fn a_large_file_is_read_on_after_it_is_renamed_over_another() {
    let h = large_harness().await;
    let data = pattern(FILE_LEN, 5);
    h.put("/new.bin", data.clone()).await;
    h.put("/big.bin", pattern(FILE_LEN, 6)).await;
    let ino = h.ino("/new.bin").await;
    let fh = h.core.open(ino, OpenMode::read_only()).await.unwrap().fh;
    // Two reads in sequence start the read-ahead.
    let mut read = Vec::new();
    for at in [0, RANGE] {
        read.extend_from_slice(&h.core.read(fh, at, RANGE_U32).await.unwrap());
    }
    let (renamed, during) = tokio::join!(
        h.core
            .rename(ROOT_INO, "new.bin", ROOT_INO, "big.bin", false),
        h.core.read(fh, 2 * RANGE, RANGE_U32),
    );
    renamed.unwrap();
    read.extend_from_slice(&during.unwrap());
    while read.len() < FILE_LEN {
        let next = h.core.read(fh, read.len() as u64, RANGE_U32).await.unwrap();
        assert!(!next.is_empty(), "cut off at {}", read.len());
        read.extend_from_slice(&next);
    }
    assert!(read == data);
    h.core.release(fh).await;

    let before = h.counts();
    assert!(h.read_file("/big.bin").await.unwrap() == data);
    let used = h.counts().since(&before);
    assert_eq!(
        used[RequestKind::Range],
        0,
        "its ranges are cached: {used:?}"
    );
}

#[tokio::test]
async fn tail_reads_only_the_last_range() {
    let h = large_harness().await;
    let data = pattern(FILE_LEN, 1);
    h.put("/big.bin", data.clone()).await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let before = h.counts();
    let offset = data.len() as u64 - 4096;
    let tail = h.core.read(opened.fh, offset, 4096).await.unwrap();
    assert_eq!(&tail[..], &data[data.len() - 4096..]);
    assert_eq!(h.counts().since(&before)[RequestKind::Range], 1);
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn sequential_reads_fetch_the_next_range_ahead() {
    let h = large_harness().await;
    let data = pattern(FILE_LEN, 2);
    h.put("/big.bin", data.clone()).await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let opened_at = h.counts();
    h.core.read(opened.fh, 0, RANGE_U32).await.unwrap();
    h.core.read(opened.fh, RANGE, RANGE_U32).await.unwrap();
    h.wait_for_read_ahead(&opened_at, READ_AND_WINDOW).await;
    let before = h.counts();
    let third = h.core.read(opened.fh, 2 * RANGE, RANGE_U32).await.unwrap();
    assert_eq!(&third[..], &data[index(2 * RANGE)..index(3 * RANGE)]);
    assert_eq!(
        h.counts().since(&before)[RequestKind::Range],
        0,
        "served from read-ahead"
    );
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn sequential_reads_keep_a_window_of_ranges_ahead() {
    let h = large_harness().await;
    let data = pattern(FILE_LEN, 8);
    h.put("/big.bin", data.clone()).await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let before = h.counts();
    h.core.read(opened.fh, 0, RANGE_U32).await.unwrap();
    h.core.read(opened.fh, RANGE, RANGE_U32).await.unwrap();
    h.wait_for_read_ahead(&before, READ_AND_WINDOW).await;
    assert_eq!(
        h.counts().since(&before)[RequestKind::Range],
        READ_AND_WINDOW,
        "the two ranges read, then the default window of four ahead"
    );
    let mut offset = 2 * RANGE;
    while offset < data.len() as u64 {
        let piece = h.core.read(opened.fh, offset, RANGE_U32).await.unwrap();
        assert_eq!(&piece[..], &data[index(offset)..index(offset + RANGE)]);
        offset += RANGE;
    }
    h.wait_for_read_ahead(&before, data.len() as u64 / RANGE)
        .await;
    assert_eq!(
        h.counts().since(&before)[RequestKind::Range],
        data.len() as u64 / RANGE,
        "each range once, nothing past the end"
    );
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn a_range_fetch_whose_readers_all_gave_up_is_forgotten() {
    let h = large_harness().await;
    h.put("/big.bin", pattern(FILE_LEN, 9)).await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let hold = h.core.hold_requests(RequestKind::Range);
    let (core, fh) = (h.core.clone(), opened.fh);
    let read = tokio::spawn(async move { core.read(fh, 0, 4096).await });
    hold.entered().await;
    read.abort();
    let _ = read.await;
    assert_eq!(h.core.range_fetches_in_flight(), 0);
    hold.release();
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn a_failed_read_ahead_nobody_reads_is_not_an_error() {
    let h = large_harness().await;
    h.put("/big.bin", pattern(FILE_LEN, 10)).await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let before = h.counts();
    h.core.read(opened.fh, 0, RANGE_U32).await.unwrap();
    h.core.read(opened.fh, RANGE, RANGE_U32).await.unwrap();
    h.wait_for_read_ahead(&before, READ_AND_WINDOW).await; // ranges 2..=5 are read ahead
    h.put("/big.bin", pattern(FILE_LEN, 11)).await;
    // Served from the read-ahead; its own read-ahead (range 6) now fails with a 412.
    h.core.read(opened.fh, 2 * RANGE, RANGE_U32).await.unwrap();
    // On this current-thread runtime the read-ahead task runs to its end in the poll that
    // settles its fetch, so anything it would log is logged by the time the wait returns.
    h.wait_for_read_ahead(&before, READ_AND_WINDOW + 1).await;
    let log = h.core.error_log_text();
    assert!(log.is_empty(), "no read failed: {log}");
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn a_remote_save_between_ranges_fails_the_read_instead_of_mixing_versions() {
    let h = Harness::with_config(|c| {
        large_config(c);
        short_freshness(c);
    })
    .await;
    h.put("/big.bin", pattern(FILE_LEN, 3)).await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    h.core.read(opened.fh, 0, 4096).await.unwrap();
    h.put("/big.bin", pattern(FILE_LEN, 4)).await;
    assert_eq!(
        h.core.read(opened.fh, 3 * RANGE, 4096).await,
        Err(Errno::ESTALE)
    );
    assert!(h.core.error_log_text().contains("ESTALE"));
    h.core.release(opened.fh).await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    assert_eq!(h.read_file("/big.bin").await.unwrap(), pattern(FILE_LEN, 4));
}

#[tokio::test]
async fn a_read_spanning_ranges_and_past_eof_is_clamped() {
    let h = large_harness().await;
    let data = pattern(3 * MIB + 1000, 5); // the tail is a range of its own
    h.put("/big.bin", data.clone()).await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let span = h.core.read(opened.fh, RANGE - 10, 20).await.unwrap();
    assert_eq!(&span[..], &data[index(RANGE) - 10..index(RANGE) + 10]);
    let before = h.counts();
    let end = h
        .core
        .read(opened.fh, data.len() as u64 - 10, 4096)
        .await
        .unwrap();
    assert_eq!(&end[..], &data[data.len() - 10..]);
    let at_eof = h
        .core
        .read(opened.fh, data.len() as u64, 4096)
        .await
        .unwrap();
    assert!(at_eof.is_empty());
    assert_eq!(
        h.counts().since(&before)[RequestKind::Range],
        1,
        "EOF read sends no request"
    );
    h.core.release(opened.fh).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_reads_of_one_range_send_one_request() {
    let h = large_harness().await;
    let data = pattern(FILE_LEN, 6);
    h.put("/big.bin", data.clone()).await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let hold = h.core.hold_requests(RequestKind::Range);
    let before = h.counts();
    let mut reads = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let (core, fh) = (h.core.clone(), opened.fh);
        reads.spawn(async move { core.read(fh, 0, 4096).await });
    }
    hold.entered().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    hold.release();
    while let Some(joined) = reads.join_next().await {
        assert_eq!(&joined.unwrap().unwrap()[..], &data[..4096]);
    }
    assert_eq!(
        h.counts().since(&before)[RequestKind::Range],
        1,
        "one fetch, joined by every read"
    );
    h.core.release(opened.fh).await;
}

/// The kernel reads in pieces smaller than a range, several in flight at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sequential_read_with_reads_in_flight_fetches_each_range_once() {
    let h = large_harness().await;
    let data = pattern(FILE_LEN, 7);
    h.put("/big.bin", data.clone()).await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let before = h.counts();
    let piece_size = 64 * 1024u32;
    let piece = u64::from(piece_size);
    let in_flight = 4u64;
    let mut out = vec![0u8; data.len()];
    let mut offset = 0u64;
    while offset < data.len() as u64 {
        let mut reads = tokio::task::JoinSet::new();
        for n in 0..in_flight {
            let (core, fh, at) = (h.core.clone(), opened.fh, offset + n * piece);
            reads.spawn(async move { (at, core.read(fh, at, piece_size).await.unwrap()) });
        }
        while let Some(joined) = reads.join_next().await {
            let (at, bytes) = joined.unwrap();
            out[index(at)..index(at) + bytes.len()].copy_from_slice(&bytes);
        }
        offset += in_flight * piece;
    }
    let ranges = data.len() as u64 / RANGE;
    h.wait_for_read_ahead(&before, ranges).await;
    assert_eq!(out, data);
    assert_eq!(
        h.counts().since(&before)[RequestKind::Range],
        ranges,
        "one request per range"
    );
    h.core.release(opened.fh).await;
}
