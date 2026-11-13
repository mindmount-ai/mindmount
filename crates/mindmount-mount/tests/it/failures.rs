use crate::common;

use std::time::{Duration, Instant};

use common::proxy::Mode;
use common::{Harness, PAST_FRESHNESS, short_freshness, write_mode};
use mindmount_mount::attr::{Fh, ROOT_INO};
use mindmount_mount::errno::Errno;
use mindmount_mount::names::STATUS_DIR_NAME;
use mindmount_mount::remote::RequestKind;
use mindmount_mount::{Kind, Lookup};

/// A new file `name` in the mount root holding `content`, not uploaded yet.
async fn dirty_file(h: &Harness, name: &str, content: &'static [u8]) -> Fh {
    let (root, _) = h.parent_and_name("/x").await;
    let (_, opened) = h.core.create(root, name, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, bytes::Bytes::from_static(content))
        .await
        .unwrap();
    opened.fh
}

#[tokio::test]
async fn the_status_file_says_unknown_before_any_request() {
    let h = Harness::new().await;
    let status = h.status_text().await;
    assert!(status.contains("reachable: unknown"), "{status}");
    assert!(status.contains("last_success: never"), "{status}");
}

#[tokio::test]
async fn the_status_file_reports_requests_and_reachability() {
    let h = Harness::new().await;
    h.put("/a", "x").await;
    h.ino("/a").await;
    let status = h.status_text().await;
    assert!(status.contains("reachable: yes"), "{status}");
    assert!(status.contains("requests: stat=1"), "{status}");
    assert!(status.contains("dirty_buffers: 0"), "{status}");
}

#[tokio::test]
async fn the_status_file_counts_dirty_buffers() {
    let h = Harness::new().await;
    let fh = dirty_file(&h, "d.txt", b"x").await;
    assert!(h.status_text().await.contains("dirty_buffers: 1"));
    h.core.flush(fh).await.unwrap();
    h.settle().await;
    assert!(h.status_text().await.contains("dirty_buffers: 0"));
    h.core.release(fh).await;
}

#[tokio::test]
async fn a_stopped_server_fails_fast_and_the_mount_recovers() {
    let (h, proxy) = Harness::behind_proxy().await;
    h.put("/a", "x").await;
    proxy.set(Mode::Refuse);
    let started = Instant::now();
    assert_eq!(h.core.lookup(ROOT_INO, "a").await, Err(Errno::EIO));
    assert!(started.elapsed() < Duration::from_millis(900));
    assert!(h.status_text().await.contains("reachable: no"));
    assert!(h.core.error_log_text().contains("stat /a EIO"));
    proxy.set(Mode::Pass);
    assert!(matches!(
        h.core.lookup(ROOT_INO, "a").await,
        Ok(Lookup::Found(_))
    ));
    assert!(h.status_text().await.contains("reachable: yes"));
}

#[tokio::test]
async fn a_hung_server_times_out_without_blocking_other_requests() {
    let (h, proxy) = Harness::behind_proxy().await;
    h.put("/a", "x").await;
    h.put("/b", "x").await;
    proxy.set(Mode::Hang);
    let core = h.core.clone();
    let hung = tokio::spawn(async move {
        let started = Instant::now();
        (core.lookup(ROOT_INO, "a").await, started.elapsed())
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    proxy.set(Mode::Pass);
    let started = Instant::now();
    assert!(
        matches!(h.core.lookup(ROOT_INO, "b").await, Ok(Lookup::Found(_))),
        "a new connection is not hung"
    );
    assert!(started.elapsed() < Duration::from_millis(500));
    let (result, took) = hung.await.unwrap();
    assert_eq!(result, Err(Errno::ETIMEDOUT));
    assert!(took < Duration::from_secs(3));
}

#[tokio::test]
async fn a_failed_upload_keeps_the_buffer_and_the_next_flush_saves_it() {
    let (h, proxy) = Harness::behind_proxy().await;
    let fh = dirty_file(&h, "kept.txt", b"precious").await;
    proxy.set(Mode::Refuse);
    // A flush only queues the save; fsync sends it and reports the failure.
    assert_eq!(h.core.fsync(fh).await, Err(Errno::EIO));
    proxy.set(Mode::Pass);
    h.core.fsync(fh).await.unwrap();
    h.core.release(fh).await;
    assert_eq!(h.server_bytes("/kept.txt").await, b"precious");
}

#[tokio::test]
async fn shutdown_saves_dirty_buffers() {
    let h = Harness::new().await;
    dirty_file(&h, "late.txt", b"unflushed").await;
    let report = h.core.shutdown(Duration::from_secs(5)).await;
    assert_eq!((report.saved, report.failed.len()), (1, 0));
    assert_eq!(h.server_bytes("/late.txt").await, b"unflushed");
}

#[tokio::test]
async fn shutdown_saves_a_file_whose_save_was_left_to_release() {
    let h = Harness::new().await;
    let (root, _) = h.parent_and_name("/x").await;
    let (_, opened) = h.core.create(root, "touched", write_mode()).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    let report = h.core.shutdown(Duration::from_secs(5)).await;
    assert_eq!((report.saved, report.failed.len()), (1, 0));
    assert_eq!(h.server_bytes("/touched").await, b"");
}

#[tokio::test]
async fn shutdown_reports_what_it_could_not_save_and_keeps_the_buffer() {
    let (h, proxy) = Harness::behind_proxy().await;
    let fh = dirty_file(&h, "stuck.txt", b"stuck").await;
    proxy.set(Mode::Refuse);
    let report = h.core.shutdown(Duration::from_secs(5)).await;
    assert_eq!((report.saved, report.failed.len()), (0, 1));
    assert_eq!(report.failed[0].as_str(), "/stuck.txt");
    assert!(h.core.error_log_text().contains("shutdown /stuck.txt"));
    assert!(
        h.core
            .error_log_text()
            .contains("not saved before shutdown: the save failed with EIO"),
        "{}",
        h.core.error_log_text()
    );
    proxy.set(Mode::Pass);
    h.core.flush(fh).await.unwrap();
    assert_eq!(h.server_bytes("/stuck.txt").await, b"stuck");
}

#[tokio::test]
async fn shutdown_gives_up_at_the_deadline_while_a_flush_hangs() {
    let (h, proxy) = Harness::behind_proxy().await;
    let fh = dirty_file(&h, "slow.txt", b"slow").await;
    proxy.set(Mode::Hang);
    let core = h.core.clone();
    // A flush only queues the save; fsync sends it and waits.
    let flushing = tokio::spawn(async move { core.fsync(fh).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let started = Instant::now();
    let report = h.core.shutdown(Duration::from_millis(300)).await;
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(report.failed.len(), 1);
    // The save is in the batch on the wire: never saved beside it.
    assert!(
        h.core
            .error_log_text()
            .contains("not saved before shutdown: still queued when the deadline passed"),
        "{}",
        h.core.error_log_text()
    );
    assert!(flushing.await.unwrap().is_err());
}

#[tokio::test]
async fn shutdown_does_not_count_an_unlinked_files_buffer_as_saved() {
    let h = Harness::new().await;
    h.put("/gone.txt", "x").await;
    let ino = h.ino("/gone.txt").await;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, bytes::Bytes::from_static(b"y"))
        .await
        .unwrap();
    h.core.unlink(ROOT_INO, "gone.txt").await.unwrap();
    let report = h.core.shutdown(Duration::from_secs(5)).await;
    assert_eq!((report.saved, report.failed.len()), (0, 0));
    assert!(h.server_lacks("/gone.txt").await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_saves_every_dirty_buffer_at_once() {
    let h = Harness::new().await;
    dirty_file(&h, "one.txt", b"1").await;
    dirty_file(&h, "two.txt", b"2").await;
    let hold = h.core.hold_requests(RequestKind::Put);
    let core = h.core.clone();
    let shutdown = tokio::spawn(async move { core.shutdown(Duration::from_secs(10)).await });
    common::wait_until(
        "both saves in flight at once (one slow save must not hold up the others)",
        || h.counts()[RequestKind::Put] >= 2,
    )
    .await;
    hold.release();
    let report = shutdown.await.unwrap();
    assert_eq!((report.saved, report.failed.len()), (2, 0));
}

#[tokio::test]
async fn the_status_file_shows_the_token_expiry() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"exp":2000000000}"#);
    std::fs::write(&token, format!("h.{payload}.s")).unwrap();
    let h = Harness::with_config(|c| c.token_file = Some(token.clone())).await;
    assert!(
        h.status_text()
            .await
            .contains("token_expires: 2033-05-18T03:33:20")
    );
}

#[tokio::test]
async fn the_root_and_the_status_file_stay_reachable_while_the_server_is_down() {
    let (h, proxy) = Harness::behind_proxy_with(short_freshness).await;
    h.put("/a", "x").await;
    let before = h.core.getattr(ROOT_INO).await.unwrap();
    let a = h.ino("/a").await;
    proxy.set(Mode::Refuse);
    tokio::time::sleep(PAST_FRESHNESS).await;

    let root = h.core.getattr(ROOT_INO).await.unwrap();
    assert_eq!(root.attr.kind, Kind::Dir);
    assert_eq!(root.attr.ino, before.attr.ino);
    assert_eq!(
        root.attr.mtime, before.attr.mtime,
        "the root's last record, not a made-up folder"
    );
    let Lookup::Found(status_dir) = h.core.lookup(ROOT_INO, STATUS_DIR_NAME).await.unwrap() else {
        panic!("the status folder is always there");
    };
    assert!(matches!(
        h.core.lookup(status_dir.attr.ino, "status").await,
        Ok(Lookup::Found(_))
    ));
    assert!(h.status_text().await.contains("reachable: no"));
    assert_eq!(
        h.core.getattr(a).await.unwrap_err(),
        Errno::EIO,
        "other entries still report the failure"
    );
}

#[tokio::test]
async fn the_root_answers_at_once_while_the_server_is_known_to_be_down() {
    let (h, proxy) = Harness::behind_proxy_with(short_freshness).await;
    h.put("/a", "x").await;
    h.core.getattr(ROOT_INO).await.unwrap();
    proxy.set(Mode::Hang);
    tokio::time::sleep(PAST_FRESHNESS).await;
    // The first walk finds out (one request timeout); the next ones must not wait for it.
    h.core.getattr(ROOT_INO).await.unwrap();
    let started = Instant::now();
    let root = h.core.getattr(ROOT_INO).await.unwrap();
    assert_eq!(root.attr.kind, Kind::Dir);
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "took {:?}",
        started.elapsed()
    );
}

/// Longer than the old five-second window after a failure.
const LONG_AFTER_FAILURE: Duration = Duration::from_millis(5500);

#[tokio::test]
async fn the_root_keeps_answering_at_once_long_after_the_failure() {
    let (h, proxy) = Harness::behind_proxy_with(short_freshness).await;
    h.put("/a", "x").await;
    h.core.getattr(ROOT_INO).await.unwrap();
    proxy.set(Mode::Hang);
    tokio::time::sleep(PAST_FRESHNESS).await;
    h.core.getattr(ROOT_INO).await.unwrap();
    tokio::time::sleep(LONG_AFTER_FAILURE).await;
    let started = Instant::now();
    h.core.getattr(ROOT_INO).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn the_root_is_a_folder_while_the_server_was_never_reached() {
    let unreachable = common::unreachable_core();
    let root = unreachable.core.getattr(ROOT_INO).await.unwrap();
    assert_eq!(root.attr.kind, Kind::Dir);
}
