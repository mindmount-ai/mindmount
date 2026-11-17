//! Whole-file `copy_file_range` (chunked-storage spec, "6. The mount"): a call that covers the
//! whole file is one copy request by reference, with no bytes written; every other call is
//! `EOPNOTSUPP`, so the kernel copies through read and write.

use crate::common;

use std::time::{Duration, Instant};

use bytes::Bytes;
use common::proxy::Mode;
use common::{Harness, p, truncate_mode, wait_until};
use mindmount_mount::OpenMode;
use mindmount_mount::attr::{Fh, Ino, ROOT_INO};
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::{RequestCounts, RequestKind};
use mindmount_proto::error::{ApiError, ErrorCode};
use mindmount_proto::ids::Version;

const MIB: usize = 1024 * 1024;
/// Three chunks, over `whole_file_max_bytes` (8 MiB): read by ranges.
const LARGE_LEN: usize = 9 * MIB + 100;
/// The `len` the kernel sends for `cp` over the 32-bit request: `u32::MAX` rounded down to
/// the page size.
const CP_LEN: u64 = 0xFFFF_F000;
/// A group-commit window that never ends during a test: only a wait sends the queue.
const NO_WINDOW_END: Duration = Duration::from_secs(60);
/// How long a test waits for one copy call before it fails.
const COPY_LIMIT: Duration = Duration::from_secs(30);
/// How long a test waits for the feed before it fails.
const FEED_LIMIT: Duration = Duration::from_secs(10);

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

/// An open file: its inode and handle.
#[derive(Clone, Copy)]
struct Open {
    ino: Ino,
    fh: Fh,
}

/// `cp`'s source: opened read-only.
async fn open_source(h: &Harness, path: &str) -> Open {
    let ino = h.ino(path).await;
    let fh = h.core.open(ino, OpenMode::read_only()).await.unwrap().fh;
    Open { ino, fh }
}

/// `cp`'s destination at a new path: `O_WRONLY|O_CREAT|O_TRUNC`, a local file not saved yet.
async fn create_dest(h: &Harness, path: &str) -> Open {
    let (parent, name) = h.parent_and_name(path).await;
    let (entry, opened) = h.core.create(parent, &name, truncate_mode()).await.unwrap();
    Open {
        ino: entry.attr.ino,
        fh: opened.fh,
    }
}

/// `cp`'s call: from offset 0 to offset 0, for far more than the file holds.
async fn copy_whole(h: &Harness, source: Open, dest: Open) -> Result<u32, Errno> {
    copy_at(h, source, 0, dest, 0, CP_LEN).await
}

async fn copy_at(
    h: &Harness,
    source: Open,
    off_in: u64,
    dest: Open,
    off_out: u64,
    len: u64,
) -> Result<u32, Errno> {
    let call = h.core.copy_file_range(
        source.ino, source.fh, off_in, dest.ino, dest.fh, off_out, len,
    );
    tokio::time::timeout(COPY_LIMIT, call)
        .await
        .expect("the copy call returns")
}

/// `cp`'s close of both files, and the mount's queue sent and answered.
async fn close_both(h: &Harness, source: Open, dest: Open) {
    h.core.flush(dest.fh).await.unwrap();
    h.core.release(dest.fh).await;
    h.core.release(source.fh).await;
    h.settle().await;
}

/// Requests since `before` that carry file bytes: puts, deltas and batches.
fn bodies_sent(h: &Harness, before: &RequestCounts) -> u64 {
    let used = h.counts().since(before);
    used[RequestKind::Put] + used[RequestKind::Patch] + used[RequestKind::Batch]
}

fn not_found() -> ApiError {
    ApiError {
        code: ErrorCode::NotFound,
        message: "not found".into(),
        path: Some("/src".into()),
        request_id: "test".into(),
        item_index: None,
    }
}

#[tokio::test]
async fn a_whole_file_copy_is_one_request_and_writes_nothing() {
    let h = Harness::new().await;
    let bytes = content(LARGE_LEN, 0);
    h.put("/src", bytes.clone()).await;
    // Read once: its ranges are cached by chunk id, which the copy shares.
    assert_eq!(h.read_file("/src").await.unwrap(), bytes);
    wait_until("the fetched ranges are cached", || {
        h.core.range_fetches_in_flight() == 0
    })
    .await;
    let source = open_source(&h, "/src").await;
    let dest = create_dest(&h, "/dst").await;

    let before = h.counts();
    assert_eq!(
        copy_whole(&h, source, dest).await,
        Ok(u32::try_from(LARGE_LEN).unwrap())
    );
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Copy], used.total()), (1, 1), "{used:?}");
    let attr = h.core.getattr(dest.ino).await.unwrap().attr;
    assert_eq!(attr.size, LARGE_LEN as u64);

    close_both(&h, source, dest).await;
    assert_eq!(
        h.counts().since(&before).total(),
        1,
        "its write state is clean: the close saves nothing"
    );
    let record = h.api().stat(&p("/dst")).await.unwrap();
    assert_eq!(
        record.version,
        Some(Version::new(1)),
        "the copy is its only version"
    );
    assert_eq!(h.server_bytes("/dst").await, bytes);

    let before_read = h.counts();
    assert_eq!(h.read_file("/dst").await.unwrap(), bytes);
    let used = h.counts().since(&before_read);
    assert_eq!(
        (
            used[RequestKind::Manifest],
            used[RequestKind::Range],
            used[RequestKind::Get]
        ),
        (0, 0, 0),
        "the copy's manifest is kept and its ranges are the source's: {used:?}"
    );
}

/// Plan review focus: `cp` to a new path creates a local file (`O_CREAT|O_TRUNC`) whose save
/// is left to its release; that release must not upload an empty file over the copy.
#[tokio::test]
async fn cp_to_a_new_path_then_release_keeps_the_copy() {
    let h = Harness::new().await;
    h.put("/src", "small source").await;
    let source = open_source(&h, "/src").await;
    let dest = create_dest(&h, "/dst").await;

    let before = h.counts();
    assert_eq!(copy_whole(&h, source, dest).await, Ok(12));
    close_both(&h, source, dest).await;

    assert_eq!(h.server_bytes("/dst").await, b"small source");
    assert_eq!(bodies_sent(&h, &before), 0, "no request with a body");
    assert_eq!(h.counts().since(&before)[RequestKind::Copy], 1);
    assert!(h.status_text().await.contains("queued: 0\n"));
    assert_eq!(h.read_file("/dst").await.unwrap(), b"small source");
}

#[tokio::test]
async fn cp_over_an_existing_file_with_a_pending_truncate_copies() {
    let h = Harness::new().await;
    h.put("/src", "new content").await;
    h.put("/dst", "old content, longer than the new").await;
    let source = open_source(&h, "/src").await;
    let ino = h.ino("/dst").await;
    let fh = h.core.open(ino, truncate_mode()).await.unwrap().fh;
    let dest = Open { ino, fh };

    let before = h.counts();
    assert_eq!(copy_whole(&h, source, dest).await, Ok(11));
    close_both(&h, source, dest).await;

    assert_eq!(h.server_bytes("/dst").await, b"new content");
    let record = h.api().stat(&p("/dst")).await.unwrap();
    assert_eq!(
        record.version,
        Some(Version::new(2)),
        "the copy replaced version 1"
    );
    assert_eq!(
        bodies_sent(&h, &before),
        0,
        "the pending truncate is dropped"
    );
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "{}",
        h.core.error_log_text()
    );
}

#[tokio::test]
async fn a_source_with_unsaved_edits_is_saved_first() {
    let h = Harness::new().await;
    h.put("/src", "original").await;
    let ino = h.ino("/src").await;
    let fh = h.core.open(ino, read_write()).await.unwrap().fh;
    h.core
        .write(fh, 0, Bytes::from_static(b"EDITED"))
        .await
        .unwrap();
    let source = Open { ino, fh };
    let dest = create_dest(&h, "/dst").await;

    assert_eq!(copy_whole(&h, source, dest).await, Ok(8));
    assert_eq!(h.server_bytes("/src").await, b"EDITEDal", "saved first");
    assert_eq!(h.server_bytes("/dst").await, b"EDITEDal");

    h.core.flush(source.fh).await.unwrap();
    close_both(&h, source, dest).await;
    assert_eq!(h.server_bytes("/dst").await, b"EDITEDal");
}

#[tokio::test]
async fn a_copy_waits_for_a_queued_delete_of_the_destination() {
    let h = Harness::with_config(|config| config.group_commit_window = NO_WINDOW_END).await;
    h.put("/src", "copied").await;
    h.put("/dst", "deleted first").await;
    h.ino("/dst").await;
    h.core.unlink(ROOT_INO, "dst").await.unwrap();
    assert!(!h.server_lacks("/dst").await, "the delete is still queued");
    let source = open_source(&h, "/src").await;
    let dest = create_dest(&h, "/dst").await;

    assert_eq!(copy_whole(&h, source, dest).await, Ok(6));
    close_both(&h, source, dest).await;

    assert_eq!(h.server_bytes("/dst").await, b"copied");
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "{}",
        h.core.error_log_text()
    );
}

/// `touch dst; cp src dst`: the empty create is still queued when `cp` truncates and copies.
#[tokio::test]
async fn a_copy_waits_for_a_queued_create_of_the_destination() {
    let h = Harness::with_config(|config| config.group_commit_window = NO_WINDOW_END).await;
    h.put("/src", "copied").await;
    let touched = create_dest(&h, "/dst").await;
    h.core.flush(touched.fh).await.unwrap();
    h.core.release(touched.fh).await;
    assert!(h.status_text().await.contains("queued: 1\n"));
    let source = open_source(&h, "/src").await;
    let fh = h.core.open(touched.ino, truncate_mode()).await.unwrap().fh;
    let dest = Open {
        ino: touched.ino,
        fh,
    };

    assert_eq!(copy_whole(&h, source, dest).await, Ok(6));
    close_both(&h, source, dest).await;

    assert_eq!(h.server_bytes("/dst").await, b"copied");
    let record = h.api().stat(&p("/dst")).await.unwrap();
    assert_eq!(
        record.version,
        Some(Version::new(2)),
        "the empty create, then the copy"
    );
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "{}",
        h.core.error_log_text()
    );
}

#[tokio::test]
async fn a_non_zero_offset_is_eopnotsupp() {
    let h = Harness::new().await;
    h.put("/src", "source").await;
    let source = open_source(&h, "/src").await;
    let dest = create_dest(&h, "/dst").await;

    let before = h.counts();
    assert_eq!(
        copy_at(&h, source, 1, dest, 0, CP_LEN).await,
        Err(Errno::EOPNOTSUPP)
    );
    assert_eq!(
        copy_at(&h, source, 0, dest, 1, CP_LEN).await,
        Err(Errno::EOPNOTSUPP)
    );
    assert_eq!(h.counts().since(&before).total(), 0, "nothing sent");
}

#[tokio::test]
async fn a_short_len_is_eopnotsupp() {
    let h = Harness::new().await;
    h.put("/src", "source").await;
    let source = open_source(&h, "/src").await;
    let dest = create_dest(&h, "/dst").await;

    let before = h.counts();
    assert_eq!(
        copy_at(&h, source, 0, dest, 0, 5).await,
        Err(Errno::EOPNOTSUPP),
        "one byte short of the source's 6"
    );
    assert_eq!(h.counts().since(&before).total(), 0, "nothing sent");
}

#[tokio::test]
async fn a_destination_with_written_bytes_is_eopnotsupp() {
    let h = Harness::new().await;
    h.put("/src", "source").await;
    let source = open_source(&h, "/src").await;
    let dest = create_dest(&h, "/dst").await;
    h.core
        .write(dest.fh, 0, Bytes::from_static(b"x"))
        .await
        .unwrap();

    let before = h.counts();
    assert_eq!(copy_whole(&h, source, dest).await, Err(Errno::EOPNOTSUPP));
    assert_eq!(h.counts().since(&before).total(), 0, "nothing sent");
}

/// A refused copy leaves the destination as it was: the kernel then copies through read
/// and write, and that save lands as any other.
#[tokio::test]
async fn a_failed_copy_request_is_eopnotsupp() {
    let h = Harness::new().await;
    h.put("/src", "version 1").await;
    let source = open_source(&h, "/src").await;
    h.put("/src", "version 2").await;
    let dest = create_dest(&h, "/dst").await;

    let before = h.counts();
    assert_eq!(
        copy_whole(&h, source, dest).await,
        Err(Errno::EOPNOTSUPP),
        "the source changed since it was opened: 412"
    );
    h.core.refuse_next(RequestKind::Copy, 404, not_found());
    assert_eq!(
        copy_whole(&h, source, dest).await,
        Err(Errno::EOPNOTSUPP),
        "the source is gone: 404"
    );
    assert_eq!(h.counts().since(&before)[RequestKind::Copy], 2);
    assert!(h.server_lacks("/dst").await);

    // The kernel's own copy, through read and write.
    h.core
        .write(dest.fh, 0, Bytes::from_static(b"version 1"))
        .await
        .unwrap();
    close_both(&h, source, dest).await;
    assert_eq!(h.server_bytes("/dst").await, b"version 1");
}

/// Spec "Subscribing": the handler uses the source's and the destination's folders, as open,
/// read and write do, also for a call it refuses.
#[tokio::test]
async fn the_handler_uses_both_folders() {
    let h = Harness::new().await;
    let _feed = h.core.start_feed();
    let deadline = Instant::now() + FEED_LIMIT;
    // A folder used before the feed's first cursor waits apart, with no state to read.
    while !h.status_text().await.contains("feed: connected\n") {
        assert!(Instant::now() < deadline, "timed out waiting for the feed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.put("/a/src", "source").await;
    h.put("/b/other", "keeps /b on the server").await;
    let source = open_source(&h, "/a/src").await;
    let dest = create_dest(&h, "/b/dst").await;
    // `create` itself uses no folder: a lookup in /b does.
    h.ino("/b/other").await;
    let last_use = |folder: &str| h.core.feed_folder(&p(folder)).map(|feed| feed.last_use);
    while last_use("/a").is_none() || last_use("/b").is_none() {
        assert!(Instant::now() < deadline, "timed out waiting for the feed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (a_before, b_before) = (last_use("/a").unwrap(), last_use("/b").unwrap());
    tokio::time::sleep(Duration::from_millis(20)).await;

    assert_eq!(
        copy_at(&h, source, 1, dest, 0, CP_LEN).await,
        Err(Errno::EOPNOTSUPP)
    );
    assert!(last_use("/a").unwrap() > a_before, "the source's folder");
    assert!(
        last_use("/b").unwrap() > b_before,
        "the destination's folder"
    );
}

fn unavailable() -> ApiError {
    ApiError {
        code: ErrorCode::Unavailable,
        message: "unavailable".into(),
        path: Some("/dst".into()),
        request_id: "test".into(),
        item_index: None,
    }
}

/// The errors file has a failed-save line about `path`.
fn has_save_line(h: &Harness, path: &str) -> bool {
    h.core
        .error_log_text()
        .lines()
        .any(|line| line.contains(" save ") && line.contains(path))
}

/// `cp`'s close of both files after a failed copy (its close may report the failure), and
/// the mount's queue sent and answered.
async fn close_after_failure(h: &Harness, source: Open, dest: Open) {
    let _ = h.core.flush(dest.fh).await;
    h.core.release(dest.fh).await;
    h.core.release(source.fh).await;
    h.settle().await;
}

/// A copy whose answer never arrived may be on the server: `EOPNOTSUPP` would claim nothing
/// was copied and let the kernel's own copy save over it. The call fails as a save does,
/// and the destination's close and release upload nothing.
#[tokio::test]
async fn an_unknown_copy_outcome_is_eio_and_release_saves_nothing() {
    let h = Harness::new().await;
    h.put("/src", "source").await;
    let source = open_source(&h, "/src").await;
    let dest = create_dest(&h, "/dst").await;

    // Answered without being sent: as the client's last retry would see it.
    h.core.refuse_next(RequestKind::Copy, 503, unavailable());
    let before = h.counts();
    assert_eq!(copy_whole(&h, source, dest).await, Err(Errno::EIO));
    assert!(has_save_line(&h, "/dst"), "{}", h.core.error_log_text());
    close_after_failure(&h, source, dest).await;

    assert_eq!(bodies_sent(&h, &before), 0, "nothing saved over the copy");
    assert!(h.server_lacks("/dst").await);
    assert_eq!(h.try_ino("/dst").await, Ok(None), "stat matches the server");
}

/// The copy landed and its answer was lost on the way back: the server's copy stays, and
/// the mount shows it.
#[tokio::test]
async fn a_lost_copy_answer_keeps_what_landed() {
    let (h, proxy) = Harness::behind_proxy().await;
    h.put("/src", "source").await;
    let source = open_source(&h, "/src").await;
    let dest = create_dest(&h, "/dst").await;

    proxy.set(Mode::DropResponse);
    let before = h.counts();
    let answer = copy_whole(&h, source, dest).await;
    proxy.set(Mode::Pass);
    assert!(
        matches!(answer, Err(Errno::EIO | Errno::ETIMEDOUT)),
        "{answer:?}"
    );
    assert!(has_save_line(&h, "/dst"), "{}", h.core.error_log_text());
    close_after_failure(&h, source, dest).await;

    assert_eq!(bodies_sent(&h, &before), 0, "nothing saved over the copy");
    assert_eq!(h.server_bytes("/dst").await, b"source");
    let ino = h.ino("/dst").await;
    assert_eq!(
        h.core.getattr(ino).await.unwrap().attr.size,
        6,
        "stat matches the server"
    );
}

/// A `2xx` whose body is not the copy's answer: the copy landed, so it is not `EOPNOTSUPP`.
/// (The proxy answers without forwarding, so only the mount's side is shown.)
#[tokio::test]
async fn a_copy_answer_that_cannot_be_read_is_eio() {
    let (h, proxy) = Harness::behind_proxy().await;
    h.put("/src", "source").await;
    let source = open_source(&h, "/src").await;
    let dest = create_dest(&h, "/dst").await;

    proxy.set(Mode::Answer(mindmount_client::reqwest::StatusCode::OK));
    let before = h.counts();
    let answer = copy_whole(&h, source, dest).await;
    proxy.set(Mode::Pass);
    assert_eq!(answer, Err(Errno::EIO));
    assert!(has_save_line(&h, "/dst"), "{}", h.core.error_log_text());
    close_after_failure(&h, source, dest).await;
    assert_eq!(bodies_sent(&h, &before), 0, "nothing saved over the copy");
}
