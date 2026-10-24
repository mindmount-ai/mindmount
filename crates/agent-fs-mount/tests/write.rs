mod common;

use std::time::Duration;

use agent_fs_mount::attr::Kind;
use agent_fs_mount::errno::Errno;
use agent_fs_mount::remote::RequestKind;
use agent_fs_mount::{OpenMode, SetAttr};
use bytes::Bytes;
use common::proxy::Mode;
use common::{Harness, p};

fn write_mode() -> OpenMode {
    OpenMode {
        write: true,
        ..OpenMode::default()
    }
}

fn truncate_mode() -> OpenMode {
    OpenMode {
        write: true,
        truncate: true,
        ..OpenMode::default()
    }
}

#[tokio::test]
async fn a_python_style_write_creates_the_file_with_one_upload() {
    let h = Harness::new().await;
    let before = h.counts();
    h.write_file("/new.txt", b"hello").await.unwrap();
    assert_eq!(h.counts().since(&before).put, 1);
    assert_eq!(h.server_bytes("/new.txt").await, b"hello");
}

#[tokio::test]
async fn shell_redirection_into_a_new_file_uploads_twice() {
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/out.txt").await;
    let (_, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    let before = h.counts();
    h.core.flush(opened.fh).await.unwrap(); // the shell closes the duplicate descriptor
    assert_eq!(h.server_bytes("/out.txt").await, b"", "created empty first");
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"data"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.counts().since(&before).put, 2);
    assert_eq!(h.server_bytes("/out.txt").await, b"data");
}

#[tokio::test]
async fn truncating_without_writing_commits_on_flush() {
    let h = Harness::new().await;
    h.put("/f.txt", "content").await;
    let ino = h.ino("/f.txt").await;
    let opened = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/f.txt").await, b"");
}

#[tokio::test]
async fn touch_creates_an_empty_file_on_close() {
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/empty").await;
    let (entry, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    assert_eq!((entry.attr.kind, entry.attr.size), (Kind::File, 0));
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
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
    assert_eq!(h.server_bytes("/f.txt").await, b"aXYd");
}

#[tokio::test]
async fn saving_over_a_version_this_mount_did_not_see_is_rejected_and_logged() {
    let h = Harness::new().await;
    h.put("/a.txt", "v1").await;
    assert_eq!(h.read_file("/a.txt").await.unwrap(), b"v1");
    h.put("/a.txt", "v2 from elsewhere").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(
        h.write_file("/a.txt", b"my edit of v1").await,
        Err(Errno::ESTALE)
    );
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
    assert_eq!(h.server_bytes("/a.txt").await, b"mine");
}

#[tokio::test]
async fn an_exclusive_create_of_a_taken_name_is_eexist() {
    let h = Harness::new().await;
    let (root, _) = h.parent_and_name("/x").await;
    h.put("/lock", "held").await; // another mount took it after our lookup said "absent"
    let mode = OpenMode {
        write: true,
        exclusive: true,
        ..OpenMode::default()
    };
    assert_eq!(
        h.core.create(root, "lock", mode).await.unwrap_err(),
        Errno::EEXIST
    );
}

#[tokio::test]
async fn an_exclusive_create_exists_on_the_server_at_once() {
    let h = Harness::new().await;
    let (root, _) = h.parent_and_name("/x").await;
    let mode = OpenMode {
        write: true,
        exclusive: true,
        ..OpenMode::default()
    };
    let (_, opened) = h.core.create(root, "tmpfile", mode).await.unwrap();
    assert!(h.api().stat(&p("/tmpfile")).await.is_ok());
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
    assert!(h.api().stat(&p("/never.txt")).await.is_err());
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

#[tokio::test]
async fn concurrent_opens_for_write_share_one_buffer() {
    let h = Harness::new().await;
    h.put("/shared.txt", "....").await;
    let ino = h.ino("/shared.txt").await;
    // Hold the first open inside its content load, so the second open arrives meanwhile.
    let hold = h.core.hold_requests(RequestKind::Range);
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
    assert_eq!(
        h.core.flush(opened.fh).await,
        Err(Errno::EIO),
        "the response never arrived"
    );
    proxy.set(Mode::Pass);
    let before = h.counts();
    h.core.fsync(opened.fh).await.unwrap();
    assert_eq!(
        h.counts().since(&before).put,
        1,
        "the server replays the saved result"
    );
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/notes.txt").await, b"first");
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
    assert_eq!(h.core.flush(opened.fh).await, Err(Errno::EIO));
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
        h.counts().since(&before).put,
        2,
        "the replayed result, then the newer content"
    );
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/notes.txt").await, b"first+more");
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "no false conflict"
    );
}

#[tokio::test]
async fn truncating_while_an_appends_outcome_is_unknown_waits_for_fsync() {
    let (h, proxy) = Harness::behind_proxy().await;
    h.put("/log.txt", "a\n").await;
    let ino = h.ino("/log.txt").await;
    let append_mode = OpenMode {
        write: true,
        append: true,
        ..OpenMode::default()
    };
    let appender = h.core.open(ino, append_mode).await.unwrap();
    h.core
        .write(appender.fh, 2, Bytes::from_static(b"b\n"))
        .await
        .unwrap();
    proxy.set(Mode::DropResponse);
    assert_eq!(h.core.flush(appender.fh).await, Err(Errno::EIO));
    proxy.set(Mode::Pass);
    // The base version is uncertain until the lost append is settled.
    assert_eq!(
        h.core.open(ino, truncate_mode()).await.unwrap_err(),
        Errno::EIO
    );
    h.core.fsync(appender.fh).await.unwrap();
    let truncated = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core
        .write(truncated.fh, 0, Bytes::from_static(b"new"))
        .await
        .unwrap();
    h.core.flush(truncated.fh).await.unwrap();
    h.core.release(truncated.fh).await;
    h.core.release(appender.fh).await;
    assert_eq!(h.server_bytes("/log.txt").await, b"new");
    assert!(
        !h.core.error_log_text().contains("ESTALE"),
        "no false conflict"
    );
}

// Concurrency model rule 6: loading content for a partial write is chunked.

#[tokio::test]
async fn a_partial_write_to_a_large_file_loads_it_in_one_mib_ranges() {
    let h = Harness::new().await;
    let size = 12 * 1024 * 1024 + 5;
    h.put("/big.bin", vec![7u8; size]).await;
    let ino = h.ino("/big.bin").await;
    let before = h.counts();
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    let used = h.counts().since(&before);
    assert_eq!(
        (used.range, used.get),
        (13, 0),
        "13 version-pinned 1 MiB ranges, no whole GET"
    );
    h.core
        .write(opened.fh, 3, Bytes::from_static(b"XY"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    let saved = h.server_bytes("/big.bin").await;
    assert_eq!(saved.len(), size);
    assert_eq!(&saved[..6], &[7, 7, 7, b'X', b'Y', 7]);
}
