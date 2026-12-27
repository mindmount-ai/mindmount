//! Group commit: saves after `close` wait in a queue and reach the server in batches (spec
//! "Mount: group commit").

use crate::common;

use std::time::Duration;

use bytes::Bytes;
use common::proxy::Mode;
use common::{Harness, append_mode, exclusive_mode, p, truncate_mode, write_mode};
use mindmount_client::ChangesFilter;
use mindmount_client::reqwest::StatusCode;
use mindmount_mount::attr::Kind;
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
/// Longer than the server's millisecond times: a change after it has a later time.
const CLOCK_STEP: Duration = Duration::from_millis(20);
/// Long enough for a spawned close to queue its save, or find it in flight, and start waiting.
const A_CLOSE_REACHES_ITS_WAIT: Duration = Duration::from_millis(100);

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
async fn a_large_file_keeps_the_direct_path_and_a_small_append_joins_the_queue() {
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
        (used[RequestKind::Put], used[RequestKind::Batch]),
        (0, 1),
        "the append is saved whole in the batch with the queued file"
    );
    assert_eq!(h.server_bytes("/queued.txt").await, b"first");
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
    let cut = SetAttr {
        size: Some(6),
        ..SetAttr::default()
    };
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
    let grow = SetAttr {
        size: Some(size),
        ..SetAttr::default()
    };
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
    let grow = SetAttr {
        size: Some(size),
        ..SetAttr::default()
    };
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

/// The errors line and log of a batch a proxy refused for its size (spec "A whole batch
/// refused").
const PROXY_BODY_LIMIT: &str =
    "the request body is over a limit on the path to the server (a proxy body-size limit?)";
/// Longer than the sender's first retry delay: a resend would have happened by then.
const PAST_FIRST_RETRY: Duration = Duration::from_millis(400);
/// The tenant's inline limit in `a_too_large_put_is_sent_alone`, and a file above it.
const LOWERED_INLINE_LIMIT: usize = 1024;
const OVER_LOWERED_LIMIT: usize = 2 * 1024;

/// Sends the queue until a wait succeeds: a test that broke the connection settles once it
/// is mended, whatever batch failed meanwhile.
async fn settle_after_failures(h: &Harness) {
    for _ in 0..STATUS_POLLS {
        if h.core.send_queue_and_wait().await.is_ok()
            && h.status_text().await.contains("queued: 0\n")
        {
            h.core.wait_for_direct_saves().await;
            return;
        }
        tokio::time::sleep(STATUS_POLL).await;
    }
    panic!("the queue never settled: {}", h.status_text().await);
}

/// Writes `files` with `write_file` (each queued at its close) and opens a read handle on
/// each, before anything fails.
async fn queue_and_open(h: &Harness, files: &[&str]) -> Vec<mindmount_mount::attr::Fh> {
    let mut readers = Vec::new();
    for name in files {
        h.write_file(name, b"queued").await.unwrap();
        let ino = h.ino(name).await;
        readers.push(h.core.open(ino, OpenMode::read_only()).await.unwrap().fh);
    }
    readers
}

#[tokio::test]
async fn a_rejected_put_reaches_the_errors_file_and_the_next_close() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    // New files: their closes return before the save, so the handles opened before the
    // failure meet the kept error later.
    let before = queue_and_open(&h, &["/f.txt", "/g.txt"]).await;
    let other = h.second_mount();
    other.write_file("/f.txt", b"theirs").await.unwrap();
    other.write_file("/g.txt", b"theirs").await.unwrap();
    other.settle().await;
    h.settle().await;
    let errors = h.core.error_log_text();
    assert!(errors.contains("save /f.txt ESTALE"), "{errors}");
    assert!(errors.contains("save /g.txt ESTALE"), "{errors}");

    // The root listing taken before the other mount's saves answers no `/f.txt` until it ages.
    tokio::time::sleep(common::PAST_DEFAULT_FRESHNESS).await;
    let ino = h.ino("/f.txt").await;
    let after = h.core.open(ino, OpenMode::read_only()).await.unwrap().fh;
    assert_eq!(
        h.core.fsync(after).await,
        Ok(()),
        "opened after the failure"
    );
    assert_eq!(h.core.fsync(before[0]).await, Err(Errno::ESTALE));
    assert_eq!(h.core.fsync(before[0]).await, Ok(()), "returned once");
    assert_eq!(
        h.core.flush(before[1]).await,
        Err(Errno::ESTALE),
        "at close"
    );
    assert_eq!(h.core.flush(before[1]).await, Ok(()), "returned once");
    for fh in before.into_iter().chain([after]) {
        h.core.release(fh).await;
    }
    assert_eq!(h.server_bytes("/f.txt").await, b"theirs");
}

/// Opens the server file `path` for writing without truncating it: the save's base is the
/// server version, so its entry carries `If-Match`.
async fn open_edit(h: &Harness, path: &str) -> mindmount_mount::attr::Fh {
    let ino = h.ino(path).await;
    h.core.open(ino, write_mode()).await.unwrap().fh
}

/// The second mount saves `theirs` over `path` and waits for it.
async fn change_elsewhere(h: &Harness, path: &str) {
    let other = h.second_mount();
    other.write_file(path, b"theirs").await.unwrap();
    other.settle().await;
}

#[tokio::test]
async fn close_of_an_edit_waits_for_its_batch() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/f.txt", "v1").await;
    let fh = open_edit(&h, "/f.txt").await;
    h.core
        .write(fh, 0, Bytes::from_static(b"v2"))
        .await
        .unwrap();
    let before = h.counts();
    h.core.flush(fh).await.unwrap();
    assert_eq!(h.counts().since(&before)[RequestKind::Batch], 1);
    assert_eq!(h.server_bytes("/f.txt").await, b"v2");
    h.core.release(fh).await;
}

#[tokio::test]
async fn close_of_a_refused_edit_is_estale() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/f.txt", "v1").await;
    let fh = open_edit(&h, "/f.txt").await;
    change_elsewhere(&h, "/f.txt").await;
    h.core
        .write(fh, 0, Bytes::from_static(b"mine"))
        .await
        .unwrap();
    assert_eq!(h.core.flush(fh).await, Err(Errno::ESTALE));
    let errors = h.core.error_log_text();
    assert!(errors.contains("save /f.txt ESTALE"), "{errors}");
    assert_eq!(h.server_bytes("/f.txt").await, b"theirs");
    h.core.release(fh).await;
}

#[tokio::test]
async fn rm_then_create_refused_at_close_is_estale() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/f", "old").await;
    h.ino("/f").await;
    change_elsewhere(&h, "/f").await;
    let root = mindmount_mount::attr::ROOT_INO;
    h.core.unlink(root, "f").await.unwrap();
    let (_, opened) = h.core.create(root, "f", write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"mine"))
        .await
        .unwrap();
    assert_eq!(h.core.flush(opened.fh).await, Err(Errno::ESTALE));
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn close_of_a_new_file_returns_before_its_save() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let (root, name) = h.parent_and_name("/n.txt").await;
    let (_, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"new"))
        .await
        .unwrap();
    let before = h.counts();
    h.core.flush(opened.fh).await.unwrap();
    assert_eq!(h.counts().since(&before)[RequestKind::Batch], 0);
    assert!(h.server_lacks("/n.txt").await);
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(h.counts().since(&before)[RequestKind::Batch], 1);
    assert_eq!(h.server_bytes("/n.txt").await, b"new");
}

#[tokio::test]
async fn a_truncate_left_to_release_still_returns_before_its_save() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/f.txt", "v1").await;
    let ino = h.ino("/f.txt").await;
    let before = h.counts();
    let fh = h.core.open(ino, truncate_mode()).await.unwrap().fh;
    assert_eq!(h.core.flush(fh).await, Ok(()));
    assert_eq!(h.counts().since(&before)[RequestKind::Batch], 0);
    h.core.release(fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/f.txt").await, b"");
}

#[tokio::test]
async fn close_of_an_edit_with_a_lost_answer_returns_ok() {
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/f.txt", "v1").await;
    let fh = open_edit(&h, "/f.txt").await;
    h.core
        .write(fh, 0, Bytes::from_static(b"mine"))
        .await
        .unwrap();
    proxy.set(Mode::DropResponse);
    assert_eq!(
        h.core.flush(fh).await,
        Ok(()),
        "a lost answer is no failure"
    );
    proxy.set(Mode::Pass);
    settle_after_failures(&h).await;
    h.core.release(fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/f.txt").await, b"mine");
    let errors = h.core.error_log_text();
    assert!(!errors.contains("ESTALE"), "{errors}");
}

#[tokio::test]
async fn the_refusal_is_reported_once() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/f.txt", "v1").await;
    let ino = h.ino("/f.txt").await;
    let reader = h.core.open(ino, OpenMode::read_only()).await.unwrap().fh;
    let first = open_edit(&h, "/f.txt").await;
    let second = open_edit(&h, "/f.txt").await;
    change_elsewhere(&h, "/f.txt").await;
    h.core
        .write(first, 0, Bytes::from_static(b"mine"))
        .await
        .unwrap();
    assert_eq!(h.core.flush(first).await, Err(Errno::ESTALE));
    assert_eq!(
        h.core.flush(reader).await,
        Ok(()),
        "the kept error is taken once"
    );
    assert_eq!(
        h.core.flush(second).await,
        Err(Errno::ESTALE),
        "the second write handle shares the lost buffer"
    );
    let errors = h.core.error_log_text();
    assert_eq!(errors.matches("save /f.txt ESTALE").count(), 1, "{errors}");
    for fh in [reader, first, second] {
        h.core.release(fh).await;
    }
}

/// Two write handles on one edited file: the second's bytes ride the first's batch, which is
/// in flight when the second closes. Both closes wait for it, and both answer the refusal: the
/// one kept error goes to one of them, the lost buffer answers the other. A read handle
/// closed after them gets nothing: the kept error was taken once.
#[tokio::test]
async fn every_close_whose_bytes_ride_a_refused_batch_is_estale() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/f.txt", "v1").await;
    let ino = h.ino("/f.txt").await;
    let reader = h.core.open(ino, OpenMode::read_only()).await.unwrap().fh;
    let first = open_edit(&h, "/f.txt").await;
    let second = open_edit(&h, "/f.txt").await;
    change_elsewhere(&h, "/f.txt").await;
    h.core
        .write(first, 0, Bytes::from_static(b"mine"))
        .await
        .unwrap();
    h.core
        .write(second, 4, Bytes::from_static(b"!"))
        .await
        .unwrap();
    let hold = h.core.hold_requests(RequestKind::Batch);
    let core = h.core.clone();
    let first_close = tokio::spawn(async move { core.flush(first).await });
    hold.entered().await;
    let core = h.core.clone();
    let second_close = tokio::spawn(async move { core.flush(second).await });
    tokio::time::sleep(A_CLOSE_REACHES_ITS_WAIT).await;
    assert!(
        !second_close.is_finished(),
        "the second close waits for the batch in flight"
    );
    hold.release();
    assert_eq!(first_close.await.unwrap(), Err(Errno::ESTALE));
    assert_eq!(second_close.await.unwrap(), Err(Errno::ESTALE));
    assert_eq!(
        h.core.flush(reader).await,
        Ok(()),
        "the kept error is taken once"
    );
    let errors = h.core.error_log_text();
    assert_eq!(errors.matches("save /f.txt ESTALE").count(), 1, "{errors}");
    assert_eq!(h.server_bytes("/f.txt").await, b"theirs");
    for fh in [reader, first, second] {
        h.core.release(fh).await;
    }
}

#[tokio::test]
async fn a_too_large_put_is_sent_alone() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.api()
        .update_tenant_settings(|settings| {
            settings.inline_max_bytes = Some(LOWERED_INLINE_LIMIT);
        })
        .await
        .unwrap();
    let body = vec![b'x'; OVER_LOWERED_LIMIT];
    let before = h.counts();
    h.write_file("/f.bin", &body).await.unwrap();
    h.settle().await;
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Batch], used[RequestKind::Put]), (1, 1));
    assert_eq!(h.server_bytes("/f.bin").await, body);
    assert_eq!(h.core.error_log_text(), "");
}

#[tokio::test]
async fn a_lost_answer_is_resent_with_the_same_keys() {
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.write_file("/a.txt", b"a").await.unwrap();
    let (root, name) = h.parent_and_name("/b.txt").await;
    let (_, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"b"))
        .await
        .unwrap();
    proxy.set(Mode::DropResponse);
    let before = h.counts();
    let synced = h.core.fsync(opened.fh).await;
    assert!(
        matches!(synced, Err(Errno::EIO | Errno::ETIMEDOUT)),
        "{synced:?}"
    );
    proxy.set(Mode::Pass);
    settle_after_failures(&h).await;
    h.core.release(opened.fh).await;
    assert_eq!(
        h.counts().since(&before)[RequestKind::Put],
        0,
        "the queue resends them"
    );
    for (path, body) in [("/a.txt", b"a"), ("/b.txt", b"b")] {
        assert_eq!(h.server_bytes(path).await, body);
        let record = h.api().stat(&p(path)).await.unwrap();
        assert_eq!(record.version, Some(Version::new(1)), "{path} saved once");
        let changes = h
            .api()
            .changes(&p(path), false, None, &ChangesFilter::default())
            .await
            .unwrap();
        assert_eq!(changes.changes.len(), 1, "{path}: one audit row");
    }
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "{}",
        h.core.error_log_text()
    );
}

#[tokio::test]
async fn a_lost_answer_whose_hash_differs_takes_the_older_result_as_base() {
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.write_file("/f.txt", b"one").await.unwrap();
    proxy.set(Mode::DropResponse);
    let lost = h.core.send_queue_and_wait().await;
    assert!(
        matches!(lost, Err(Errno::EIO | Errno::ETIMEDOUT)),
        "{lost:?}"
    );
    let before = h.counts();
    h.write_file("/f.txt", b"two").await.unwrap();
    proxy.set(Mode::Pass);
    settle_after_failures(&h).await;
    assert_eq!(h.server_bytes("/f.txt").await, b"two");
    let used = h.counts().since(&before);
    assert_eq!(
        used[RequestKind::Put],
        0,
        "the queue resends, not a direct save"
    );
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "{}",
        h.core.error_log_text()
    );
}

/// Each file of a refused batch fails with `errno`, gets a line naming `detail`, and nothing
/// is resent.
async fn refused_batch_fails_every_item(status: StatusCode, errno: Errno, detail: &str) {
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let readers = queue_and_open(&h, &["/a.txt", "/b.txt"]).await;
    let before = h.counts();
    proxy.set(Mode::Answer(status));
    assert_eq!(h.core.send_queue_and_wait().await, Err(errno));
    tokio::time::sleep(PAST_FIRST_RETRY).await;
    assert_eq!(
        h.counts().since(&before)[RequestKind::Batch],
        1,
        "nothing resent"
    );
    let errors = h.core.error_log_text();
    for name in ["/a.txt", "/b.txt"] {
        let line = format!("save {name} {}", errno.name());
        assert!(
            errors
                .lines()
                .any(|l| l.contains(&line) && l.contains(detail)),
            "{line} {detail}: {errors}"
        );
    }
    assert_eq!(h.core.fsync(readers[0]).await, Err(errno));
    assert_eq!(h.core.flush(readers[1]).await, Err(errno));
    for fh in readers {
        h.core.release(fh).await;
    }
    assert!(h.server_lacks("/a.txt").await);
}

#[tokio::test]
async fn a_whole_batch_refused_fails_every_item() {
    refused_batch_fails_every_item(StatusCode::BAD_REQUEST, Errno::EIO, "400").await;
}

#[tokio::test]
async fn a_413_names_a_proxy_body_limit() {
    refused_batch_fails_every_item(StatusCode::PAYLOAD_TOO_LARGE, Errno::EIO, PROXY_BODY_LIMIT)
        .await;
}

#[tokio::test]
async fn a_whole_batch_401_fails_every_item() {
    refused_batch_fails_every_item(StatusCode::UNAUTHORIZED, Errno::EACCES, "401").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn back_pressure_blocks_close_at_the_cap() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let hold = h.core.hold_requests(RequestKind::Batch);
    for i in 0..mindmount_proto::BATCH_MAX_ITEMS {
        h.write_file(&format!("/in-flight-{i}"), b"x")
            .await
            .unwrap();
    }
    hold.entered().await;
    for i in 0..mindmount_proto::BATCH_MAX_ITEMS {
        h.write_file(&format!("/queued-{i}"), b"x").await.unwrap();
    }
    assert!(
        h.status_text()
            .await
            .contains(&format!("queued: {}\n", mindmount_proto::BATCH_MAX_ITEMS))
    );
    let core = h.core.clone();
    let next = tokio::spawn(async move {
        let h = core;
        let (_, opened) = h
            .create(mindmount_mount::attr::ROOT_INO, "next", write_mode())
            .await
            .unwrap();
        h.write(opened.fh, 0, Bytes::from_static(b"x"))
            .await
            .unwrap();
        let closed = h.flush(opened.fh).await;
        h.release(opened.fh).await;
        closed
    });
    tokio::time::sleep(PAST_FIRST_RETRY).await;
    assert!(!next.is_finished(), "the close waits for room in the queue");
    hold.release();
    tokio::time::timeout(Duration::from_secs(30), next)
        .await
        .expect("the close goes on once the held batch is through")
        .unwrap()
        .unwrap();
    h.settle().await;
    assert_eq!(h.server_bytes("/next").await, b"x");
}

#[tokio::test]
async fn shutdown_sends_the_queue() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    for name in ["/a", "/b", "/c"] {
        h.write_file(name, b"queued").await.unwrap();
    }
    let report = h.core.shutdown(Duration::from_secs(10)).await;
    assert!(report.failed.is_empty(), "{report:?}");
    for name in ["/a", "/b", "/c"] {
        assert_eq!(h.server_bytes(name).await, b"queued");
    }

    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    for name in ["/a", "/b"] {
        h.write_file(name, b"queued").await.unwrap();
    }
    proxy.set(Mode::Refuse);
    let before = h.counts();
    let report = h.core.shutdown(Duration::from_secs(1)).await;
    let mut failed: Vec<_> = report
        .failed
        .iter()
        .map(|path| path.as_str().to_owned())
        .collect();
    failed.sort();
    assert_eq!(failed, ["/a", "/b"]);
    assert_eq!(
        h.counts().since(&before)[RequestKind::Put],
        0,
        "never saved beside the queue"
    );
    let errors = h.core.error_log_text();
    assert!(
        errors.contains("shutdown /a EIO not saved before shutdown: still queued"),
        "{errors}"
    );
}

/// Opens `/f.txt` for writing, writes `body` and closes nothing: the save is queued by a
/// flush, and the handle stays open.
async fn open_writer(h: &Harness, body: &'static [u8]) -> mindmount_mount::attr::Fh {
    let (root, name) = h.parent_and_name("/f.txt").await;
    let (_, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(body))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    opened.fh
}

#[tokio::test]
async fn a_refused_file_is_not_sent_again_without_a_new_write() {
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let fh = open_writer(&h, b"refused").await;
    proxy.set(Mode::Answer(StatusCode::BAD_REQUEST));
    let before = h.counts();
    assert_eq!(h.core.fsync(fh).await, Err(Errno::EIO));
    assert_eq!(h.core.fsync(fh).await, Err(Errno::EIO), "still not saved");
    let _ = h.core.flush(fh).await;
    h.core.release(fh).await;
    tokio::time::sleep(PAST_FIRST_RETRY).await;
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Batch], used[RequestKind::Put]), (1, 0));
}

#[tokio::test]
async fn shutdown_lists_a_refused_file_without_sending_it() {
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let fh = open_writer(&h, b"refused").await;
    proxy.set(Mode::Answer(StatusCode::PAYLOAD_TOO_LARGE));
    assert_eq!(h.core.send_queue_and_wait().await, Err(Errno::EIO));
    let before = h.counts();
    let report = h.core.shutdown(Duration::from_secs(2)).await;
    assert_eq!(report.failed.len(), 1, "{report:?}");
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Batch], used[RequestKind::Put]), (0, 0));
    let errors = h.core.error_log_text();
    assert!(
        errors.contains("shutdown /f.txt EIO not saved before shutdown: refused"),
        "{errors}"
    );
    h.core.release(fh).await;
}

#[tokio::test]
async fn a_new_write_after_a_refusal_is_queued_again() {
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let fh = open_writer(&h, b"refused").await;
    proxy.set(Mode::Answer(StatusCode::BAD_REQUEST));
    assert_eq!(h.core.fsync(fh).await, Err(Errno::EIO));
    proxy.set(Mode::Pass);
    h.core
        .write(fh, 0, Bytes::from_static(b"written"))
        .await
        .unwrap();
    let before = h.counts();
    h.core.fsync(fh).await.unwrap();
    h.core.release(fh).await;
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Batch], used[RequestKind::Put]), (1, 0));
    assert_eq!(h.server_bytes("/f.txt").await, b"written");
}

#[tokio::test]
async fn a_rename_while_a_lost_answer_is_retried_fails_and_changes_nothing() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.write_file("/f.txt", b"one").await.unwrap();
    let lose = h.core.lose_answers(RequestKind::Batch);
    assert_eq!(h.core.send_queue_and_wait().await, Err(Errno::ETIMEDOUT));
    let root = mindmount_mount::attr::ROOT_INO;
    let renamed = h.core.rename(root, "f.txt", root, "g.txt", false).await;
    assert_eq!(renamed, Err(Errno::ETIMEDOUT));
    lose.release();
    settle_after_failures(&h).await;
    assert_eq!(h.server_bytes("/f.txt").await, b"one");
    assert!(h.server_lacks("/g.txt").await);
    assert_eq!(h.read_file("/f.txt").await.unwrap(), b"one");
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "{}",
        h.core.error_log_text()
    );
}

#[tokio::test]
async fn an_unlink_while_a_lost_answer_is_retried_fails_and_changes_nothing() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.write_file("/f.txt", b"one").await.unwrap();
    let lose = h.core.lose_answers(RequestKind::Batch);
    assert_eq!(h.core.send_queue_and_wait().await, Err(Errno::ETIMEDOUT));
    let root = mindmount_mount::attr::ROOT_INO;
    assert_eq!(h.core.unlink(root, "f.txt").await, Err(Errno::ETIMEDOUT));
    lose.release();
    settle_after_failures(&h).await;
    assert_eq!(h.server_bytes("/f.txt").await, b"one");
    assert_eq!(h.read_file("/f.txt").await.unwrap(), b"one");
}

#[tokio::test]
async fn a_failure_after_the_last_close_keeps_no_error() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.write_file("/f.txt", b"mine").await.unwrap();
    let ino = h.ino("/f.txt").await;
    h.put("/f.txt", "theirs").await;
    h.settle().await;
    assert!(h.core.error_log_text().contains("save /f.txt ESTALE"));
    assert!(
        !h.core.tracks_file_state(ino),
        "nothing kept for a gone file"
    );
}

#[tokio::test]
async fn nothing_lands_after_shutdown_reported_it_unsaved() {
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.write_file("/f.txt", b"queued").await.unwrap();
    proxy.set(Mode::Refuse);
    let report = h.core.shutdown(Duration::from_millis(500)).await;
    assert_eq!(report.failed.len(), 1);
    proxy.set(Mode::Pass);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        h.server_lacks("/f.txt").await,
        "the sender stopped at shutdown"
    );
}

/// A batch applies a put and its answer is lost; then the tenant's inline limit drops, so the
/// retry is refused as too large. The direct save that follows replays the batch's key: a
/// new key on the old base would meet the version the lost batch made, a false `ESTALE`.
#[tokio::test]
async fn a_lost_put_retried_as_too_large_replays_its_key() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/f.bin", "v1").await;
    let body = vec![b'x'; OVER_LOWERED_LIMIT];
    // Before the close: the close of an edit sends its batch, and that answer is lost.
    let lose = h.core.lose_answers(RequestKind::Batch);
    h.write_file("/f.bin", &body).await.unwrap();
    assert_eq!(h.core.send_queue_and_wait().await, Err(Errno::ETIMEDOUT));
    h.api()
        .update_tenant_settings(|settings| {
            settings.inline_max_bytes = Some(LOWERED_INLINE_LIMIT);
        })
        .await
        .unwrap();
    lose.release();
    settle_after_failures(&h).await;
    assert_eq!(h.server_bytes("/f.bin").await, body);
    let record = h.api().stat(&p("/f.bin")).await.unwrap();
    assert_eq!(record.version, Some(Version::new(2)), "saved once");
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "{}",
        h.core.error_log_text()
    );
}

/// A put whose answer was lost, then grown past the inline limit, is saved directly: with the
/// lost batch's key, as above.
#[tokio::test]
async fn a_lost_put_grown_past_the_limit_replays_its_key() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/f.bin", "v1").await;
    // Before the close: the close of an edit sends its batch, and that answer is lost.
    let lose = h.core.lose_answers(RequestKind::Batch);
    h.write_file("/f.bin", b"small").await.unwrap();
    assert_eq!(h.core.send_queue_and_wait().await, Err(Errno::ETIMEDOUT));
    let ino = h.ino("/f.bin").await;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    let large = vec![b'x'; DEFAULT_INLINE_MAX_BYTES + 1];
    h.core
        .write(opened.fh, 0, Bytes::from(large.clone()))
        .await
        .unwrap();
    lose.release();
    let _ = h.core.flush(opened.fh).await;
    h.core.release(opened.fh).await;
    settle_after_failures(&h).await;
    assert_eq!(h.server_bytes("/f.bin").await, large);
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "{}",
        h.core.error_log_text()
    );
}

/// The direct save of a file refused as too large runs in its own task; an fsync waiting on
/// the queue gets its error and never sends the file a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_too_large_save_that_fails_is_the_fsyncs_error_and_sent_once() {
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.api()
        .update_tenant_settings(|settings| {
            settings.inline_max_bytes = Some(LOWERED_INLINE_LIMIT);
        })
        .await
        .unwrap();
    let (root, name) = h.parent_and_name("/f.bin").await;
    let (_, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from(vec![b'x'; OVER_LOWERED_LIMIT]))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    let hold = h.core.hold_requests(RequestKind::Put);
    let before = h.counts();
    let core = h.core.clone();
    let synced = tokio::spawn(async move { core.fsync(opened.fh).await });
    hold.entered().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    proxy.set(Mode::Answer(StatusCode::INTERNAL_SERVER_ERROR));
    hold.release();
    assert_eq!(synced.await.unwrap(), Err(Errno::EIO));
    assert_eq!(h.counts().since(&before)[RequestKind::Put], 1, "sent once");
    proxy.set(Mode::Pass);
    h.core.release(opened.fh).await;
}

/// A write made while a batch is on the wire is not what the batch carried: when the batch
/// is refused, that newer content is still saved at the next close.
#[tokio::test]
async fn a_write_during_a_refused_batch_is_queued_again_at_close() {
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let fh = open_writer(&h, b"refused").await;
    proxy.set(Mode::Hold);
    let core = h.core.clone();
    let sending = tokio::spawn(async move { core.send_queue_and_wait().await });
    wait_for_status(&h, "batch in flight: 1\n").await;
    h.core
        .write(fh, 0, Bytes::from_static(b"newer!!"))
        .await
        .unwrap();
    proxy.set(Mode::Answer(StatusCode::PAYLOAD_TOO_LARGE));
    assert_eq!(sending.await.unwrap(), Err(Errno::EIO));
    proxy.set(Mode::Pass);
    assert_eq!(h.core.flush(fh).await, Err(Errno::EIO), "the refusal, kept");
    h.core.release(fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/f.txt").await, b"newer!!");
}

/// Files `unlink_sends_nothing_until_the_batch` deletes.
const FILES_UNLINKED_TOGETHER: usize = 10;
/// Bound on a rename that must not deadlock with the batch it waits for.
const RENAME_DEADLINE: Duration = Duration::from_secs(10);

#[tokio::test]
async fn unlink_sends_nothing_until_the_batch() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    // All on the server before the mount looks: a listing of the root answers for a while.
    for i in 0..FILES_UNLINKED_TOGETHER {
        h.put(&format!("/f{i}"), "x").await;
    }
    for i in 0..FILES_UNLINKED_TOGETHER {
        h.ino(&format!("/f{i}")).await;
    }
    let before = h.counts();
    let root = mindmount_mount::attr::ROOT_INO;
    for i in 0..FILES_UNLINKED_TOGETHER {
        h.core.unlink(root, &format!("f{i}")).await.unwrap();
        assert!(
            h.try_ino(&format!("/f{i}")).await.unwrap().is_none(),
            "a queued delete hides its name"
        );
    }
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Delete], used[RequestKind::Stat]), (0, 0));
    assert!(!h.server_lacks("/f0").await, "nothing sent yet");
    h.settle().await;
    let used = h.counts().since(&before);
    assert_eq!(
        (used[RequestKind::Batch], used[RequestKind::Delete]),
        (1, 0)
    );
    for i in 0..FILES_UNLINKED_TOGETHER {
        assert!(h.server_lacks(&format!("/f{i}")).await);
    }
}

#[tokio::test]
async fn unlink_of_an_unsent_new_file_sends_nothing() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.write_file("/new.txt", b"never sent").await.unwrap();
    let ino = h.ino("/new.txt").await;
    let before = h.counts();
    let root = mindmount_mount::attr::ROOT_INO;
    h.core.unlink(root, "new.txt").await.unwrap();
    h.settle().await;
    assert_eq!(h.counts().since(&before).total(), 0);
    assert!(h.status_text().await.contains("queued: 0\n"));
    assert!(!h.core.tracks_file_state(ino), "its buffer is let go");
    assert!(h.server_lacks("/new.txt").await);
}

#[tokio::test]
async fn rm_then_create_saves_a_new_version() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/f", "old").await;
    h.ino("/f").await;
    let root = mindmount_mount::attr::ROOT_INO;
    h.core.unlink(root, "f").await.unwrap();
    h.write_file("/f", b"x").await.unwrap();
    h.settle().await;
    assert_eq!(h.server_bytes("/f").await, b"x");
    let record = h.api().stat(&p("/f")).await.unwrap();
    assert_eq!(record.version, Some(Version::new(2)), "a new version of /f");
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "{}",
        h.core.error_log_text()
    );
}

#[tokio::test]
async fn rm_dir_then_mkdir_and_write_inside() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/a", "a file").await;
    h.ino("/a").await;
    let root = mindmount_mount::attr::ROOT_INO;
    h.core.unlink(root, "a").await.unwrap();
    h.core.mkdir(root, "a").await.unwrap();
    h.write_file("/a/x", b"\n").await.unwrap();
    let before = h.counts();
    h.settle().await;
    assert_eq!(h.counts().since(&before)[RequestKind::Batch], 2);
    assert_eq!(h.server_bytes("/a/x").await, b"\n");
    assert_eq!(h.names_at("/a").await, [".", "..", "x"]);
}

#[tokio::test]
async fn rm_r_of_a_server_tree_answers_rmdir_locally() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    for path in ["/t/f", "/t/a/f", "/t/a/b/f", "/t/a/b/g"] {
        h.put(path, "x").await;
    }
    let root = mindmount_mount::attr::ROOT_INO;
    let t = h.ino("/t").await;
    // `rm -r` lists each folder before it empties it, top down.
    let a = listed_child(&h, t, "a").await;
    let b = listed_child(&h, a, "b").await;
    let fh = h.core.opendir(b).await.unwrap();
    h.core.releasedir(fh);
    let before = h.counts();
    for name in ["f", "g"] {
        h.core.unlink(b, name).await.unwrap();
    }
    assert_eq!(h.core.rmdir(a, "b").await, Ok(()));
    h.core.unlink(a, "f").await.unwrap();
    assert_eq!(h.core.rmdir(t, "a").await, Ok(()));
    h.core.unlink(t, "f").await.unwrap();
    assert_eq!(h.core.rmdir(root, "t").await, Ok(()));
    assert_eq!(h.counts().since(&before).total(), 0, "nothing sent yet");
    assert!(h.try_ino("/t").await.unwrap().is_none());
    h.settle().await;
    for path in [
        "/t/f", "/t/a/f", "/t/a/b/f", "/t/a/b/g", "/t/a/b", "/t/a", "/t",
    ] {
        assert!(h.server_lacks(path).await, "{path} is gone");
    }
    assert!(h.try_ino("/t").await.unwrap().is_none());
}

/// Lists `folder` (an `opendir`, as `rm -r` does) and returns its child `name`.
async fn listed_child(
    h: &Harness,
    folder: mindmount_mount::attr::Ino,
    name: &str,
) -> mindmount_mount::attr::Ino {
    let fh = h.core.opendir(folder).await.unwrap();
    let items = h.core.readdir(fh, 0).unwrap();
    h.core.releasedir(fh);
    items
        .into_iter()
        .find(|item| item.name == name)
        .unwrap_or_else(|| panic!("{name} is listed"))
        .attr
        .ino
}

#[tokio::test]
async fn a_failed_delete_shows_the_file_and_its_folders_again() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/d/e/f", "one").await;
    let root = mindmount_mount::attr::ROOT_INO;
    let d = listed_child(&h, root, "d").await;
    let e = listed_child(&h, d, "e").await;
    let fh = h.core.opendir(e).await.unwrap();
    h.core.releasedir(fh);
    h.core.unlink(e, "f").await.unwrap();
    assert_eq!(h.core.rmdir(d, "e").await, Ok(()));
    assert_eq!(h.core.rmdir(root, "d").await, Ok(()));
    assert!(h.try_ino("/d").await.unwrap().is_none());
    h.put("/d/e/f", "theirs").await;
    h.settle().await;
    let errors = h.core.error_log_text();
    assert!(errors.contains("delete /d/e/f ESTALE"), "{errors}");
    assert!(
        h.try_ino("/d").await.unwrap().is_some(),
        "the folder shows again"
    );
    assert!(h.try_ino("/d/e").await.unwrap().is_some());
    assert_eq!(h.read_file("/d/e/f").await.unwrap(), b"theirs");
}

/// A short freshness window that ends long before the test sends its queue.
fn aged_records(config: &mut mindmount_mount::MountConfig) {
    common::short_freshness(config);
    config.group_commit_window = NO_WINDOW_END;
}

#[tokio::test]
async fn unlink_after_the_record_aged_sends_no_stat() {
    let h = Harness::with_config(aged_records).await;
    for i in 0..FILES_UNLINKED_TOGETHER {
        h.put(&format!("/d/f{i}"), "x").await;
    }
    let d = h.ino("/d").await;
    let fh = h.core.opendir(d).await.unwrap();
    h.core.releasedir(fh);
    tokio::time::sleep(common::PAST_FRESHNESS).await;
    let before = h.counts();
    for i in 0..FILES_UNLINKED_TOGETHER {
        h.core.unlink(d, &format!("f{i}")).await.unwrap();
    }
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 0);
    h.settle().await;
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Stat], used[RequestKind::Batch]), (0, 1));
    for i in 0..FILES_UNLINKED_TOGETHER {
        assert!(h.server_lacks(&format!("/d/f{i}")).await);
    }
}

#[tokio::test]
async fn unlink_without_a_record_still_stats() {
    let h = Harness::with_config(aged_records).await;
    h.put("/f", "x").await;
    let before = h.counts();
    let root = mindmount_mount::attr::ROOT_INO;
    h.core.unlink(root, "f").await.unwrap();
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 1);
    h.settle().await;
    assert!(h.server_lacks("/f").await);
}

#[tokio::test]
async fn unlink_with_an_aged_folder_record_stats_and_is_eisdir() {
    let h = Harness::with_config(aged_records).await;
    h.put("/d/x", "x").await;
    let root = mindmount_mount::attr::ROOT_INO;
    listed_child(&h, root, "d").await;
    tokio::time::sleep(common::PAST_FRESHNESS).await;
    let before = h.counts();
    assert_eq!(h.core.unlink(root, "d").await, Err(Errno::EISDIR));
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 1);
    assert!(!h.server_lacks("/d/x").await);
}

/// Lists `/d` holding `count` files, so the mount holds a record of the folder.
async fn listed_folder_of_files(h: &Harness, count: usize) -> mindmount_mount::attr::Ino {
    for i in 0..count {
        h.put(&format!("/d/f{i}"), "x").await;
    }
    let d = h.ino("/d").await;
    let fh = h.core.opendir(d).await.unwrap();
    h.core.releasedir(fh);
    d
}

/// Spec "A folder's attributes survive this mount's changes below it": `rm -r` under
/// `default_permissions` asks the folder's attributes before each removal.
#[tokio::test]
async fn getattr_of_a_folder_after_an_unlink_inside_sends_no_stat() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let d = listed_folder_of_files(&h, 3).await;
    for name in ["f0", "f1"] {
        h.core.unlink(d, name).await.unwrap();
        h.settle().await;
        let before = h.counts();
        let attr = h.core.getattr(d).await.unwrap().attr;
        assert_eq!((attr.ino, attr.kind), (d, Kind::Dir));
        assert_eq!(
            h.counts().since(&before)[RequestKind::Stat],
            0,
            "after {name}"
        );
    }
}

#[tokio::test]
async fn getattr_after_the_window_asks_again() {
    let h = Harness::with_config(aged_records).await;
    let d = listed_folder_of_files(&h, 3).await;
    h.core.unlink(d, "f0").await.unwrap();
    h.settle().await;
    tokio::time::sleep(common::PAST_FRESHNESS).await;
    let before = h.counts();
    assert_eq!(h.core.getattr(d).await.unwrap().attr.kind, Kind::Dir);
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 1);
}

/// Spec "Folders": a folder this mount emptied is kept, whether its attributes come from
/// the record kept for them or, once that is old, from the server's `404`.
#[tokio::test]
async fn a_folder_this_mount_emptied_still_answers_as_a_folder() {
    let h = Harness::with_config(aged_records).await;
    let d = listed_folder_of_files(&h, 2).await;
    for name in ["f0", "f1"] {
        h.core.unlink(d, name).await.unwrap();
    }
    h.settle().await;
    assert!(h.server_lacks("/d").await);
    let attr = h.core.getattr(d).await.unwrap().attr;
    assert_eq!((attr.ino, attr.kind), (d, Kind::Dir));
    tokio::time::sleep(common::PAST_FRESHNESS).await;
    let attr = h.core.getattr(d).await.unwrap().attr;
    assert_eq!((attr.ino, attr.kind), (d, Kind::Dir));
    assert_eq!(h.names_at("/d").await, [".", ".."]);
}

/// The record kept for attributes answers only `getattr`: a lookup of the folder's name
/// asks the server, since the folder may have vanished with the change.
#[tokio::test]
async fn lookup_of_the_folder_still_asks() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let d = listed_folder_of_files(&h, 3).await;
    h.core.unlink(d, "f0").await.unwrap();
    h.settle().await;
    let before = h.counts();
    assert_eq!(h.ino("/d").await, d);
    let used = h.counts().since(&before);
    assert_eq!(used[RequestKind::Stat] + used[RequestKind::List], 1);
}

#[tokio::test]
async fn an_aged_record_of_a_file_changed_elsewhere_fails_at_the_batch() {
    let h = Harness::with_config(aged_records).await;
    h.put("/f", "mine").await;
    h.ino("/f").await;
    let other = h.second_mount();
    other.write_file("/f", b"theirs").await.unwrap();
    other.settle().await;
    tokio::time::sleep(common::PAST_FRESHNESS).await;
    let root = mindmount_mount::attr::ROOT_INO;
    h.core.unlink(root, "f").await.unwrap();
    h.settle().await;
    let errors = h.core.error_log_text();
    assert!(errors.contains("delete /f ESTALE"), "{errors}");
    assert_eq!(h.read_file("/f").await.unwrap(), b"theirs");
    assert_eq!(h.server_bytes("/f").await, b"theirs");
}

#[tokio::test]
async fn an_aged_record_of_a_file_deleted_elsewhere_counts_as_done() {
    let h = Harness::with_config(aged_records).await;
    h.put("/f", "mine").await;
    h.ino("/f").await;
    let other = h.second_mount();
    other.ino("/f").await;
    let root = mindmount_mount::attr::ROOT_INO;
    other.core.unlink(root, "f").await.unwrap();
    other.settle().await;
    tokio::time::sleep(common::PAST_FRESHNESS).await;
    h.core.unlink(root, "f").await.unwrap();
    h.settle().await;
    let errors = h.core.error_log_text();
    assert!(!errors.contains("delete /f"), "{errors}");
    assert!(h.server_lacks("/f").await);
}

#[tokio::test]
async fn rmdir_with_no_listing_sends_the_queue_and_waits() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/d/x", "x").await;
    let d = h.ino("/d").await;
    h.ino("/d/x").await;
    h.core.unlink(d, "x").await.unwrap();
    let before = h.counts();
    let root = mindmount_mount::attr::ROOT_INO;
    assert_eq!(h.core.rmdir(root, "d").await, Ok(()));
    assert_eq!(h.counts().since(&before)[RequestKind::Batch], 1);
    assert!(h.server_lacks("/d/x").await);
    assert!(h.try_ino("/d").await.unwrap().is_none());
}

#[tokio::test]
async fn a_rename_waits_for_the_queue_and_saves_land_at_the_new_path() {
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/d/seed", "seed").await;
    h.write_file("/d/a", b"a").await.unwrap();
    h.write_file("/d/b", b"b").await.unwrap();
    proxy.set(Mode::Hold);
    let core = h.core.clone();
    let sent = tokio::spawn(async move { core.send_queue_and_wait().await });
    wait_for_status(&h, "batch in flight: 2\n").await;
    let core = h.core.clone();
    let root = mindmount_mount::attr::ROOT_INO;
    let renamed = tokio::spawn(async move { core.rename(root, "d", root, "e", false).await });
    tokio::time::sleep(PAST_FIRST_RETRY).await;
    assert!(!renamed.is_finished(), "the rename waits for the batch");
    proxy.set(Mode::Pass);
    let renamed = tokio::time::timeout(RENAME_DEADLINE, renamed).await;
    assert_eq!(renamed.expect("no deadlock").unwrap(), Ok(()));
    sent.await.unwrap().unwrap();
    h.settle().await;
    assert_eq!(h.server_bytes("/e/a").await, b"a");
    assert_eq!(h.server_bytes("/e/b").await, b"b");
    assert!(h.server_lacks("/d/a").await && h.server_lacks("/d/b").await);
}

#[tokio::test]
async fn an_unlinked_open_file_is_never_recreated() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/f", "old").await;
    let ino = h.ino("/f").await;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"new"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    let root = mindmount_mount::attr::ROOT_INO;
    h.core.unlink(root, "f").await.unwrap();
    h.core
        .write(opened.fh, 3, Bytes::from_static(b" more"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    assert!(h.server_lacks("/f").await);
    assert!(h.try_ino("/f").await.unwrap().is_none());
    assert!(h.status_text().await.contains("dirty_buffers: 0\n"));
}

#[tokio::test]
async fn shutdown_lists_a_delete_it_could_not_send() {
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/f", "x").await;
    h.ino("/f").await;
    h.core
        .unlink(mindmount_mount::attr::ROOT_INO, "f")
        .await
        .unwrap();
    proxy.set(Mode::Refuse);
    let report = h.core.shutdown(Duration::from_millis(500)).await;
    assert_eq!(report.failed, [p("/f")]);
    assert!(
        h.core
            .error_log_text()
            .contains("not deleted before shutdown"),
        "{}",
        h.core.error_log_text()
    );
}

/// Review fix: a put that meets a delete sent once (its answer lost) waits for the delete's
/// replay instead of taking its base: the server may have applied it already.
#[tokio::test]
async fn a_create_after_a_lost_delete_answer_saves_a_new_file() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/f", "old").await;
    h.ino("/f").await;
    let root = mindmount_mount::attr::ROOT_INO;
    h.core.unlink(root, "f").await.unwrap();
    let lose = h.core.lose_answers(RequestKind::Batch);
    assert_eq!(h.core.send_queue_and_wait().await, Err(Errno::ETIMEDOUT));
    assert!(h.server_lacks("/f").await, "the server applied the delete");
    h.write_file("/f", b"x").await.unwrap();
    lose.release();
    settle_after_failures(&h).await;
    assert_eq!(h.server_bytes("/f").await, b"x");
    let record = h.api().stat(&p("/f")).await.unwrap();
    assert_eq!(
        record.version,
        Some(Version::new(1)),
        "a new file: the old one was deleted"
    );
    let errors = h.core.error_log_text();
    assert!(!errors.contains("ESTALE"), "{errors}");
}

/// Review fix: a failed delete's error is kept for the handles open on the unlinked file.
#[tokio::test]
async fn a_failed_delete_reaches_the_next_close_of_an_open_handle() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/f", "one").await;
    let ino = h.ino("/f").await;
    let reader = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    h.core
        .unlink(mindmount_mount::attr::ROOT_INO, "f")
        .await
        .unwrap();
    h.put("/f", "theirs").await;
    h.settle().await;
    assert_eq!(h.core.flush(reader.fh).await, Err(Errno::ESTALE));
    assert_eq!(h.core.flush(reader.fh).await, Ok(()), "once");
    h.core.release(reader.fh).await;
}

/// Review fix: `rmdir` while saves below it are sent again after a lost answer fails with
/// the wait's error, as `rename` and `unlink` do.
#[tokio::test]
async fn an_rmdir_while_a_lost_answer_is_retried_fails() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/d/x", "x").await;
    let d = h.ino("/d").await;
    h.ino("/d/x").await;
    h.core.unlink(d, "x").await.unwrap();
    let lose = h.core.lose_answers(RequestKind::Batch);
    assert_eq!(h.core.send_queue_and_wait().await, Err(Errno::ETIMEDOUT));
    let root = mindmount_mount::attr::ROOT_INO;
    assert_eq!(h.core.rmdir(root, "d").await, Err(Errno::ETIMEDOUT));
    lose.release();
    settle_after_failures(&h).await;
    assert_eq!(h.core.rmdir(root, "d").await, Ok(()));
}

/// Review focus: `rm -rf pkg; mkdir pkg; echo > pkg/x` with `pkg` hidden by `rmdir`.
#[tokio::test]
async fn rm_rf_then_mkdir_and_write_inside_the_hidden_folder() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/pkg/a", "a").await;
    let root = mindmount_mount::attr::ROOT_INO;
    let pkg = listed_child(&h, root, "pkg").await;
    let fh = h.core.opendir(pkg).await.unwrap();
    h.core.releasedir(fh);
    h.core.unlink(pkg, "a").await.unwrap();
    assert_eq!(h.core.rmdir(root, "pkg").await, Ok(()));
    h.core.mkdir(root, "pkg").await.unwrap();
    h.write_file("/pkg/x", b"\n").await.unwrap();
    assert_eq!(h.names_at("/pkg").await, [".", "..", "x"]);
    h.settle().await;
    assert_eq!(h.server_bytes("/pkg/x").await, b"\n");
    assert!(h.server_lacks("/pkg/a").await);
    assert_eq!(h.names_at("/pkg").await, [".", "..", "x"]);
    assert_eq!(h.core.error_log_text(), "");
}

/// Review focus: a rename sends the deletes queued under its root before it moves.
#[tokio::test]
async fn a_rename_sends_the_deletes_queued_below_it_first() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/d/a", "a").await;
    h.put("/d/b", "b").await;
    let d = h.ino("/d").await;
    h.ino("/d/a").await;
    h.core.unlink(d, "a").await.unwrap();
    let root = mindmount_mount::attr::ROOT_INO;
    h.core.rename(root, "d", root, "e", false).await.unwrap();
    h.settle().await;
    assert_eq!(h.server_bytes("/e/b").await, b"b");
    assert!(h.server_lacks("/e/a").await && h.server_lacks("/d/a").await);
    assert!(h.server_lacks("/d").await);
    assert_eq!(h.names_at("/e").await, [".", "..", "b"]);
    assert_eq!(h.core.error_log_text(), "");
}

/// Spec "Exclusive create and the immediate-claim list": a name not on the list is created
/// locally and claimed by its first save, in a batch.
#[tokio::test]
async fn an_exclusive_create_sends_one_put_in_a_batch() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let root = mindmount_mount::attr::ROOT_INO;
    h.ino("/").await;
    let before = h.counts();
    let (_, opened) = h
        .core
        .create(root, "f.txt", exclusive_mode())
        .await
        .unwrap();
    assert_eq!(h.counts().since(&before)[RequestKind::Put], 0, "no claim");
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"mine"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Put], used[RequestKind::Batch]), (0, 1));
    assert_eq!(h.server_bytes("/f.txt").await, b"mine");
}

/// Another mount creates the name between the create and the batch: the item fails with
/// `412`, the buffer is lost, and the line names the exclusive create.
#[tokio::test]
async fn an_exclusive_create_lost_to_another_mount_is_estale() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let root = mindmount_mount::attr::ROOT_INO;
    let (_, opened) = h
        .core
        .create(root, "f.txt", exclusive_mode())
        .await
        .unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"mine"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    let other = h.second_mount();
    other.write_file("/f.txt", b"theirs").await.unwrap();
    other.settle().await;
    h.settle().await;
    assert_eq!(h.core.fsync(opened.fh).await, Err(Errno::ESTALE));
    let errors = h.core.error_log_text();
    assert!(errors.contains("create /f.txt ESTALE"), "{errors}");
    assert!(errors.contains("exclusive create"), "{errors}");
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/f.txt").await, b"theirs");
}

/// A name on the immediate-claim list (`*.lock`) is claimed at once with an empty `PUT
/// If-None-Match: *`, so a second mount's exclusive create of it is `EEXIST`; its content
/// follows through the queue.
#[tokio::test]
async fn a_lock_file_claims_its_name_at_once() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let root = mindmount_mount::attr::ROOT_INO;
    h.ino("/").await;
    let before = h.counts();
    let (_, opened) = h
        .core
        .create(root, "x.lock", exclusive_mode())
        .await
        .unwrap();
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Put], used[RequestKind::Batch]), (1, 0));
    let other = h.second_mount();
    other.ino("/").await;
    assert_eq!(
        other
            .core
            .create(root, "x.lock", exclusive_mode())
            .await
            .unwrap_err(),
        Errno::EEXIST
    );
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"held"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Put], used[RequestKind::Batch]), (1, 1));
    assert_eq!(h.server_bytes("/x.lock").await, b"held");
}

/// pjdfstest's `create` uses `O_EXCL` (AGENTS.md): the kernel caches the create's answer,
/// so its times are what `getattr` reports, before and after the batch lands (`ctime` is
/// `mtime` in the adapter).
#[tokio::test]
async fn an_exclusive_create_replies_with_the_times_getattr_reports_later() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let root = mindmount_mount::attr::ROOT_INO;
    let (entry, opened) = h.core.create(root, "made", exclusive_mode()).await.unwrap();
    let ino = entry.attr.ino;
    let before = h.core.getattr(ino).await.unwrap().attr;
    assert_eq!(entry.attr.mtime, before.mtime, "before the batch");
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/made").await, b"");
    let after = h.core.getattr(ino).await.unwrap().attr;
    assert_eq!(entry.attr.mtime, after.mtime, "after the batch");
}

/// An exclusive create of a name this mount just deleted (the delete still queued): the
/// file does not exist from the mount's view, so the create succeeds locally, and the queued
/// delete and the new put merge into a put on the deleted file's base.
#[tokio::test]
async fn an_exclusive_create_of_a_name_hidden_by_a_queued_delete_is_local() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/f", "old").await;
    h.ino("/f").await;
    let root = mindmount_mount::attr::ROOT_INO;
    h.core.unlink(root, "f").await.unwrap();
    let before = h.counts();
    let (_, opened) = h.core.create(root, "f", exclusive_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"new"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    let used = h.counts().since(&before);
    assert_eq!(
        (
            used[RequestKind::Put],
            used[RequestKind::Batch],
            used[RequestKind::Delete]
        ),
        (0, 1, 0)
    );
    assert_eq!(h.server_bytes("/f").await, b"new");
    let record = h.api().stat(&p("/f")).await.unwrap();
    assert_eq!(record.version, Some(Version::new(2)), "a new version of /f");
    assert_eq!(h.core.error_log_text(), "");
}

/// A lock file this mount just deleted (the delete still queued): the queue is sent and
/// waited for first, so the claim finds the name free on the server.
#[tokio::test]
async fn a_lock_file_hidden_by_a_queued_delete_is_claimed_after_the_queue() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/a.lock", "old").await;
    h.ino("/a.lock").await;
    let root = mindmount_mount::attr::ROOT_INO;
    h.core.unlink(root, "a.lock").await.unwrap();
    let before = h.counts();
    let (_, opened) = h
        .core
        .create(root, "a.lock", exclusive_mode())
        .await
        .unwrap();
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Batch], used[RequestKind::Put]), (1, 1));
    assert_eq!(h.server_bytes("/a.lock").await, b"", "claimed, empty");
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(h.core.error_log_text(), "");
}

/// A file created over a name this mount's queued delete hides, saved directly (too large
/// for the queue): the delete goes first, so the save does not meet the old file.
#[tokio::test]
async fn a_large_create_over_a_name_hidden_by_a_queued_delete_is_saved() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/f", "old").await;
    h.ino("/f").await;
    let root = mindmount_mount::attr::ROOT_INO;
    h.core.unlink(root, "f").await.unwrap();
    let (_, opened) = h.core.create(root, "f", write_mode()).await.unwrap();
    let body = vec![b'n'; DEFAULT_INLINE_MAX_BYTES + 1];
    h.core
        .write(opened.fh, 0, Bytes::from(body.clone()))
        .await
        .unwrap();
    assert_eq!(h.core.flush(opened.fh).await, Ok(()));
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/f").await, body);
    assert_eq!(h.core.error_log_text(), "");
}

/// pjdfstest's `create` uses `O_EXCL` (AGENTS.md): an immediate claim answers with the
/// server's record, whose times `getattr` reports later too (`ctime` is `mtime`).
#[tokio::test]
async fn an_immediate_claim_replies_with_the_times_getattr_reports_later() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let root = mindmount_mount::attr::ROOT_INO;
    let (entry, opened) = h
        .core
        .create(root, "made.lock", exclusive_mode())
        .await
        .unwrap();
    let ino = entry.attr.ino;
    let before = h.core.getattr(ino).await.unwrap().attr;
    assert_eq!(entry.attr.mtime, before.mtime, "while open");
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    let after = h.core.getattr(ino).await.unwrap().attr;
    assert_eq!(entry.attr.mtime, after.mtime, "after the close");
}

/// Between two changes here a folder keeps its time, whether it is still local (its new
/// file queued) or on the server (the batch landed), and each create, unlink or rename in it
/// moves its time on (pjdfstest `open/00.t`, `unlink/00.t`, `rename/00.t`).
#[tokio::test]
async fn a_folder_shows_the_time_of_this_mounts_last_change_in_it() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let root = mindmount_mount::attr::ROOT_INO;
    let folder = h.core.mkdir(root, "d").await.unwrap().attr.ino;
    tokio::time::sleep(CLOCK_STEP).await;
    let (_, opened) = h.core.create(folder, "f", exclusive_mode()).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    let created = h.core.getattr(folder).await.unwrap().attr.mtime;
    h.settle().await;
    let after_batch = h.core.getattr(folder).await.unwrap().attr.mtime;
    assert_eq!(
        created, after_batch,
        "the batch is not a change in the folder"
    );
    tokio::time::sleep(CLOCK_STEP).await;
    h.core
        .rename(folder, "f", folder, "g", false)
        .await
        .unwrap();
    let renamed = h.core.getattr(folder).await.unwrap().attr.mtime;
    assert!(renamed > created, "{renamed:?} vs {created:?}");
    tokio::time::sleep(CLOCK_STEP).await;
    h.core.unlink(folder, "g").await.unwrap();
    let unlinked = h.core.getattr(folder).await.unwrap().attr.mtime;
    assert!(unlinked > renamed, "{unlinked:?} vs {renamed:?}");
    h.settle().await;
    let gone = h.core.getattr(folder).await.unwrap().attr.mtime;
    assert_eq!(
        unlinked, gone,
        "the delete landing is not a change in the folder"
    );
}

/// A rename is a change of the moved file (pjdfstest `rename/00.t`): it shows the move's
/// time, not the time of the content this mount saved before.
#[tokio::test]
async fn a_renamed_file_shows_the_time_of_the_rename() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let root = mindmount_mount::attr::ROOT_INO;
    let (entry, opened) = h.core.create(root, "f", exclusive_mode()).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    let saved = h.core.getattr(entry.attr.ino).await.unwrap().attr.mtime;
    tokio::time::sleep(CLOCK_STEP).await;
    h.core.rename(root, "f", root, "g", false).await.unwrap();
    let moved = h.core.getattr(h.ino("/g").await).await.unwrap().attr.mtime;
    assert!(moved > saved, "{moved:?} vs {saved:?}");
}

/// A renamed folder shows the time of the rename, a local one too (pjdfstest
/// `rename/00.t`).
#[tokio::test]
async fn a_renamed_folder_shows_the_time_of_the_rename() {
    let h = Harness::new().await;
    let root = mindmount_mount::attr::ROOT_INO;
    let made = h.core.mkdir(root, "d").await.unwrap().attr;
    tokio::time::sleep(CLOCK_STEP).await;
    h.core.rename(root, "d", root, "e", false).await.unwrap();
    let moved = h.core.getattr(made.ino).await.unwrap().attr.mtime;
    assert!(moved > made.mtime, "{moved:?} vs {:?}", made.mtime);
}

/// Spec "The queue in the mount's view": a listing drops a name only when this mount removed
/// that name (or moved a folder above it) after the listing was asked for. npm moves a
/// package folder aside and then removes it with `rm -r`: an unlink elsewhere in the moved
/// folder while one of its folders is being listed must not hide that folder's files, or
/// `rm -r` leaves them on the server and its `rmdir` fails with `ENOTEMPTY`.
#[tokio::test]
async fn a_listing_in_a_moved_folder_keeps_its_names_while_a_file_beside_it_is_removed() {
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    for path in ["/pkg/test/a", "/pkg/test/b", "/pkg/index.js"] {
        h.put(path, "x").await;
    }
    let root = mindmount_mount::attr::ROOT_INO;
    h.ino("/pkg").await;
    h.core
        .rename(root, "pkg", root, ".pkg-x", false)
        .await
        .unwrap();
    let moved = h.ino("/.pkg-x").await;
    h.ino("/.pkg-x/index.js").await;
    let test = h.ino("/.pkg-x/test").await;
    let before = h.counts();
    proxy.set(Mode::Hold);
    let core = h.core.clone();
    let listing = tokio::spawn(async move { core.opendir(test).await });
    common::wait_until("the listing is sent", || {
        h.counts().since(&before)[RequestKind::List] == 1
    })
    .await;
    h.core.unlink(moved, "index.js").await.unwrap();
    proxy.set(Mode::Pass);
    let fh = listing.await.unwrap().unwrap();
    let names: Vec<String> = h
        .core
        .readdir(fh, 0)
        .unwrap()
        .into_iter()
        .map(|item| item.name)
        .collect();
    h.core.releasedir(fh);
    assert_eq!(names, [".", "..", "a", "b"]);
    for name in ["a", "b"] {
        h.core.unlink(test, name).await.unwrap();
    }
    assert_eq!(h.core.rmdir(moved, "test").await, Ok(()));
    h.settle().await;
    for path in ["/.pkg-x/test/a", "/.pkg-x/test/b", "/.pkg-x/index.js"] {
        assert!(h.server_lacks(path).await, "{path} is gone");
    }
    assert_eq!(h.core.error_log_text(), "");
}

/// Files closed while a batch is held in `queued_closed_files_hold_no_open_file`.
const FILES_HELD: usize = 50;

/// Open files of this test process in the mount's buffers folder under `work_dir`: the write
/// buffers that core holds.
fn open_buffers(work_dir: &std::path::Path) -> usize {
    let buffers = work_dir.join("buffers");
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|fd| std::fs::read_link(fd.path()).ok())
        .filter(|target| target.starts_with(&buffers))
        .count()
}

/// A queued file's write state outlives its last close (spec "Holding the file"), but not
/// its open temp file: up to two full batches are held, and one open file each would pass
/// the usual limit of 1,024 open files per process (`EMFILE` on every later create).
#[tokio::test]
async fn queued_closed_files_hold_no_open_file() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let hold = h.core.hold_requests(RequestKind::Batch);
    let work_dir = h.core.work_dir().to_owned();
    for i in 0..FILES_HELD {
        h.write_file(&format!("/in-flight-{i}"), b"held")
            .await
            .unwrap();
    }
    let core = h.core.clone();
    let sent = tokio::spawn(async move { core.send_queue_and_wait().await });
    hold.entered().await;
    for i in 0..FILES_HELD {
        h.write_file(&format!("/queued-{i}"), b"held")
            .await
            .unwrap();
    }
    assert_eq!(h.read_file("/queued-0").await.unwrap(), b"held");
    assert_eq!(h.read_file("/in-flight-0").await.unwrap(), b"held");
    assert_eq!(open_buffers(&work_dir), 0, "closed files hold no open file");
    hold.release();
    sent.await.unwrap().unwrap();
    h.settle().await;
    assert_eq!(h.server_bytes("/queued-0").await, b"held");
    assert_eq!(
        h.server_bytes(&format!("/in-flight-{}", FILES_HELD - 1))
            .await,
        b"held"
    );
    assert_eq!(open_buffers(&work_dir), 0);
}

/// Spec "Holding the file": the files held in memory are bounded by bytes, not only by
/// count. A batch of inline-limit files is in flight (64 MiB) and the queue holds 64 MiB
/// more: every one of them holds its content in memory (no open file), and neither a new
/// file nor a queued file growing may add bytes until the batch in flight is through.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_files_held_in_memory_stay_within_two_batches_of_bytes() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    let large = vec![b'l'; DEFAULT_INLINE_MAX_BYTES];
    let half = vec![b'h'; DEFAULT_INLINE_MAX_BYTES / 2];
    let files_per_batch = mindmount_proto::BATCH_MAX_BYTES / DEFAULT_INLINE_MAX_BYTES;
    let hold = h.core.hold_requests(RequestKind::Batch);
    let work_dir = h.core.work_dir().to_owned();
    for i in 0..files_per_batch {
        h.write_file(&format!("/in-flight-{i}"), &large)
            .await
            .unwrap();
    }
    hold.entered().await;
    // The queue's 64 MiB: all but one large file, and two halves in its place.
    for i in 0..files_per_batch - 1 {
        h.write_file(&format!("/queued-{i}"), &large).await.unwrap();
    }
    for name in ["/half-0", "/half-1"] {
        h.write_file(name, &half).await.unwrap();
    }
    assert_eq!(open_buffers(&work_dir), 0, "the 128 MiB held are in memory");
    let core = h.core.clone();
    let grow = h.core.clone();
    let grown = large.clone();
    let new_file = tokio::spawn(async move {
        let (_, opened) = core
            .create(mindmount_mount::attr::ROOT_INO, "next", write_mode())
            .await
            .unwrap();
        core.write(opened.fh, 0, Bytes::from_static(b"x"))
            .await
            .unwrap();
        let closed = core.flush(opened.fh).await;
        core.release(opened.fh).await;
        closed
    });
    let half_0 = h.try_ino("/half-0").await.unwrap().unwrap();
    let growing = tokio::spawn(async move {
        let opened = grow.open(half_0, write_mode()).await.unwrap();
        grow.write(opened.fh, 0, Bytes::from(grown)).await.unwrap();
        let closed = grow.flush(opened.fh).await;
        grow.release(opened.fh).await;
        closed
    });
    tokio::time::sleep(PAST_FIRST_RETRY).await;
    assert!(!new_file.is_finished(), "a new file waits for room");
    assert!(
        !growing.is_finished(),
        "a queued file growing waits for room"
    );
    hold.release();
    for close in [new_file, growing] {
        tokio::time::timeout(Duration::from_secs(60), close)
            .await
            .expect("the close goes on once the held batch is through")
            .unwrap()
            .unwrap();
    }
    h.settle().await;
    assert_eq!(h.server_bytes("/next").await, b"x");
    assert_eq!(h.server_bytes("/half-0").await, large);
    assert_eq!(h.server_bytes("/half-1").await, half);
    assert_eq!(open_buffers(&work_dir), 0);
    assert_eq!(h.core.error_log_text(), "");
}

/// `rm -r` goes back up to a folder with `..`: the kernel opens it (a fresh listing here) and
/// `fstat`s it, and GNU `rm` stops with `fts_read failed: No such file or directory` unless it
/// is still there. Listed while the deletes below it were queued, it still holds `lib` on the
/// server; once they are applied it is gone there, and must stay as a folder this mount
/// emptied until its `rmdir`.
#[tokio::test]
async fn a_folder_listed_while_the_deletes_below_it_are_queued_stays_until_its_rmdir() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/t/pkg/lib/b", "b").await;
    let root = mindmount_mount::attr::ROOT_INO;
    let t = listed_child(&h, root, "t").await;
    let pkg = listed_child(&h, t, "pkg").await;
    let lib = listed_child(&h, pkg, "lib").await;
    let fh = h.core.opendir(lib).await.unwrap();
    h.core.releasedir(fh);
    h.core.unlink(lib, "b").await.unwrap();
    // Back up to `pkg` with `..`, while the delete of `lib/b` is still queued.
    assert_eq!(listed_child(&h, pkg, "lib").await, lib);
    h.settle().await;
    assert!(
        h.server_lacks("/t/pkg").await,
        "the server dropped the emptied folder"
    );
    let again = h.core.getattr(pkg).await;
    assert_eq!(again.map(|entry| entry.attr.ino), Ok(pkg), "fstat of ..");
    assert_eq!(h.core.rmdir(pkg, "lib").await, Ok(()));
    assert_eq!(h.core.getattr(t).await.map(|entry| entry.attr.ino), Ok(t));
    assert_eq!(h.core.rmdir(t, "pkg").await, Ok(()));
    assert_eq!(h.core.rmdir(root, "t").await, Ok(()));
    assert_eq!(h.core.error_log_text(), "");
}

/// `rm -r` right after `cp -r`: a folder made here whose first file lands while a listing of
/// its parent is on its way is in neither half of that listing (not on the server when it
/// answered, no longer local once the file landed). It must be listed, or `rm -r` never
/// removes it and fails on its parent with "Directory not empty".
#[tokio::test]
async fn a_new_folder_whose_first_file_lands_during_a_listing_is_listed() {
    let h = Harness::with_config(|config| {
        config.group_commit_window = NO_WINDOW_END;
    })
    .await;
    h.put("/p/old", "x").await;
    let root = mindmount_mount::attr::ROOT_INO;
    let p = listed_child(&h, root, "p").await;
    h.core.mkdir(p, "x").await.unwrap();
    h.write_file("/p/x/f", b"new").await.unwrap();
    let hold = h.core.hold_answers(RequestKind::List);
    let listing = tokio::spawn({
        let core = h.core.clone();
        async move {
            let fh = core.opendir(p).await.unwrap();
            let names: Vec<String> = core
                .readdir(fh, 0)
                .unwrap()
                .into_iter()
                .map(|item| item.name)
                .collect();
            core.releasedir(fh);
            names
        }
    });
    hold.entered().await; // answered without `x`: its file is not saved yet
    h.settle().await;
    hold.release();
    assert_eq!(listing.await.unwrap(), [".", "..", "old", "x"]);
}
