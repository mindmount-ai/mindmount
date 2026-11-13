//! Group commit: saves after `close` wait in a queue and reach the server in batches (spec
//! "Mount: group commit").

use crate::common;

use std::time::Duration;

use bytes::Bytes;
use common::proxy::Mode;
use common::{Harness, append_mode, p, write_mode};
use mindmount_client::reqwest::StatusCode;
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;
use mindmount_mount::{OpenMode, SetAttr};
use mindmount_proto::DEFAULT_INLINE_MAX_BYTES;
use mindmount_proto::ids::Version;

/// Files closed together in `many_closes_become_one_batch`.
const FILES_CLOSED_TOGETHER: usize = 20;
/// Longer than any test runs: the queue goes only when a test sends it.
const NO_WINDOW_END: Duration = Duration::from_secs(60);
/// `wait_for_status` checks every `STATUS_POLL`, up to `STATUS_POLLS` times.
const STATUS_POLL: Duration = Duration::from_millis(10);
const STATUS_POLLS: usize = 500;

#[tokio::test]
async fn a_save_while_its_previous_save_is_in_flight_uses_the_new_etag() {
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.write_file("/f.txt", b"one").await.unwrap();
    proxy.set(Mode::Hold);
    let core = h.core.clone();
    let first = tokio::spawn(async move { core.send_queue_and_wait().await });
    wait_for_status(&h, "batch in flight: 1\n").await;
    h.write_file("/f.txt", b"two").await.unwrap();
    proxy.set(Mode::Pass);
    first.await.unwrap().unwrap();
    h.settle().await;
    assert_eq!(h.server_bytes("/f.txt").await, b"two");
    let record = h.api().stat(&p("/f.txt")).await.unwrap();
    assert_eq!(record.version, Some(Version::new(2)), "two saves, one file");
    assert_eq!(h.core.error_log_text(), "", "no save was rejected");
}

#[tokio::test]
async fn a_batch_that_fails_as_a_whole_is_the_waiters_error() {
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.write_file("/f.txt", b"one").await.unwrap();
    proxy.set(Mode::Answer(StatusCode::SERVICE_UNAVAILABLE));
    assert_eq!(h.core.send_queue_and_wait().await, Err(Errno::EIO));
    assert!(
        h.core.error_log_text().contains("save /f.txt EIO"),
        "{}",
        h.core.error_log_text()
    );
}

/// Waits until the status file shows `line`.
async fn wait_for_status(h: &Harness, line: &str) {
    for _ in 0..STATUS_POLLS {
        if h.status_text().await.contains(line) {
            return;
        }
        tokio::time::sleep(STATUS_POLL).await;
    }
    panic!(
        "the status never showed {line:?}: {}",
        h.status_text().await
    );
}

#[tokio::test]
async fn the_work_folder_is_removed_when_the_core_drops() {
    let h = Harness::new().await;
    h.write_file("/f.txt", b"saved").await.unwrap();
    h.settle().await;
    assert_eq!(h.server_bytes("/f.txt").await, b"saved");
    let work_dir = h.core.work_dir().to_owned();
    drop(h.core);
    common::wait_until("the work folder to go", || !work_dir.exists()).await;
}

#[tokio::test]
async fn close_returns_before_the_save_and_the_mount_reads_the_buffer() {
    let h = Harness::new().await;
    let hold = h.core.hold_requests(RequestKind::Batch);
    h.write_file("/f.txt", b"queued").await.unwrap();
    assert!(h.server_lacks("/f.txt").await, "close does not wait");
    assert_eq!(h.read_file("/f.txt").await.unwrap(), b"queued");
    let ino = h.ino("/f.txt").await;
    assert_eq!(h.core.getattr(ino).await.unwrap().attr.size, 6);
    hold.entered().await;
    hold.release();
    h.settle().await;
    assert_eq!(h.server_bytes("/f.txt").await, b"queued");
    assert_eq!(h.read_file("/f.txt").await.unwrap(), b"queued");
}

#[tokio::test]
async fn many_closes_become_one_batch() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let before = h.counts();
    for i in 0..FILES_CLOSED_TOGETHER {
        h.write_file(&format!("/f{i}.txt"), format!("file {i}").as_bytes())
            .await
            .unwrap();
    }
    h.settle().await;
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Batch], used[RequestKind::Put]), (1, 0));
    for i in 0..FILES_CLOSED_TOGETHER {
        assert_eq!(
            h.server_bytes(&format!("/f{i}.txt")).await,
            format!("file {i}").as_bytes()
        );
    }
}

#[tokio::test]
async fn fsync_sends_the_queue_and_waits() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/other.txt", "other").await;
    let (root, name) = h.parent_and_name("/f.txt").await;
    let (_, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"synced"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    assert!(h.server_lacks("/f.txt").await, "the flush queued the save");
    h.core.fsync(opened.fh).await.unwrap();
    assert_eq!(h.server_bytes("/f.txt").await, b"synced");
    h.core.release(opened.fh).await;

    h.write_file("/g.txt", b"queued").await.unwrap();
    assert!(h.server_lacks("/g.txt").await);
    let other = h.ino("/other.txt").await;
    let reader = h.core.open(other, OpenMode::read_only()).await.unwrap();
    h.core.fsync(reader.fh).await.unwrap();
    assert_eq!(
        h.server_bytes("/g.txt").await,
        b"queued",
        "fsync of a read handle sends the queue too"
    );
    h.core.release(reader.fh).await;
}

#[tokio::test]
async fn a_large_file_and_an_append_keep_the_direct_path() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let before = h.counts();
    let large = vec![b'x'; DEFAULT_INLINE_MAX_BYTES + 1];
    h.write_file("/large.bin", &large).await.unwrap();
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Put], used[RequestKind::Batch]), (1, 0));
    assert_eq!(h.server_bytes("/large.bin").await.len(), large.len());

    h.put("/log.txt", "a").await;
    h.write_file("/queued.txt", b"first").await.unwrap();
    let ino = h.ino("/log.txt").await;
    let before = h.counts();
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    h.core
        .write(opened.fh, 1, Bytes::from_static(b"b"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    let used = h.counts().since(&before);
    assert_eq!(
        (used[RequestKind::Append], used[RequestKind::Batch]),
        (1, 1)
    );
    assert_eq!(
        h.server_bytes("/queued.txt").await,
        b"first",
        "the queue was sent before the append"
    );
    assert_eq!(h.server_bytes("/log.txt").await, b"ab");
}

#[tokio::test]
async fn truncate_of_a_closed_file_waits_for_the_queue() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.write_file("/f.txt", b"queued content").await.unwrap();
    assert!(h.server_lacks("/f.txt").await);
    let ino = h.ino("/f.txt").await;
    let cut = SetAttr { size: Some(6) };
    let entry = h.core.setattr(ino, None, cut).await.unwrap();
    assert_eq!(entry.attr.size, 6);
    assert_eq!(h.server_bytes("/f.txt").await, b"queued");
}

#[tokio::test]
async fn status_shows_the_queue() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    for name in ["/a", "/b", "/c"] {
        h.write_file(name, b"x").await.unwrap();
    }
    let status = h.status_text().await;
    assert!(status.contains("queued: 3\n"), "{status}");
    assert!(status.contains("batch in flight: 0\n"), "{status}");
    h.settle().await;
    let status = h.status_text().await;
    assert!(status.contains("queued: 0\n"), "{status}");
    assert!(status.contains("requests: "), "{status}");
    assert!(status.contains("batch=1 "), "{status}");
}

#[tokio::test]
async fn a_file_that_grows_past_the_limit_after_it_is_queued_is_saved_directly() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.write_file("/f.bin", b"small").await.unwrap();
    let before = h.counts();
    let large = vec![b'x'; DEFAULT_INLINE_MAX_BYTES + 1];
    h.write_file("/f.bin", &large).await.unwrap();
    h.settle().await;
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Put], used[RequestKind::Batch]), (1, 0));
    assert_eq!(h.server_bytes("/f.bin").await, large);
    assert_eq!(h.core.error_log_text(), "");
}

#[tokio::test]
async fn a_change_queued_while_the_previous_answer_is_lost_is_saved_not_dropped() {
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.write_file("/f.txt", b"one").await.unwrap();
    proxy.set(Mode::Hold);
    let core = h.core.clone();
    let first = tokio::spawn(async move { core.send_queue_and_wait().await });
    wait_for_status(&h, "batch in flight: 1\n").await;
    h.write_file("/f.txt", b"two").await.unwrap();
    proxy.set(Mode::DropResponse);
    assert_eq!(first.await.unwrap(), Err(Errno::EIO));
    proxy.set(Mode::Pass);
    h.settle().await;
    assert_eq!(h.server_bytes("/f.txt").await, b"two");
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "{}",
        h.core.error_log_text()
    );
}

/// `touch f` queues an empty first save. While that batch is on the wire, an `ftruncate` past
/// the inline limit is left to release (no write), which must not upload it beside the batch:
/// two saves on one base, and the batch's would fail as a false conflict.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_save_left_to_release_does_not_race_the_batch_carrying_its_file() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let (root, name) = h.parent_and_name("/f.bin").await;
    let (entry, touched) = h.core.create(root, &name, write_mode()).await.unwrap();
    h.core.flush(touched.fh).await.unwrap();
    h.core.release(touched.fh).await;
    let hold = h.core.hold_requests(RequestKind::Batch);
    let core = h.core.clone();
    let sending = tokio::spawn(async move { core.send_queue_and_wait().await });
    hold.entered().await;
    let ino = entry.attr.ino;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    let size = DEFAULT_INLINE_MAX_BYTES as u64 + 1;
    let grow = SetAttr { size: Some(size) };
    h.core.setattr(ino, Some(opened.fh), grow).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    let release = tokio::spawn({
        let core = h.core.clone();
        async move { core.release(opened.fh).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    hold.release();
    sending.await.unwrap().unwrap();
    release.await.unwrap();
    h.settle().await;
    assert_eq!(h.server_bytes("/f.bin").await.len() as u64, size);
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "{}",
        h.core.error_log_text()
    );
}

/// A file the batch cannot carry is saved directly in its own task: its slow upload holds up
/// neither the batch it left nor a later fsync. Shutdown waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_left_over_save_does_not_hold_up_the_queue() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    // `touch big` queues an empty first save; a truncate past the limit with no write is
    // left to release, which hands the file to the sender to save directly.
    let (root, name) = h.parent_and_name("/big.bin").await;
    let (entry, touched) = h.core.create(root, &name, write_mode()).await.unwrap();
    h.core.flush(touched.fh).await.unwrap();
    h.core.release(touched.fh).await;
    let opened = h.core.open(entry.attr.ino, write_mode()).await.unwrap();
    let size = DEFAULT_INLINE_MAX_BYTES as u64 + 1;
    let grow = SetAttr { size: Some(size) };
    h.core
        .setattr(entry.attr.ino, Some(opened.fh), grow)
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    let hold = h.core.hold_requests(RequestKind::Put);
    h.write_file("/small.txt", b"small").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), h.core.send_queue_and_wait())
        .await
        .expect("the queue is sent while the left-over upload is held")
        .unwrap();
    assert_eq!(h.server_bytes("/small.txt").await, b"small");
    hold.entered().await;
    h.write_file("/later.txt", b"later").await.unwrap();
    let other = h.ino("/small.txt").await;
    let reader = h.core.open(other, OpenMode::read_only()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), h.core.fsync(reader.fh))
        .await
        .expect("an fsync of another file does not wait for the held upload")
        .unwrap();
    h.core.release(reader.fh).await;
    assert_eq!(h.server_bytes("/later.txt").await, b"later");
    hold.release();
    let report = h.core.shutdown(Duration::from_secs(10)).await;
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(h.server_bytes("/big.bin").await.len() as u64, size);
}
