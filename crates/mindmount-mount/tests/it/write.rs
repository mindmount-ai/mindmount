use crate::common;

use std::time::{Duration, SystemTime};

use bytes::Bytes;
use common::proxy::Mode;
use common::{Harness, PAST_FRESHNESS, exclusive_mode, p, truncate_mode, write_mode};
use mindmount_mount::attr::{ERRORS_FILE_INO, Fh, Kind, ROOT_INO, STATUS_FILE_INO, mtime_of};
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;
use mindmount_mount::{Lookup, OpenMode, SetAttr};
use mindmount_proto::api::PrincipalType;
use mindmount_proto::content_hash::ContentHasher;
use mindmount_proto::ids::Version;
use mindmount_proto::wire::CONTENT_HASH_HEADER;

#[tokio::test]
async fn a_python_style_write_creates_the_file_with_one_upload() {
    let h = Harness::new().await;
    let before = h.counts();
    h.write_file("/new.txt", b"hello").await.unwrap();
    h.settle().await;
    assert_eq!(h.counts().since(&before)[RequestKind::Batch], 1);
    assert_eq!(h.server_bytes("/new.txt").await, b"hello");
}

#[tokio::test]
async fn shell_redirection_into_a_new_file_uploads_once() {
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/out.txt").await;
    let (_, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    let before = h.counts();
    h.core.flush(opened.fh).await.unwrap(); // the shell closes the duplicate descriptor
    assert!(
        h.server_lacks("/out.txt").await,
        "nothing written yet, so nothing saved yet"
    );
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"data"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(h.counts().since(&before)[RequestKind::Batch], 1);
    assert_eq!(h.server_bytes("/out.txt").await, b"data");
}

#[tokio::test]
async fn shell_redirection_over_an_existing_file_uploads_once() {
    let h = Harness::new().await;
    h.put("/f.txt", "old").await;
    let ino = h.ino("/f.txt").await;
    let before = h.counts();
    let opened = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"new"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(h.counts().since(&before)[RequestKind::Batch], 1);
    assert_eq!(h.server_bytes("/f.txt").await, b"new");
}

#[tokio::test]
async fn truncating_without_writing_saves_at_release() {
    let h = Harness::new().await;
    h.put("/f.txt", "content").await;
    let ino = h.ino("/f.txt").await;
    let opened = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    assert_eq!(h.server_bytes("/f.txt").await, b"content");
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/f.txt").await, b"");
}

#[tokio::test]
async fn a_truncate_waiting_for_release_reports_the_time_of_the_change() {
    let h = Harness::new().await;
    let saved = h.put("/f.txt", "content").await;
    let server_mtime = mtime_of(&saved);
    let ino = h.ino("/f.txt").await;
    common::wait_until("the clock to pass the server's mtime", || {
        SystemTime::now() > server_mtime
    })
    .await;
    let opened = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    let pending = h.core.getattr(ino).await.unwrap().attr;
    assert!(
        pending.mtime > server_mtime,
        "{pending:?} vs {server_mtime:?}"
    );
    assert_eq!(pending.size, 0);
    h.core.release(opened.fh).await;
    let after = h.core.getattr(ino).await.unwrap().attr;
    assert!(after.mtime > server_mtime, "{after:?} vs {server_mtime:?}");
}

#[tokio::test]
async fn a_create_keeps_its_time_when_its_save_lands_at_release() {
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/new.txt").await;
    let (entry, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    let waiting = h.core.getattr(entry.attr.ino).await.unwrap().attr.mtime;
    assert_eq!(
        entry.attr.mtime, waiting,
        "the kernel caches the create's answer"
    );
    h.core.release(opened.fh).await;
    let saved = h.core.getattr(entry.attr.ino).await.unwrap().attr.mtime;
    assert_eq!(waiting, saved, "our own save is not a change");
}

#[tokio::test]
async fn a_truncate_keeps_its_time_when_its_save_lands_at_release() {
    let h = Harness::new().await;
    h.put("/f.txt", "content").await;
    let ino = h.ino("/f.txt").await;
    let opened = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    let waiting = h.core.getattr(ino).await.unwrap().attr.mtime;
    h.core.release(opened.fh).await;
    let saved = h.core.getattr(ino).await.unwrap().attr.mtime;
    assert_eq!(waiting, saved, "our own save is not a change");
}

#[tokio::test]
async fn another_writers_version_shows_its_own_time_after_our_save() {
    let h = Harness::with_short_freshness().await;
    h.write_file("/f.txt", b"mine").await.unwrap();
    h.settle().await;
    let ino = h.ino("/f.txt").await;
    let ours = h.core.getattr(ino).await.unwrap().attr.mtime;
    let theirs = h.put("/f.txt", "theirs").await;
    tokio::time::sleep(PAST_FRESHNESS).await; // the cached record expires
    let shown = h.core.getattr(ino).await.unwrap().attr.mtime;
    assert_eq!(shown, mtime_of(&theirs));
    assert_ne!(shown, ours);
}

#[tokio::test]
async fn fsync_of_a_truncated_file_saves_at_once() {
    let h = Harness::new().await;
    h.put("/f.txt", "content").await;
    let ino = h.ino("/f.txt").await;
    let opened = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core.fsync(opened.fh).await.unwrap();
    assert_eq!(h.server_bytes("/f.txt").await, b"");
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn a_deferred_save_that_fails_at_release_is_logged() {
    let (h, proxy) = Harness::behind_proxy().await;
    h.put("/f.txt", "content").await;
    let ino = h.ino("/f.txt").await;
    let opened = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    proxy.set(Mode::Refuse);
    h.core.release(opened.fh).await;
    // The release queued the save: it fails when the queue is sent.
    assert_eq!(h.core.send_queue_and_wait().await, Err(Errno::EIO));
    proxy.set(Mode::Pass);
    let log = h.core.error_log_text();
    assert!(log.contains("save /f.txt EIO"), "{log}");
    assert_eq!(log.lines().count(), 1, "one line per failure: {log}");
    assert_eq!(h.server_bytes("/f.txt").await, b"content");
}

#[tokio::test]
async fn touch_creates_an_empty_file_at_release() {
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/empty").await;
    let (entry, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    assert_eq!((entry.attr.kind, entry.attr.size), (Kind::File, 0));
    h.core.flush(opened.fh).await.unwrap();
    assert!(h.server_lacks("/empty").await);
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(
        h.api().stat(&p("/empty")).await.unwrap().size_bytes,
        Some(0)
    );
}

#[tokio::test]
async fn a_partial_overwrite_keeps_the_rest_of_the_file() {
    let h = Harness::new().await;
    h.put("/f.txt", "abcd").await;
    let ino = h.ino("/f.txt").await;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 1, Bytes::from_static(b"XY"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/f.txt").await, b"aXYd");
}

#[tokio::test]
async fn saving_over_a_version_this_mount_did_not_see_is_rejected_and_logged() {
    let h = Harness::with_short_freshness().await;
    h.put("/a.txt", "v1").await;
    assert_eq!(h.read_file("/a.txt").await.unwrap(), b"v1");
    h.put("/a.txt", "v2 from elsewhere").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    // A close only queues the save; fsync sends it and reports the conflict.
    let ino = h.ino("/a.txt").await;
    let opened = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"my edit of v1"))
        .await
        .unwrap();
    assert_eq!(h.core.fsync(opened.fh).await, Err(Errno::ESTALE));
    h.core.release(opened.fh).await;
    assert_eq!(
        h.server_bytes("/a.txt").await,
        b"v2 from elsewhere",
        "nothing overwritten"
    );
    let log = h.core.error_log_text();
    assert!(log.contains("save /a.txt ESTALE"), "{log}");
    assert!(log.contains("base="), "{log}");
}

#[tokio::test]
async fn overwriting_without_reading_is_last_writer_wins() {
    let h = Harness::new().await;
    h.put("/a.txt", "v1").await;
    h.put("/a.txt", "v2").await;
    h.write_file("/a.txt", b"mine").await.unwrap();
    h.settle().await;
    assert_eq!(h.server_bytes("/a.txt").await, b"mine");
}

#[tokio::test]
async fn an_immediate_claim_of_a_taken_name_is_eexist() {
    let h = Harness::new().await;
    let (root, _) = h.parent_and_name("/x").await;
    h.put("/held.lock", "held").await; // another mount took it after our lookup said "absent"
    assert_eq!(
        h.core
            .create(root, "held.lock", exclusive_mode())
            .await
            .unwrap_err(),
        Errno::EEXIST
    );
}

#[tokio::test]
async fn an_immediate_claim_exists_on_the_server_at_once() {
    let h = Harness::new().await;
    let (root, _) = h.parent_and_name("/x").await;
    let (_, opened) = h
        .core
        .create(root, "tmpfile.lock", exclusive_mode())
        .await
        .unwrap();
    assert!(h.api().stat(&p("/tmpfile.lock")).await.is_ok());
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn an_exclusive_create_answers_with_the_times_getattr_reports() {
    let h = Harness::new().await;
    let (root, _) = h.parent_and_name("/x").await;
    let (entry, opened) = h.core.create(root, "made", exclusive_mode()).await.unwrap();
    let later = h.core.getattr(entry.attr.ino).await.unwrap().attr;
    assert_eq!(
        entry.attr.mtime, later.mtime,
        "the kernel caches the create's answer"
    );
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn getattr_reports_the_size_being_written() {
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/grow.txt").await;
    let (entry, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"0123456789"))
        .await
        .unwrap();
    assert_eq!(h.core.getattr(entry.attr.ino).await.unwrap().attr.size, 10);
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn release_never_uploads_and_reports_discarded_changes() {
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/never.txt").await;
    let (_, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"x"))
        .await
        .unwrap();
    h.core.release(opened.fh).await;
    assert!(h.server_lacks("/never.txt").await);
    assert!(
        h.core
            .error_log_text()
            .contains("unsaved changes discarded")
    );
}

#[tokio::test]
async fn truncate_without_an_open_handle_saves_immediately() {
    let h = Harness::new().await;
    h.put("/t.txt", "hello").await;
    let ino = h.ino("/t.txt").await;
    let entry = h
        .core
        .setattr(ino, None, SetAttr { size: Some(2) })
        .await
        .unwrap();
    assert_eq!(entry.attr.size, 2);
    assert_eq!(h.server_bytes("/t.txt").await, b"he");
}

#[tokio::test]
async fn a_read_only_mount_refuses_writes_without_a_request() {
    let h = Harness::with_config(|c| c.read_only = true).await;
    h.put("/a.txt", "x").await;
    let ino = h.ino("/a.txt").await;
    let before = h.counts();
    assert_eq!(
        h.core.open(ino, write_mode()).await.unwrap_err(),
        Errno::EROFS
    );
    let (root, _) = h.parent_and_name("/b").await;
    assert_eq!(
        h.core.create(root, "b", write_mode()).await.unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(h.counts().since(&before).total(), 0);
}

#[tokio::test]
async fn rejected_names_are_eperm_without_a_request() {
    let h = Harness::new().await;
    let (root, _) = h.parent_and_name("/x").await;
    let before = h.counts();
    for name in [".notes.md.swp", "4913", "notes.md~"] {
        assert_eq!(
            h.core.create(root, name, write_mode()).await.unwrap_err(),
            Errno::EPERM,
            "{name}"
        );
    }
    assert_eq!(h.counts().since(&before).total(), 0);
}

#[tokio::test]
async fn closing_a_deleted_files_last_handle_keeps_a_new_file_at_its_name() {
    let h = Harness::new().await;
    h.put("/a.txt", "old").await;
    let ino = h.ino("/a.txt").await;
    let old = h.core.open(ino, write_mode()).await.unwrap();
    h.api().delete(&p("/a.txt")).await.unwrap(); // deleted by another mount
    let (root, name) = h.parent_and_name("/a.txt").await;
    let (_, new) = h.core.create(root, &name, write_mode()).await.unwrap();
    h.core.release(old.fh).await;
    h.core
        .write(new.fh, 0, Bytes::from_static(b"new"))
        .await
        .unwrap();
    h.core.flush(new.fh).await.unwrap();
    h.core.release(new.fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/a.txt").await, b"new");
}

// Concurrency model rule 3: read your own writes.

#[tokio::test]
async fn a_reader_sees_a_new_files_content_before_it_is_saved() {
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/fresh.txt").await;
    let (entry, writer) = h.core.create(root, &name, write_mode()).await.unwrap();
    h.core
        .write(writer.fh, 0, Bytes::from_static(b"draft"))
        .await
        .unwrap();
    let before = h.counts();
    let reader = h
        .core
        .open(entry.attr.ino, OpenMode::read_only())
        .await
        .unwrap();
    assert_eq!(&h.core.read(reader.fh, 0, 100).await.unwrap()[..], b"draft");
    assert_eq!(
        h.counts().since(&before).total(),
        0,
        "served from this mount's buffer"
    );
    h.core.release(reader.fh).await;
    h.core.flush(writer.fh).await.unwrap();
    h.core.release(writer.fh).await;
}

#[tokio::test]
async fn a_reader_sees_unsaved_changes_to_an_existing_file() {
    let h = Harness::new().await;
    h.put("/f.txt", "server version").await;
    let ino = h.ino("/f.txt").await;
    let writer = h.core.open(ino, write_mode()).await.unwrap();
    h.core
        .write(writer.fh, 0, Bytes::from_static(b"SERVER"))
        .await
        .unwrap();
    let reader = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    assert_eq!(
        &h.core.read(reader.fh, 0, 100).await.unwrap()[..],
        b"SERVER version"
    );
    h.core.release(reader.fh).await;
    h.core.flush(writer.fh).await.unwrap();
    h.core.release(writer.fh).await;
}

// Concurrency model rule 1: one write state per file, set up under the file's InodeLock.

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_opens_for_write_share_one_buffer() {
    let h = Harness::with_short_freshness().await;
    h.put("/shared.txt", "....").await;
    let ino = h.ino("/shared.txt").await;
    // Hold the first open inside its metadata lookup (the record is stale by then), so the
    // second open arrives meanwhile.
    tokio::time::sleep(PAST_FRESHNESS).await;
    let hold = h.core.hold_requests(RequestKind::Stat);
    let first = tokio::spawn({
        let core = h.core.clone();
        async move { core.open(ino, write_mode()).await }
    });
    hold.entered().await;
    let second = tokio::spawn({
        let core = h.core.clone();
        async move { core.open(ino, write_mode()).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !second.is_finished(),
        "the second open waits for the first to set up the buffer"
    );
    hold.release();
    let first = first.await.unwrap().unwrap();
    let second = second.await.unwrap().unwrap();
    h.core
        .write(first.fh, 0, Bytes::from_static(b"ab"))
        .await
        .unwrap();
    h.core
        .write(second.fh, 2, Bytes::from_static(b"cd"))
        .await
        .unwrap();
    h.core.flush(first.fh).await.unwrap();
    h.core.flush(second.fh).await.unwrap();
    h.core.release(first.fh).await;
    h.core.release(second.fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/shared.txt").await, b"abcd");
    assert!(!h.core.error_log_text().contains("ESTALE"));
}

// Concurrency model rule 4: a pending upload keeps its key.

#[tokio::test]
async fn a_lost_save_response_retried_without_changes_is_one_replay() {
    let (h, proxy) = Harness::behind_proxy().await;
    h.put("/notes.txt", "v1").await;
    let ino = h.ino("/notes.txt").await;
    let opened = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"first"))
        .await
        .unwrap();
    proxy.set(Mode::DropResponse);
    // A flush only queues the save; fsync sends it and reports the lost answer.
    assert_eq!(
        h.core.fsync(opened.fh).await,
        Err(Errno::EIO),
        "the response never arrived"
    );
    proxy.set(Mode::Pass);
    let before = h.counts();
    h.core.fsync(opened.fh).await.unwrap();
    assert_eq!(
        h.counts().since(&before)[RequestKind::Put],
        0,
        "the queue resends it with its key"
    );
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/notes.txt").await, b"first");
    let record = h.api().stat(&p("/notes.txt")).await.unwrap();
    assert_eq!(
        record.version,
        Some(Version::new(2)),
        "the server replays the saved result: one new version"
    );
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "no false conflict"
    );
}

#[tokio::test]
async fn a_lost_save_response_followed_by_more_writes_saves_the_newer_content() {
    let (h, proxy) = Harness::behind_proxy().await;
    h.put("/notes.txt", "v1").await;
    let ino = h.ino("/notes.txt").await;
    let opened = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"first"))
        .await
        .unwrap();
    proxy.set(Mode::DropResponse);
    // A flush only queues the save; fsync sends it and reports the lost answer.
    assert_eq!(h.core.fsync(opened.fh).await, Err(Errno::EIO));
    proxy.set(Mode::Pass);
    assert_eq!(
        h.server_bytes("/notes.txt").await,
        b"first",
        "the lost save was applied"
    );
    h.core
        .write(opened.fh, 5, Bytes::from_static(b"+more"))
        .await
        .unwrap();
    let before = h.counts();
    h.core.fsync(opened.fh).await.unwrap();
    assert_eq!(
        h.counts().since(&before)[RequestKind::Put],
        0,
        "the queue resends it with its key"
    );
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/notes.txt").await, b"first+more");
    let record = h.api().stat(&p("/notes.txt")).await.unwrap();
    assert_eq!(
        record.version,
        Some(Version::new(3)),
        "the replayed result, then the newer content"
    );
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "no false conflict"
    );
}

/// Server spec: a retry under one key sends the same flags. A save at the whole-file limit
/// (no `?manifest`) lands with its answer lost, then the buffer grows past the limit: the
/// retry still asks for no manifest, so the replayed answer decodes, and the newer bytes are
/// saved on top of it.
#[tokio::test]
async fn a_lost_save_retried_after_growing_past_the_whole_file_limit_saves_the_buffer() {
    // Over the inline limit, so the save is a direct `PUT`; small enough for the proxy's
    // 1 s client timeouts.
    const WHOLE_FILE_MAX_BYTES: usize = 1 << 20;
    let (h, proxy) = Harness::behind_proxy_with(|config| {
        config.whole_file_max_bytes = WHOLE_FILE_MAX_BYTES as u64;
    })
    .await;
    h.put("/big.bin", "v1").await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, truncate_mode()).await.unwrap();
    let mut expected = vec![b'a'; WHOLE_FILE_MAX_BYTES - 1];
    h.core
        .write(opened.fh, 0, Bytes::from(expected.clone()))
        .await
        .unwrap();
    proxy.set(Mode::DropResponse);
    assert_eq!(
        h.core.fsync(opened.fh).await,
        Err(Errno::EIO),
        "the response never arrived"
    );
    proxy.set(Mode::Pass);
    let tail = b"grown";
    h.core
        .write(opened.fh, expected.len() as u64, Bytes::from_static(tail))
        .await
        .unwrap();
    expected.extend_from_slice(tail);
    h.core
        .fsync(opened.fh)
        .await
        .expect("the replay, then the newer content");
    h.core.release(opened.fh).await;
    h.settle().await;
    assert!(h.server_bytes("/big.bin").await == expected);
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "no false conflict: {}",
        h.core.error_log_text()
    );
}

/// A save whose response is lost while the file stays open (`Mode::DropResponse`).
async fn lose_a_save_response(h: &Harness, proxy: &common::proxy::Proxy, path: &str) -> Fh {
    h.put(path, "v1").await;
    let ino = h.ino(path).await;
    let opened = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"first"))
        .await
        .unwrap();
    proxy.set(Mode::DropResponse);
    // A flush only queues the save; fsync sends it and reports the lost answer.
    assert_eq!(h.core.fsync(opened.fh).await, Err(Errno::EIO));
    proxy.set(Mode::Pass);
    opened.fh
}

/// A lost save stays pending at an `O_RDWR` open: the open joins the state without a
/// request.
#[tokio::test]
async fn an_rdwr_open_after_a_lost_whole_file_save_makes_no_request() {
    let (h, proxy) = Harness::behind_proxy().await;
    let fh = lose_a_save_response(&h, &proxy, "/notes.txt").await;
    let ino = h.ino("/notes.txt").await;
    let rdwr = OpenMode {
        read: true,
        write: true,
        ..OpenMode::default()
    };
    let before = h.counts();
    let opened = h
        .core
        .open(ino, rdwr)
        .await
        .expect("the open joins the state");
    assert_eq!(h.counts().since(&before).total(), 0);
    h.core.release(opened.fh).await;
    h.core.release(fh).await;
}

#[tokio::test]
async fn a_rename_after_a_lost_save_response_settles_it_first() {
    let (h, proxy) = Harness::behind_proxy().await;
    let fh = lose_a_save_response(&h, &proxy, "/notes.txt").await;
    let root = mindmount_mount::attr::ROOT_INO;
    h.core
        .rename(root, "notes.txt", root, "moved.txt", false)
        .await
        .unwrap();
    h.core
        .write(fh, 5, Bytes::from_static(b"+more"))
        .await
        .unwrap();
    h.core.fsync(fh).await.unwrap();
    h.core.release(fh).await;
    assert_eq!(h.server_bytes("/moved.txt").await, b"first+more");
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "no false conflict"
    );
}

#[tokio::test]
async fn an_unlink_after_a_lost_save_response_settles_it_first() {
    let (h, proxy) = Harness::behind_proxy().await;
    let fh = lose_a_save_response(&h, &proxy, "/notes.txt").await;
    let root = mindmount_mount::attr::ROOT_INO;
    h.core.unlink(root, "notes.txt").await.unwrap();
    h.core.release(fh).await;
    h.settle().await;
    assert!(h.server_lacks("/notes.txt").await);
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "no false conflict"
    );
}

/// The pending key survives an `O_TRUNC` open (Concurrency model rule 4): the server
/// answers its retry with the lost save, and the truncated content is saved on top of it.
#[tokio::test]
async fn truncating_after_a_lost_save_response_keeps_its_key() {
    let (h, proxy) = Harness::behind_proxy().await;
    let fh = lose_a_save_response(&h, &proxy, "/log.txt").await;
    let ino = h.ino("/log.txt").await;
    let truncated = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core
        .write(truncated.fh, 0, Bytes::from_static(b"new"))
        .await
        .unwrap();
    h.core.fsync(truncated.fh).await.unwrap();
    h.core.release(truncated.fh).await;
    h.core.release(fh).await;
    assert_eq!(h.server_bytes("/log.txt").await, b"new");
    let record = h.api().stat(&p("/log.txt")).await.unwrap();
    assert_eq!(
        record.version,
        Some(Version::new(3)),
        "the replayed save, then the truncated content"
    );
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "no false conflict"
    );
}

// Local limits and handle kinds.

#[tokio::test]
async fn writing_past_the_largest_file_size_is_efbig() {
    const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024 * 1024;
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/huge").await;
    let (entry, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    assert_eq!(
        h.core
            .write(opened.fh, MAX_FILE_BYTES, Bytes::from_static(b"x"))
            .await,
        Err(Errno::EFBIG)
    );
    let too_big = SetAttr {
        size: Some(MAX_FILE_BYTES + 1),
    };
    assert_eq!(
        h.core
            .setattr(entry.attr.ino, None, too_big)
            .await
            .unwrap_err(),
        Errno::EFBIG
    );
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn a_write_to_a_released_handle_is_discarded_and_logged_once() {
    let h = Harness::new().await;
    h.put("/f.txt", "x").await;
    let ino = h.ino("/f.txt").await;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    h.core.release(opened.fh).await;
    for _ in 0..2 {
        assert_eq!(
            h.core.write(opened.fh, 0, Bytes::from_static(b"y")).await,
            Err(Errno::EBADF)
        );
    }
    let log = h.core.error_log_text();
    assert_eq!(log.matches("write /f.txt EBADF").count(), 1, "{log}");
    assert_eq!(h.server_bytes("/f.txt").await, b"x");
}

#[tokio::test]
async fn truncating_a_status_file_is_erofs() {
    let h = Harness::new().await;
    for ino in [ERRORS_FILE_INO, STATUS_FILE_INO] {
        assert_eq!(
            h.core
                .setattr(ino, None, SetAttr { size: Some(0) })
                .await
                .unwrap_err(),
            Errno::EROFS
        );
    }
}

#[tokio::test]
async fn writing_through_a_read_only_handle_is_ebadf() {
    let h = Harness::new().await;
    h.put("/f.txt", "x").await;
    let ino = h.ino("/f.txt").await;
    let reader = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    assert_eq!(
        h.core.write(reader.fh, 0, Bytes::from_static(b"y")).await,
        Err(Errno::EBADF)
    );
    h.core.release(reader.fh).await;
}

#[tokio::test]
async fn saving_a_large_file_does_not_copy_it_into_the_content_cache() {
    let h = Harness::new().await;
    h.put("/big.bin", vec![7u8; 12 * 1024 * 1024]).await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"X"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    let whole: Vec<_> = h
        .cached_content_files()
        .into_iter()
        .filter(|(name, _)| name.ends_with("-whole"))
        .collect();
    assert!(whole.is_empty(), "{whole:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn getattr_during_an_upload_reports_the_size_being_written() {
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/up.txt").await;
    let (entry, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"0123456789"))
        .await
        .unwrap();
    let hold = h.core.hold_requests(RequestKind::Batch);
    let flush = tokio::spawn({
        let core = h.core.clone();
        async move { core.flush(opened.fh).await }
    });
    hold.entered().await;
    assert_eq!(h.core.getattr(entry.attr.ino).await.unwrap().attr.size, 10);
    hold.release();
    flush.await.unwrap().unwrap();
    h.core.release(opened.fh).await;
}

// Spec "Lost saves": a rejected save's buffer is discarded.

/// Reads v1 through the mount, lets another writer save v2, then saves an edit of v1
/// through a read-write handle that is left open. Returns that handle. `h` must use
/// `short_freshness`: the helper waits `PAST_FRESHNESS` for the v1 record to expire.
async fn lose_a_save(h: &Harness, path: &str) -> Fh {
    h.put(path, "v1").await;
    assert_eq!(h.read_file(path).await.unwrap(), b"v1");
    h.put(path, "v2 from elsewhere").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    let ino = h.ino(path).await;
    let mode = OpenMode {
        read: true,
        ..truncate_mode()
    };
    let opened = h.core.open(ino, mode).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"my edit of v1"))
        .await
        .unwrap();
    // A flush only queues the save; fsync sends it and reports the conflict.
    assert_eq!(h.core.fsync(opened.fh).await, Err(Errno::ESTALE));
    opened.fh
}

#[tokio::test]
async fn a_read_only_open_after_a_rejected_save_reads_the_server() {
    let h = Harness::with_short_freshness().await;
    let lost = lose_a_save(&h, "/a.txt").await;
    assert_eq!(h.read_file("/a.txt").await.unwrap(), b"v2 from elsewhere");
    h.core.release(lost).await;
}

#[tokio::test]
async fn reads_on_a_rejected_saves_handles_are_estale() {
    let h = Harness::with_short_freshness().await;
    let lost = lose_a_save(&h, "/a.txt").await;
    assert_eq!(h.core.read(lost, 0, 100).await, Err(Errno::ESTALE));
    h.core.release(lost).await;
}

#[tokio::test]
async fn a_write_open_after_a_rejected_save_starts_a_fresh_buffer() {
    let h = Harness::with_short_freshness().await;
    let lost = lose_a_save(&h, "/a.txt").await;
    assert_eq!(h.read_file("/a.txt").await.unwrap(), b"v2 from elsewhere");
    let ino = h.ino("/a.txt").await;
    let redo = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core
        .write(redo.fh, 0, Bytes::from_static(b"redone on v2"))
        .await
        .unwrap();
    h.core.release(lost).await; // must not drop the fresh buffer
    h.core.flush(redo.fh).await.unwrap();
    h.core.release(redo.fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/a.txt").await, b"redone on v2");
}

// The base ETag of a read-write open is the version it loaded (the mount read it).

#[tokio::test]
async fn a_read_write_open_saves_over_the_version_it_loaded() {
    let h = Harness::with_short_freshness().await;
    h.put("/a.txt", "v1").await;
    assert_eq!(h.read_file("/a.txt").await.unwrap(), b"v1");
    h.put("/a.txt", "v8").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    let ino = h.ino("/a.txt").await;
    let mode = OpenMode {
        read: true,
        write: true,
        ..OpenMode::default()
    };
    let opened = h.core.open(ino, mode).await.unwrap();
    assert_eq!(&h.core.read(opened.fh, 0, 100).await.unwrap()[..], b"v8");
    h.core
        .write(opened.fh, 2, Bytes::from_static(b"+mine"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/a.txt").await, b"v8+mine");
}

#[tokio::test]
async fn a_write_only_partial_overwrite_after_an_unseen_change_is_rejected() {
    let h = Harness::with_short_freshness().await;
    h.put("/a.txt", "v1").await;
    assert_eq!(h.read_file("/a.txt").await.unwrap(), b"v1");
    h.put("/a.txt", "v8").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    let ino = h.ino("/a.txt").await;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"V"))
        .await
        .unwrap();
    // A flush only queues the save; fsync sends it and reports the conflict.
    assert_eq!(h.core.fsync(opened.fh).await, Err(Errno::ESTALE));
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/a.txt").await, b"v8");
}

// Concurrency model rule 6: the holes a full upload fetches are read in chunks.

#[tokio::test]
async fn a_large_rewrite_of_a_large_file_reads_its_holes_in_one_mib_ranges_at_the_save() {
    let h = Harness::new().await;
    let size = 12 * 1024 * 1024 + 5;
    h.put("/big.bin", vec![7u8; size]).await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    // Over half the file changes: a full upload, not a delta.
    let changed = 6 * 1024 * 1024 + 3;
    h.core
        .write(opened.fh, 0, Bytes::from(vec![b'X'; changed]))
        .await
        .unwrap();
    let before = h.counts();
    h.core.flush(opened.fh).await.unwrap();
    let used = h.counts().since(&before);
    assert_eq!(
        (
            used[RequestKind::Range],
            used[RequestKind::Get],
            used[RequestKind::Put]
        ),
        (7, 0, 1),
        "the 7 version-pinned 1 MiB ranges past the change, no whole GET, one upload"
    );
    h.core.release(opened.fh).await;
    let saved = h.server_bytes("/big.bin").await;
    assert_eq!(saved.len(), size);
    assert!(saved[..changed].iter().all(|&byte| byte == b'X'));
    assert!(saved[changed..].iter().all(|&byte| byte == 7));
}

#[tokio::test]
async fn a_write_handle_on_a_file_replaced_by_a_folder_saves_nothing() {
    let h = Harness::with_short_freshness().await;
    h.put("/w", "old").await;
    let ino = h.ino("/w").await;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"new"))
        .await
        .unwrap();
    h.api().delete(&p("/w")).await.unwrap();
    h.put("/w/inner", "x").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    assert_eq!(
        h.core.getattr(h.ino("/w").await).await.unwrap().attr.kind,
        Kind::Dir
    );

    let before = h.counts();
    assert_eq!(h.core.flush(opened.fh).await, Ok(()));
    h.core.release(opened.fh).await;
    assert_eq!(
        h.counts().since(&before)[RequestKind::Put],
        0,
        "the old file is an orphan"
    );
    assert_eq!(h.server_bytes("/w/inner").await, b"x");
}

/// B-28: local entries win in a listing as in `lookup`. A listing that shows another kind at
/// a local folder keeps it, so the unsaved file below it still saves or fails loudly; it is
/// never silently dropped.
#[tokio::test]
async fn a_listing_of_a_file_at_a_local_folder_keeps_the_unsaved_file_below() {
    let h = Harness::with_short_freshness().await;
    let folder = h.core.mkdir(ROOT_INO, "d").await.unwrap().attr.ino;
    let (_, opened) = h.core.create(folder, "f", write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"unsaved"))
        .await
        .unwrap();
    h.put("/d", "another client's file").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    assert!(h.names_in(ROOT_INO).await.contains(&"d".to_owned()));

    // A flush only queues the save; fsync sends it and reports the failure.
    let flushed = h.core.fsync(opened.fh).await;
    h.core.release(opened.fh).await;
    assert!(
        flushed.is_err(),
        "the save cannot land below a file and says so"
    );
}

/// B-28, the same for a pending create the server now lists as a folder.
#[tokio::test]
async fn a_listing_of_a_folder_at_a_pending_create_keeps_its_unsaved_bytes() {
    let h = Harness::with_short_freshness().await;
    let (_, opened) = h.core.create(ROOT_INO, "g", write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"unsaved"))
        .await
        .unwrap();
    h.put("/g/x", "another client's file").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    assert!(h.names_in(ROOT_INO).await.contains(&"g".to_owned()));

    // A flush only queues the save; fsync sends it and reports the failure.
    let flushed = h.core.fsync(opened.fh).await;
    h.core.release(opened.fh).await;
    assert!(flushed.is_err(), "the save meets the folder and says so");
}

/// B-28 with X-7: a local folder that still has a record from when it was a server folder
/// (this mount emptied it) is not adopted when the server now lists a file at its name, so
/// the unsaved file below it still fails loudly instead of being dropped.
#[tokio::test]
async fn a_listing_of_a_file_at_an_emptied_folder_keeps_the_unsaved_file_below() {
    let h = Harness::with_short_freshness().await;
    h.put("/d/old", "x").await;
    let folder = h.ino("/d").await;
    h.ino("/d/old").await;
    h.core.unlink(folder, "old").await.unwrap(); // `/d` is kept as a local folder
    h.settle().await;
    let (_, opened) = h.core.create(folder, "f", write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"unsaved"))
        .await
        .unwrap();
    h.put("/d", "another client's file").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    assert!(h.names_in(ROOT_INO).await.contains(&"d".to_owned()));
    let before = h.counts();
    assert_eq!(h.names_in(folder).await, [".", "..", "f"]);
    assert_eq!(
        h.counts().since(&before).total(),
        0,
        "a local folder now (not adopted): listed without asking the server"
    );

    // A flush only queues the save; fsync sends it and reports the failure.
    let flushed = h.core.fsync(opened.fh).await;
    h.core.release(opened.fh).await;
    assert!(
        flushed.is_err(),
        "the save cannot land below a file and says so"
    );
    let shown = h.core.lookup(ROOT_INO, "d").await.unwrap();
    assert!(
        matches!(shown, Lookup::Found(entry) if entry.attr.kind == Kind::File && entry.attr.ino != folder),
        "with nothing unsaved below, the folder is handed back and the server's file shows"
    );
}

/// The folders between the replaced one and the unsaved file are kept too, so the file stays
/// reachable by name (to be moved out and saved).
#[tokio::test]
async fn an_unsaved_file_deep_below_a_folder_replaced_by_a_file_stays_reachable() {
    let h = Harness::with_short_freshness().await;
    let other = h.second_mount();
    h.put("/d/e/x", "x").await;
    let middle = h.ino("/d/e").await;
    let (_, opened) = h.core.create(middle, "f", write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"unsaved"))
        .await
        .unwrap();
    let (parent, name) = other.parent_and_name("/d/e/x").await;
    other.core.unlink(parent, &name).await.unwrap();
    other.settle().await;
    h.put("/d", "another client's file").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    assert!(h.names_in(ROOT_INO).await.contains(&"d".to_owned()));

    let folder = h.ino("/d").await;
    assert_eq!(h.names_in(folder).await, [".", "..", "e"]);
    assert!(matches!(
        h.core.lookup(folder, "e").await.unwrap(),
        Lookup::Found(entry) if entry.attr.ino == middle
    ));
    // A flush only queues the save; fsync sends it and reports the failure.
    let flushed = h.core.fsync(opened.fh).await;
    h.core.release(opened.fh).await;
    assert!(flushed.is_err(), "the save cannot land below a file");
}

/// X-5: the folder's fresh record says it is not writable, so no request is worth sending.
#[tokio::test]
async fn a_create_in_a_read_only_folder_is_refused_at_once() {
    let h = Harness::as_user("alice").await;
    h.put("/ro/seed", "x").await;
    h.server
        .set_acl("/ro", &[(PrincipalType::User, "alice", true, false)])
        .await;
    let ro = h.ino("/ro").await;
    let before = h.counts();
    assert_eq!(
        h.core.create(ro, "x", write_mode()).await.err(),
        Some(Errno::EACCES)
    );
    assert_eq!(h.core.mkdir(ro, "d").await.err(), Some(Errno::EACCES));
    assert_eq!(h.counts(), before, "no request was sent");
}

/// X-5's safety rule: only a fresh record refuses. An expired record, or none (this mount's
/// own save in the folder drops it), never gives `EACCES`: the server decides at the save.
#[tokio::test]
async fn a_create_without_a_fresh_parent_record_is_never_refused() {
    let h = Harness::build(Some("alice"), common::short_freshness).await;
    h.put("/ro/seed", "x").await;
    h.server
        .set_acl("/ro", &[(PrincipalType::User, "alice", true, false)])
        .await;
    let ro = h.ino("/ro").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    let (_, expired) = h
        .core
        .create(ro, "expired", write_mode())
        .await
        .expect("an expired record does not refuse");
    h.core.release(expired.fh).await;

    h.put("/rw/seed", "x").await;
    let rw = h.ino("/rw").await;
    h.write_file("/rw/own", b"saved").await.unwrap();
    h.server
        .set_acl("/rw", &[(PrincipalType::User, "alice", true, false)])
        .await;
    let (_, missing) = h
        .core
        .create(rw, "missing", write_mode())
        .await
        .expect("a missing record does not refuse");
    h.core.release(missing.fh).await;
}

/// A folder whose record came from a subtree prefetch inherits the walk root's `can_write`:
/// the answer follows the record the mount has.
#[tokio::test]
async fn a_create_in_a_prefetched_folder_follows_its_record() {
    let h = Harness::new().await;
    h.put("/p/q/r/seed", "x").await;
    for folder in ["/p", "/p/q", "/p/q/r"] {
        let fh = h.core.opendir(h.ino(folder).await).await.unwrap();
        h.core.releasedir(fh);
    }
    assert_eq!(h.counts()[RequestKind::ReadBatch], 1);
    let folder = h.ino("/p/q/r").await;
    assert!(h.core.create(folder, "x", write_mode()).await.is_ok());
}

/// A full upload sends the content hash of what it uploads, which the server checks
/// (large-file writes spec, section 5.3). Over the inline limit, the save is a direct `PUT`.
#[tokio::test]
async fn a_full_upload_sends_the_content_hash() {
    let (h, proxy) = Harness::behind_proxy().await;
    let body: Vec<u8> = (0..mindmount_proto::DEFAULT_INLINE_MAX_BYTES * 4)
        .map(|at| u8::try_from(at % 251).unwrap())
        .collect();
    h.write_file("/big.bin", &body).await.unwrap();
    h.settle().await;
    let mut hasher = ContentHasher::new();
    hasher.update(&body);
    let (hash, _) = hasher.finish();
    let puts: Vec<String> = proxy
        .request_heads()
        .into_iter()
        .filter(|head| head.starts_with("put "))
        .collect();
    assert_eq!(puts.len(), 1, "{puts:?}");
    assert!(
        puts[0].contains(&format!("\r\n{CONTENT_HASH_HEADER}: {}\r\n", hash.to_hex())),
        "{}",
        puts[0]
    );
    assert_eq!(h.server_bytes("/big.bin").await, body);
}
