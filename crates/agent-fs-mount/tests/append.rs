mod common;

use std::time::Duration;

use agent_fs_mount::OpenMode;
use agent_fs_mount::errno::Errno;
use agent_fs_mount::remote::RequestKind;
use bytes::Bytes;
use common::Harness;
use common::proxy::Mode;

fn append_mode() -> OpenMode {
    OpenMode {
        write: true,
        append: true,
        ..OpenMode::default()
    }
}

fn csv(rows: usize) -> Vec<u8> {
    (0..rows)
        .flat_map(|i| format!("{i},value-{i}\n").into_bytes())
        .collect()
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

#[tokio::test]
async fn appending_to_a_large_file_sends_only_the_new_bytes_in_one_request() {
    let h = Harness::new().await;
    let data = csv(200_000); // ~3 MB, blob-stored
    h.put("/big.csv", data.clone()).await;
    let before = h.counts();
    append_line(&h, "/big.csv", b"new,row\n").await.unwrap();
    let used = h.counts().since(&before);
    assert_eq!(
        (
            used[RequestKind::Append],
            used[RequestKind::Get],
            used[RequestKind::Range],
            used[RequestKind::Put]
        ),
        (1, 0, 0, 0)
    );
    let mut expected = data;
    expected.extend_from_slice(b"new,row\n");
    assert_eq!(h.server_bytes("/big.csv").await, expected);
}

#[tokio::test]
async fn two_appends_in_one_open_are_one_request() {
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
    assert_eq!(h.counts().since(&before)[RequestKind::Append], 1);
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
    assert_eq!(h.server_bytes("/log.txt").await, b"a\nb\nc\n");
}

#[tokio::test]
async fn an_append_to_a_file_changed_elsewhere_is_rejected() {
    let h = Harness::new().await;
    h.put("/log.txt", "a\n").await;
    h.read_file("/log.txt").await.unwrap();
    h.put("/log.txt", "rewritten\n").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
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
    assert_eq!(h.server_bytes("/new.log").await, b"first\n");
}

#[tokio::test]
async fn reading_through_an_append_handle_switches_to_the_whole_file() {
    let h = Harness::new().await;
    h.put("/log.txt", "a\n").await;
    let ino = h.ino("/log.txt").await;
    let mode = OpenMode {
        read: true,
        write: true,
        append: true,
        ..OpenMode::default()
    };
    let opened = h.core.open(ino, mode).await.unwrap();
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
    assert_eq!(
        h.counts().since(&before)[RequestKind::Put],
        1,
        "a whole-file save after switching"
    );
    assert_eq!(h.server_bytes("/log.txt").await, b"a\nb\n");
}

/// Concurrency model rule 4: the lost append is re-sent with its key and exactly its bytes
/// (the server replays it), then the bytes written since go up with a new key.
#[tokio::test]
async fn a_lost_append_response_is_replayed_once_and_later_bytes_follow() {
    let (h, proxy) = Harness::behind_proxy().await;
    h.put("/log.txt", "a\n").await;
    let ino = h.ino("/log.txt").await;
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    h.core
        .write(opened.fh, 2, Bytes::from_static(b"b\n"))
        .await
        .unwrap();
    proxy.set(Mode::DropResponse);
    assert_eq!(h.core.flush(opened.fh).await, Err(Errno::EIO));
    proxy.set(Mode::Pass);
    h.core
        .write(opened.fh, 4, Bytes::from_static(b"c\n"))
        .await
        .unwrap();
    let before = h.counts();
    h.core.fsync(opened.fh).await.unwrap();
    assert_eq!(
        h.counts().since(&before)[RequestKind::Append],
        2,
        "the replay, then the new bytes"
    );
    h.core.release(opened.fh).await;
    assert_eq!(
        h.server_bytes("/log.txt").await,
        b"a\nb\nc\n",
        "b\\n is on the server exactly once"
    );
    assert!(!h.core.error_log_text().contains("ESTALE"));
}

/// An open that waits behind a handle's failing switch to whole-file must not join the
/// state that failure marked lost: it starts from the server's current content.
#[tokio::test]
async fn an_open_waiting_on_a_state_that_becomes_lost_starts_afresh() {
    let h = Harness::new().await;
    h.put("/f.txt", "a\n").await;
    let ino = h.ino("/f.txt").await;
    let appender = h.core.open(ino, append_mode()).await.unwrap();
    h.core
        .write(appender.fh, 2, Bytes::from_static(b"b\n"))
        .await
        .unwrap();
    h.put("/f.txt", "rewritten\n").await;
    // The seek makes the appender load the old version, held mid-load.
    let hold = h.core.hold_requests(RequestKind::Range);
    let seeker = tokio::spawn({
        let core = h.core.clone();
        async move { core.write(appender.fh, 0, Bytes::from_static(b"X")).await }
    });
    hold.entered().await;
    let opener = tokio::spawn({
        let core = h.core.clone();
        async move { core.open(ino, write_only()).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!opener.is_finished(), "the open waits for the state's lock");
    hold.release();
    assert_eq!(seeker.await.unwrap(), Err(Errno::ESTALE));
    let fresh = opener.await.unwrap().unwrap();
    h.core
        .write(fresh.fh, 0, Bytes::from_static(b"R"))
        .await
        .unwrap();
    h.core.flush(fresh.fh).await.unwrap();
    h.core.release(fresh.fh).await;
    h.core.release(appender.fh).await;
    assert_eq!(h.server_bytes("/f.txt").await, b"Rewritten\n");
}

fn write_only() -> OpenMode {
    OpenMode {
        write: true,
        ..OpenMode::default()
    }
}
