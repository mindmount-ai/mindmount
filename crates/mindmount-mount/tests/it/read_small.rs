use crate::common;
use crate::read_large::pattern;

use std::time::Duration;

use common::{Harness, PAST_FRESHNESS, p, short_freshness};
use mindmount_mount::OpenMode;
use mindmount_mount::attr::STATUS_FILE_INO;
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;

#[tokio::test]
async fn reads_a_small_file() {
    let h = Harness::new().await;
    h.put("/a.txt", "hello world").await;
    assert_eq!(h.read_file("/a.txt").await.unwrap(), b"hello world");
}

#[tokio::test]
async fn a_second_open_within_freshness_sends_no_request_and_keeps_the_page_cache() {
    let h = Harness::new().await;
    h.put("/a.txt", "hello").await;
    h.read_file("/a.txt").await.unwrap();
    let ino = h.ino("/a.txt").await;
    let before = h.counts();
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    assert_eq!(h.counts().since(&before).total(), 0);
    assert!(opened.keep_cache);
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn after_freshness_a_lookup_refreshes_the_record_so_open_sends_no_request() {
    let h = Harness::with_short_freshness().await;
    h.put("/a.txt", "hello").await;
    h.read_file("/a.txt").await.unwrap();
    tokio::time::sleep(PAST_FRESHNESS).await;
    let ino = h.ino("/a.txt").await; // lookup refreshes the record (1 stat)
    let before = h.counts();
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    assert_eq!(
        h.counts().since(&before).total(),
        0,
        "fresh record + cached version"
    );
    assert!(opened.keep_cache);
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn a_stale_record_at_open_costs_one_stat_and_reuses_the_cached_copy() {
    let h = Harness::with_short_freshness().await;
    h.put("/a.txt", "hello").await;
    let ino = h.ino("/a.txt").await;
    h.read_file("/a.txt").await.unwrap();
    let cached = h.cached_content_files();
    tokio::time::sleep(PAST_FRESHNESS).await;
    let before = h.counts();
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let spent = h.counts().since(&before);
    assert_eq!(
        (
            spent[RequestKind::Stat],
            spent[RequestKind::Get],
            spent.total()
        ),
        (1, 0, 1),
        "one stat, no content GET"
    );
    assert!(opened.keep_cache);
    assert_eq!(
        &h.core.read(opened.fh, 0, 4096).await.unwrap()[..],
        b"hello"
    );
    assert_eq!(
        h.cached_content_files(),
        cached,
        "unchanged: the cached copy is served, not rewritten"
    );
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn a_cached_file_grown_past_the_whole_file_limit_downloads_no_body_at_open() {
    const WHOLE_FILE_MAX_BYTES: u64 = 16;
    let h = Harness::with_config(|config| {
        config.whole_file_max_bytes = WHOLE_FILE_MAX_BYTES;
        short_freshness(config);
    })
    .await;
    h.put("/a.txt", "small").await;
    let ino = h.ino("/a.txt").await;
    h.read_file("/a.txt").await.unwrap();
    h.put(
        "/a.txt",
        "x".repeat(4 * usize::try_from(WHOLE_FILE_MAX_BYTES).unwrap()),
    )
    .await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    let before = h.counts();
    let opened = h.core.open(ino, OpenMode::read_only()).await;
    let spent = h.counts().since(&before);
    assert_eq!(
        (spent[RequestKind::Stat], spent[RequestKind::Get]),
        (1, 0),
        "a stat, no content GET"
    );
    let opened = opened.expect("a ranged handle");
    let head = h.core.read(opened.fh, 0, 4).await.unwrap();
    assert_eq!(&head[..], b"xxxx");
    assert_eq!(
        h.counts().since(&before)[RequestKind::Range],
        1,
        "read by range"
    );
    h.core.release(opened.fh).await;
}

/// The record (with an ETag) still says 8 KiB, fresh, while the server holds 1 MiB: the
/// whole `GET` pinned to the recorded version answers `412`, and the open re-runs the size
/// decision on a fresh `stat`. (A record without an ETag still opens whole, with no
/// `If-Match`; the tests above cover that path.)
#[tokio::test]
async fn a_file_that_grew_after_its_record_opens_by_ranges() {
    let h = Harness::with_config(|config| {
        config.whole_file_max_bytes = 64 * 1024;
        config.metadata_freshness = Duration::from_secs(60);
    })
    .await;
    h.put("/g", vec![b'g'; 8 * 1024]).await;
    let ino = h.ino("/g").await; // records 8 KiB
    let grown = pattern(1024 * 1024, 5);
    h.put("/g", grown.clone()).await;
    let before = h.counts();
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let read = h.core.read(opened.fh, 512 * 1024, 4 * 1024).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(read, grown[512 * 1024..516 * 1024]);
    assert!(
        !h.cached_content_files()
            .iter()
            .any(|(name, _)| name.ends_with("-whole")),
        "the grown file was not downloaded whole"
    );
    assert!(h.counts().since(&before)[RequestKind::Range] > 0);
    assert!(
        h.notifier.invalidated_inodes().contains(&ino),
        "the kernel re-reads the size"
    );
}

#[tokio::test]
async fn a_404_at_open_invalidates_the_record() {
    let h = Harness::new().await;
    h.put("/a.txt", "hello").await;
    let ino = h.ino("/a.txt").await; // fresh record, content not cached
    h.api().delete(&p("/a.txt")).await.unwrap();
    let opened = h.core.open(ino, OpenMode::read_only()).await;
    assert_eq!(opened, Err(Errno::ENOENT));
    let before = h.counts();
    assert_eq!(h.core.getattr(ino).await, Err(Errno::ENOENT));
    assert_eq!(
        h.counts().since(&before)[RequestKind::Stat],
        1,
        "the record was dropped, so getattr asks the server"
    );
}

#[tokio::test]
async fn a_first_open_that_fetches_a_newer_version_drops_the_kernels_size() {
    let h = Harness::new().await;
    h.put("/a.txt", "old").await;
    let ino = h.ino("/a.txt").await; // the kernel now holds the old size
    h.put("/a.txt", "a much longer new version").await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    assert!(
        h.notifier.invalidated_inodes().contains(&ino),
        "a reader must not see the new bytes cut to the old size"
    );
    let bytes = h.core.read(opened.fh, 0, 4096).await.unwrap();
    assert_eq!(&bytes[..], b"a much longer new version");
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn a_remote_change_drops_the_kernel_copy_and_reads_whole_new_content() {
    let h = Harness::with_short_freshness().await;
    h.put("/a.txt", "old").await;
    let ino = h.ino("/a.txt").await;
    h.read_file("/a.txt").await.unwrap();
    h.put("/a.txt", "a much longer new version").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    assert!(!opened.keep_cache);
    assert!(
        h.notifier.invalidated_inodes().contains(&ino),
        "kernel attributes dropped"
    );
    let bytes = h.core.read(opened.fh, 0, 4096).await.unwrap();
    assert_eq!(
        &bytes[..],
        b"a much longer new version",
        "never cut to the old size"
    );
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn status_files_are_read_with_direct_io() {
    let h = Harness::new().await;
    let opened = h
        .core
        .open(STATUS_FILE_INO, OpenMode::read_only())
        .await
        .unwrap();
    assert!(opened.direct_io);
    let text = h.core.read(opened.fh, 0, 4096).await.unwrap();
    assert!(String::from_utf8_lossy(&text).contains("root: /"));
    h.core.release(opened.fh).await;
}
