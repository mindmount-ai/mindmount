//! `>>` and other appends, through the partial buffer: the open fetches nothing; a small file
//! is saved whole through group commit, a large one as a range delta of the new bytes.

use crate::common;

use std::time::Duration;

use bytes::Bytes;
use common::proxy::Mode;
use common::{Harness, PAST_FRESHNESS, append_mode, write_mode};
use mindmount_mount::OpenMode;
use mindmount_mount::attr::Fh;
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;
use mindmount_proto::DEFAULT_INLINE_MAX_BYTES;

fn csv(rows: usize) -> Vec<u8> {
    (0..rows)
        .flat_map(|i| format!("{i},value-{i}\n").into_bytes())
        .collect()
}

/// A file over the inline limit: its saves are direct `PUT`s, not batch items.
fn over_the_inline_limit() -> Vec<u8> {
    vec![b'.'; DEFAULT_INLINE_MAX_BYTES + 1]
}

fn append_and_read() -> OpenMode {
    OpenMode {
        read: true,
        ..append_mode()
    }
}

/// `printf 'row\n' >> big.csv`: the kernel passes offset = current size.
async fn append_line(h: &Harness, path: &str, line: &[u8]) -> Result<(), Errno> {
    let ino = h.ino(path).await;
    let size = h.core.getattr(ino).await?.attr.size;
    let opened = h.core.open(ino, append_mode()).await?;
    let result = async {
        h.core
            .write(opened.fh, size, Bytes::copy_from_slice(line))
            .await?;
        h.core.flush(opened.fh).await
    }
    .await;
    h.core.release(opened.fh).await;
    result
}

/// Spec "Saving": an append to a large file is a range delta: one `COPY` of the base and the
/// new line, nothing read.
#[tokio::test]
async fn an_append_to_a_large_file_is_a_delta_that_reads_nothing() {
    let h = Harness::new().await;
    let data = csv(200_000); // ~3 MB, blob-stored
    h.put("/big.csv", data.clone()).await;
    let before = h.counts();
    append_line(&h, "/big.csv", b"new,row\n").await.unwrap();
    let used = h.counts().since(&before);
    assert_eq!(
        (
            used[RequestKind::Range],
            used[RequestKind::Get],
            used[RequestKind::Put],
            used[RequestKind::Patch]
        ),
        (0, 0, 0, 1),
        "one delta, no hole read"
    );
    let mut expected = data;
    expected.extend_from_slice(b"new,row\n");
    assert_eq!(h.server_bytes("/big.csv").await, expected);
}

#[tokio::test]
async fn two_appends_in_one_open_are_one_save() {
    let h = Harness::new().await;
    h.put("/log.txt", "a\n").await;
    let ino = h.ino("/log.txt").await;
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    h.core
        .write(opened.fh, 2, Bytes::from_static(b"b\n"))
        .await
        .unwrap();
    h.core
        .write(opened.fh, 4, Bytes::from_static(b"c\n"))
        .await
        .unwrap();
    let before = h.counts();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(h.counts().since(&before)[RequestKind::Batch], 1);
    assert_eq!(h.server_bytes("/log.txt").await, b"a\nb\nc\n");
}

#[tokio::test]
async fn appends_after_an_fsync_continue_from_the_new_version() {
    let h = Harness::new().await;
    h.put("/log.txt", "a\n").await;
    let ino = h.ino("/log.txt").await;
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    h.core
        .write(opened.fh, 2, Bytes::from_static(b"b\n"))
        .await
        .unwrap();
    h.core.fsync(opened.fh).await.unwrap();
    h.core
        .write(opened.fh, 4, Bytes::from_static(b"c\n"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/log.txt").await, b"a\nb\nc\n");
}

#[tokio::test]
async fn an_append_to_a_file_changed_elsewhere_is_rejected() {
    let h = Harness::with_short_freshness().await;
    h.put("/log.txt", "a\n").await;
    h.read_file("/log.txt").await.unwrap();
    h.put("/log.txt", "rewritten\n").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    assert_eq!(
        append_line(&h, "/log.txt", b"b\n").await,
        Err(Errno::ESTALE)
    );
    assert_eq!(h.server_bytes("/log.txt").await, b"rewritten\n");
}

#[tokio::test]
async fn appending_to_a_new_file_creates_it() {
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/new.log").await;
    let (_, opened) = h.core.create(root, &name, append_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"first\n"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/new.log").await, b"first\n");
}

#[tokio::test]
async fn reading_through_an_append_handle_fills_its_holes() {
    let h = Harness::new().await;
    h.put("/log.txt", "a\n").await;
    let ino = h.ino("/log.txt").await;
    let opened = h.core.open(ino, append_and_read()).await.unwrap();
    h.core
        .write(opened.fh, 2, Bytes::from_static(b"b\n"))
        .await
        .unwrap();
    assert_eq!(
        &h.core.read(opened.fh, 0, 100).await.unwrap()[..],
        b"a\nb\n"
    );
    let before = h.counts();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    let used = h.counts().since(&before);
    assert_eq!(
        (used[RequestKind::Batch], used[RequestKind::Range]),
        (1, 0),
        "a whole-file save, its hole already filled"
    );
    assert_eq!(h.server_bytes("/log.txt").await, b"a\nb\n");
}

/// Appends to a file over the inline limit, then loses the save's answer: the flush reports
/// it, since the save is a range delta sent directly, not a batch item. The handle reads the
/// file first and checks it.
async fn lose_an_append_save(h: &Harness, proxy: &common::proxy::Proxy) -> (Vec<u8>, Fh) {
    let base = over_the_inline_limit();
    h.put("/log.txt", base.clone()).await;
    let ino = h.ino("/log.txt").await;
    let opened = h.core.open(ino, append_and_read()).await.unwrap();
    let len = u32::try_from(base.len()).unwrap();
    assert!(h.core.read(opened.fh, 0, len).await.unwrap() == base);
    h.core
        .write(opened.fh, base.len() as u64, Bytes::from_static(b"b\n"))
        .await
        .unwrap();
    proxy.set(Mode::DropResponse);
    assert_eq!(h.core.flush(opened.fh).await, Err(Errno::EIO));
    proxy.set(Mode::Pass);
    (base, opened.fh)
}

/// Concurrency model rule 4: the lost delta is sent again as a delta with its key (the server
/// replays it), then the changes go up once more as a delta with a new key (spec "Lost
/// answer").
#[tokio::test]
async fn a_lost_append_save_is_replayed_once_and_later_bytes_follow() {
    let (h, proxy) = Harness::behind_proxy().await;
    let (base, fh) = lose_an_append_save(&h, &proxy).await;
    h.core
        .write(fh, base.len() as u64 + 2, Bytes::from_static(b"c\n"))
        .await
        .unwrap();
    let before = h.counts();
    h.core.fsync(fh).await.unwrap();
    let used = h.counts().since(&before);
    assert_eq!(
        (used[RequestKind::Patch], used[RequestKind::Put]),
        (2, 0),
        "the replay, then the newer content"
    );
    h.core.release(fh).await;
    let mut expected = base;
    expected.extend_from_slice(b"b\nc\n");
    assert!(
        h.server_bytes("/log.txt").await == expected,
        "b\\n is on the server exactly once"
    );
    assert!(!h.core.error_log_text().contains("ESTALE"));
}

/// No bytes are written after the lost flush: the fsync's retry is answered with the lost
/// save's result, and the delta that follows (a range delta carries no content hash, so the
/// mount cannot tell that answer from a fresh one) writes the same bytes again.
#[tokio::test]
async fn a_lost_append_save_is_replayed_not_applied_twice() {
    let (h, proxy) = Harness::behind_proxy().await;
    let (base, fh) = lose_an_append_save(&h, &proxy).await;
    let before = h.counts();
    h.core.fsync(fh).await.unwrap();
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Patch], used[RequestKind::Put]), (2, 0));
    h.core.release(fh).await;
    let mut expected = base;
    expected.extend_from_slice(b"b\n");
    assert!(h.server_bytes("/log.txt").await == expected);
    assert!(!h.core.error_log_text().contains("ESTALE"));
}

/// An `O_RDWR` open joins the state of a save whose answer was lost without a request, and
/// reads the buffer as it is; the next save settles it.
#[tokio::test]
async fn an_rdwr_open_after_a_lost_append_save_joins_without_a_request() {
    let (h, proxy) = Harness::behind_proxy().await;
    let (base, append) = lose_an_append_save(&h, &proxy).await;
    let ino = h.ino("/log.txt").await;
    let before = h.counts();
    let rdwr = OpenMode {
        read: true,
        write: true,
        ..OpenMode::default()
    };
    let opened = h.core.open(ino, rdwr).await.unwrap();
    let tail_at = base.len() as u64 - 1;
    assert_eq!(
        h.core.read(opened.fh, tail_at, 64).await.unwrap(),
        &b".b\n"[..]
    );
    assert_eq!(h.counts().since(&before).total(), 0);
    h.core.fsync(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.core.release(append).await;
    let mut expected = base;
    expected.extend_from_slice(b"b\n");
    assert!(h.server_bytes("/log.txt").await == expected);
    assert!(!h.core.error_log_text().contains("ESTALE"));
}

/// An open that waits behind a handle's failing hole read must not join the state that
/// failure marked lost: it starts from the server's current content.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_open_waiting_on_a_state_that_becomes_lost_starts_afresh() {
    let h = Harness::new().await;
    h.put("/f.txt", "a\n").await;
    let ino = h.ino("/f.txt").await;
    let appender = h.core.open(ino, append_and_read()).await.unwrap();
    h.core
        .write(appender.fh, 2, Bytes::from_static(b"b\n"))
        .await
        .unwrap();
    h.put("/f.txt", "rewritten\n").await;
    // The read fetches the appender's hole from the old version: its first request, for the
    // version's manifest, is held mid-fetch.
    let hold = h.core.hold_requests(RequestKind::Manifest);
    let reader = tokio::spawn({
        let core = h.core.clone();
        async move { core.read(appender.fh, 0, 64).await }
    });
    tokio::time::timeout(Duration::from_secs(5), hold.entered())
        .await
        .expect("the hole read's manifest request");
    // Readable: it saves over the version it shows, the current one.
    let read_write = OpenMode {
        read: true,
        ..write_mode()
    };
    let opener = tokio::spawn({
        let core = h.core.clone();
        async move { core.open(ino, read_write).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!opener.is_finished(), "the open waits for the state's lock");
    hold.release();
    assert_eq!(reader.await.unwrap(), Err(Errno::ESTALE));
    let fresh = opener.await.unwrap().unwrap();
    h.core
        .write(fresh.fh, 0, Bytes::from_static(b"R"))
        .await
        .unwrap();
    h.core.flush(fresh.fh).await.unwrap();
    h.core.release(fresh.fh).await;
    h.core.release(appender.fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/f.txt").await, b"Rewritten\n");
}

#[tokio::test]
async fn an_append_handle_that_seeks_saves_the_whole_file() {
    let h = Harness::new().await;
    h.put("/f.txt", "hello\n").await;
    let ino = h.ino("/f.txt").await;
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    h.core
        .write(opened.fh, 6, Bytes::from_static(b"world\n"))
        .await
        .unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"J"))
        .await
        .unwrap();
    let before = h.counts();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Batch], used[RequestKind::Put]), (1, 0));
    assert_eq!(h.server_bytes("/f.txt").await, b"Jello\nworld\n");
}

#[tokio::test]
async fn reading_a_file_being_appended_to_fills_its_holes() {
    let h = Harness::new().await;
    h.put("/f.txt", "hello\n").await;
    let ino = h.ino("/f.txt").await;
    let appender = h.core.open(ino, append_mode()).await.unwrap();
    h.core
        .write(appender.fh, 6, Bytes::from_static(b"world\n"))
        .await
        .unwrap();
    let reader = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    assert_eq!(
        &h.core.read(reader.fh, 0, 100).await.unwrap()[..],
        b"hello\nworld\n"
    );
    h.core.release(reader.fh).await;
    h.core.flush(appender.fh).await.unwrap();
    h.core.release(appender.fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/f.txt").await, b"hello\nworld\n");
}
