//! The partial buffer (large-file writes spec, "The mount: one partial buffer"): opening for
//! writing fetches nothing, reads fill the holes they cover from the base version, and a full
//! upload fills every hole first (range deltas: `delta.rs`).

use crate::common;

use bytes::Bytes;
use common::{Harness, PAST_FRESHNESS, append_mode, write_mode};
use mindmount_mount::attr::ROOT_INO;
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;
use mindmount_mount::{OpenMode, SetAttr};

const MIB: usize = 1024 * 1024;

/// Three 1 MiB ranges of a pattern with no zero byte, so a zero read back is never a base
/// byte. Over the inline limit, so a save is a direct `PUT`; written through the API, so
/// never in the mount's content cache.
fn base_bytes() -> Vec<u8> {
    (0..3 * MIB)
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

#[tokio::test]
async fn opening_for_write_fetches_no_content() {
    let h = Harness::with_short_freshness().await;
    h.put("/f.bin", base_bytes()).await;
    let ino = h.ino("/f.bin").await;
    let modes = [
        ("r+", read_write()),
        ("w (no truncate)", write_mode()),
        ("a", append_mode()),
        (
            "a+",
            OpenMode {
                read: true,
                ..append_mode()
            },
        ),
    ];
    for (name, mode) in modes {
        // A stale record: the open makes its one metadata lookup.
        tokio::time::sleep(PAST_FRESHNESS).await;
        let before = h.counts();
        let opened = h.core.open(ino, mode).await.unwrap();
        let used = h.counts().since(&before);
        assert_eq!(
            (
                used[RequestKind::Stat],
                used[RequestKind::Get],
                used[RequestKind::Range]
            ),
            (1, 0, 0),
            "{name}: one metadata lookup, no content"
        );
        assert_eq!(used.total(), 1, "{name}: {used}");
        h.core.release(opened.fh).await;
    }
}

#[tokio::test]
async fn reads_fill_holes_and_never_overwrite_writes() {
    let h = Harness::new().await;
    let base = base_bytes();
    h.put("/f.bin", base.clone()).await;
    let ino = h.ino("/f.bin").await;
    let opened = h.core.open(ino, read_write()).await.unwrap();
    let at = (MIB + 10) as u64;
    h.core
        .write(opened.fh, at, Bytes::from_static(b"XYZ"))
        .await
        .unwrap();
    let before = h.counts();
    let read = h.core.read(opened.fh, at - 5, 16).await.unwrap();
    assert_eq!(
        h.counts().since(&before)[RequestKind::Range],
        1,
        "one range"
    );
    let mut expected = base.clone();
    expected[MIB + 10..MIB + 13].copy_from_slice(b"XYZ");
    let from = MIB + 5;
    assert_eq!(&read[..], &expected[from..from + 16], "the write survives");
    let again = h.counts();
    let read = h.core.read(opened.fh, at - 5, 16).await.unwrap();
    assert_eq!(&read[..], &expected[from..from + 16]);
    assert_eq!(
        h.counts().since(&again).total(),
        0,
        "a filled range is local"
    );
    h.core.fsync(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert!(h.server_bytes("/f.bin").await == expected, "saved whole");
}

/// Review focus: the bytes between a cut and a later write past it are zeros, never the
/// base's bytes that were there before the cut.
#[tokio::test]
async fn cut_then_regrow_saves_zeros_not_base_bytes() {
    let h = Harness::new().await;
    let base = base_bytes();
    h.put("/f.bin", base.clone()).await;
    let ino = h.ino("/f.bin").await;
    let opened = h.core.open(ino, read_write()).await.unwrap();
    let cut = 100;
    h.core
        .setattr(
            ino,
            Some(opened.fh),
            SetAttr {
                size: Some(cut),
                ..SetAttr::default()
            },
        )
        .await
        .unwrap();
    let regrow_at = 2 * MIB as u64;
    h.core
        .write(opened.fh, regrow_at, Bytes::from_static(b"END"))
        .await
        .unwrap();
    let mut expected = base[..100].to_vec();
    expected.resize(2 * MIB, 0);
    expected.extend_from_slice(b"END");
    let around_the_cut = h.core.read(opened.fh, 50, 100).await.unwrap();
    assert_eq!(&around_the_cut[..], &expected[50..150]);
    h.core.fsync(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert!(
        h.server_bytes("/f.bin").await == expected,
        "zeros, not base"
    );
}

/// Spec decision 3: a hole read pinned to a version another writer replaced fails, and the
/// write state is lost, as a rejected save's is.
#[tokio::test]
async fn a_hole_read_after_another_writer_is_estale_and_marks_lost() {
    let h = Harness::new().await;
    h.put("/f.bin", base_bytes()).await;
    let ino = h.ino("/f.bin").await;
    let opened = h.core.open(ino, read_write()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"mine"))
        .await
        .unwrap();
    h.put("/f.bin", "replaced elsewhere").await;
    assert_eq!(
        h.core.read(opened.fh, 2 * MIB as u64, 64).await,
        Err(Errno::ESTALE)
    );
    assert_eq!(
        h.core.read(opened.fh, 0, 4).await,
        Err(Errno::ESTALE),
        "the state is lost: even its written bytes"
    );
    assert_eq!(
        h.core.write(opened.fh, 4, Bytes::from_static(b"!")).await,
        Err(Errno::ESTALE)
    );
    assert!(h.core.error_log_text().contains("ESTALE"));
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/f.bin").await, b"replaced elsewhere");
}

#[tokio::test]
async fn truncate_of_a_closed_file_loads_nothing() {
    let h = Harness::new().await;
    h.put("/f.bin", base_bytes()).await;
    let ino = h.ino("/f.bin").await;
    let before = h.counts();
    h.core
        .setattr(
            ino,
            None,
            SetAttr {
                size: Some(0),
                ..SetAttr::default()
            },
        )
        .await
        .unwrap();
    let used = h.counts().since(&before);
    assert_eq!(
        (
            used[RequestKind::Get],
            used[RequestKind::Range],
            used[RequestKind::Put]
        ),
        (0, 0, 1),
        "one save, nothing read"
    );
    assert!(h.server_bytes("/f.bin").await.is_empty());
}

/// Spec "Accepted limitations": `>>` on a file within the inline limit fills its one hole and
/// saves the whole file through group commit.
#[tokio::test]
async fn small_file_append_saves_whole_through_group_commit() {
    let h = Harness::new().await;
    h.put("/log.txt", "a\n").await;
    let ino = h.ino("/log.txt").await;
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    h.core
        .write(opened.fh, 2, Bytes::from_static(b"b\n"))
        .await
        .unwrap();
    let before = h.counts();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    let used = h.counts().since(&before);
    assert_eq!(
        (
            used[RequestKind::Range],
            used[RequestKind::Batch],
            used[RequestKind::Put]
        ),
        (1, 1, 0),
        "its hole, then one batch"
    );
    assert_eq!(h.server_bytes("/log.txt").await, b"a\nb\n");
}

/// Mount spec, "Buffers belong to the inode": a handle on a file this mount unlinks keeps
/// reading it, its holes included (they are fetched before the name goes).
#[tokio::test]
async fn an_unlinked_files_handle_still_reads_its_holes() {
    let h = Harness::new().await;
    let base = base_bytes();
    h.put("/f.bin", base.clone()).await;
    let ino = h.ino("/f.bin").await;
    let opened = h.core.open(ino, read_write()).await.unwrap();
    h.core.unlink(ROOT_INO, "f.bin").await.unwrap();
    h.settle().await;
    assert!(h.server_lacks("/f.bin").await);
    let at = 2 * MIB;
    let read = h.core.read(opened.fh, at as u64, 64).await.unwrap();
    assert_eq!(&read[..], &base[at..at + 64]);
    h.core.release(opened.fh).await;
}

/// The same for a file another one is renamed over (an editor's save of its temp file).
#[tokio::test]
async fn a_replaced_files_handle_still_reads_its_holes() {
    let h = Harness::new().await;
    let base = base_bytes();
    h.put("/f.bin", base.clone()).await;
    let ino = h.ino("/f.bin").await;
    let opened = h.core.open(ino, read_write()).await.unwrap();
    h.write_file("/f.bin.tmp", b"new content").await.unwrap();
    h.core
        .rename(ROOT_INO, "f.bin.tmp", ROOT_INO, "f.bin", false)
        .await
        .unwrap();
    h.settle().await;
    let at = 2 * MIB;
    let read = h.core.read(opened.fh, at as u64, 64).await.unwrap();
    assert_eq!(&read[..], &base[at..at + 64]);
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"still mine"))
        .await
        .expect("the state is not lost");
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/f.bin").await, b"new content");
}

/// A hole of a version the content cache holds whole is filled from it, with no request.
#[tokio::test]
async fn a_hole_of_a_cached_version_is_read_without_a_request() {
    let h = Harness::new().await;
    h.put("/small.txt", "cached content").await;
    assert_eq!(h.read_file("/small.txt").await.unwrap(), b"cached content");
    let ino = h.ino("/small.txt").await;
    let opened = h.core.open(ino, read_write()).await.unwrap();
    let before = h.counts();
    let read = h.core.read(opened.fh, 0, 64).await.unwrap();
    assert_eq!(&read[..], b"cached content");
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Range], used[RequestKind::Get]), (0, 0));
    h.core.release(opened.fh).await;
}

/// A close queues a small file's save with its holes already filled: the hole read runs in
/// the close, before anything is queued, so the batch sender reads nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flush_fills_the_holes_before_queueing() {
    let h = Harness::new().await;
    h.put("/log.txt", "a\n").await;
    let ino = h.ino("/log.txt").await;
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    h.core
        .write(opened.fh, 2, Bytes::from_static(b"b\n"))
        .await
        .unwrap();
    let hold = h.core.hold_requests(RequestKind::Range);
    let flush = tokio::spawn({
        let core = h.core.clone();
        async move { core.flush(opened.fh).await }
    });
    hold.entered().await;
    let status = h.status_text().await;
    assert!(
        status.contains("queued: 0\nbatch in flight: 0\n"),
        "the hole is read before the save is queued: {status}"
    );
    hold.release();
    flush.await.unwrap().unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/log.txt").await, b"a\nb\n");
}

/// A close of a file whose base was replaced fails at the hole read, before queueing.
#[tokio::test]
async fn a_flush_of_a_replaced_base_is_estale() {
    let h = Harness::new().await;
    h.put("/log.txt", "a\n").await;
    let ino = h.ino("/log.txt").await;
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    h.core
        .write(opened.fh, 2, Bytes::from_static(b"b\n"))
        .await
        .unwrap();
    h.put("/log.txt", "replaced\n").await;
    assert_eq!(h.core.flush(opened.fh).await, Err(Errno::ESTALE));
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/log.txt").await, b"replaced\n");
}

/// Nothing can read an unlinked file's buffer through write-only handles (an orphan is never
/// saved), so its holes are not fetched: `rm` of a log a daemon appends to downloads nothing.
#[tokio::test]
async fn unlinking_a_file_open_only_for_writing_fetches_nothing() {
    let h = Harness::new().await;
    for (name, mode) in [("append", append_mode()), ("write-only", write_mode())] {
        h.put("/f.bin", base_bytes()).await;
        let ino = h.ino("/f.bin").await;
        let opened = h.core.open(ino, mode).await.unwrap();
        h.core
            .write(opened.fh, 3 * MIB as u64, Bytes::from_static(b"tail"))
            .await
            .unwrap();
        let before = h.counts();
        h.core.unlink(ROOT_INO, "f.bin").await.unwrap();
        h.settle().await;
        assert_eq!(h.counts().since(&before)[RequestKind::Range], 0, "{name}");
        h.core.release(opened.fh).await;
    }
}

/// A read-only handle that reads through the write state of a write-only writer keeps reading
/// the unlinked file, its holes included.
#[tokio::test]
async fn a_reader_of_a_write_only_writers_buffer_still_reads_after_unlink() {
    let h = Harness::new().await;
    let base = base_bytes();
    h.put("/f.bin", base.clone()).await;
    let ino = h.ino("/f.bin").await;
    let writer = h.core.open(ino, write_mode()).await.unwrap();
    let reader = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    h.core.unlink(ROOT_INO, "f.bin").await.unwrap();
    h.settle().await;
    let at = 2 * MIB;
    let read = h.core.read(reader.fh, at as u64, 64).await.unwrap();
    assert_eq!(&read[..], &base[at..at + 64]);
    h.core.release(reader.fh).await;
    h.core.release(writer.fh).await;
}
