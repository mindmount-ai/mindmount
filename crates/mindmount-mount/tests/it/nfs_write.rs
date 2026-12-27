//! Spec "The adapter" (macOS mount): the NFS backend's writing side (write sessions, creates,
//! renames, removes, deleted-but-open files), driven through the `NFSFileSystem` trait as
//! the vendored server's handlers call it. Saves are counted from the server's change list.
use crate::common;

use std::time::Duration;

use common::{Harness, PAST_FRESHNESS, nfs_lookup_path, nfs_name, p, short_freshness, wait_for};
use mindmount_client::ChangesFilter;
use mindmount_mount::attr::Ino;
use mindmount_mount::nfs::NfsMount;
use mindmount_mount::nfs::server::nfs::{fileid3, ftype3, nfsstat3, sattr3, set_mode3, set_size3};
use mindmount_mount::nfs::server::vfs::{CreateHow, NFSFileSystem};
use mindmount_mount::remote::RequestKind;
use mindmount_proto::DEFAULT_INLINE_MAX_BYTES;
use mindmount_proto::error::{ApiError, ErrorCode};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::ChangeOp;

/// The idle time of most tests: short, so an idle close comes soon.
const SAVE_IDLE: Duration = Duration::from_millis(200);
/// Past `SAVE_IDLE` with room for a loaded box: an idle close has run.
const PAST_SAVE_IDLE: Duration = Duration::from_millis(700);
/// Longer than any test runs: a save in such a test comes from something else.
const NO_IDLE_CLOSE: Duration = Duration::from_secs(60);
/// How long `eventually_on_server` and `eventually_in_errors` wait before they fail the test.
const WAIT_LIMIT: Duration = Duration::from_secs(10);
/// Long enough for a spawned request to reach the point where it waits.
const A_REQUEST_REACHES_ITS_WAIT: Duration = Duration::from_millis(150);
/// The Linux client's silly-rename name for a file deleted while open (`fs/nfs/dir.c`).
const LINUX_SILLY_NAME: &str = ".nfs0000000000000001000000a1";
/// The macOS client's silly-rename name (`nfs_vnops.c`).
const MACOS_SILLY_NAME: &str = ".nfs.00000001.04d2";

fn unchecked() -> CreateHow {
    CreateHow::Unchecked(sattr3::default())
}

async fn create(mount: &NfsMount, dir: fileid3, file: &str, how: CreateHow) -> fileid3 {
    mount.create(dir, &nfs_name(file), how).await.unwrap().0
}

async fn read(mount: &NfsMount, id: fileid3) -> Vec<u8> {
    mount.read(id, 0, 1 << 20).await.unwrap().0
}

/// The saves of `path` in the server's change list: creates, writes and edits.
async fn saves_of(h: &Harness, path: &str) -> usize {
    let changes = h
        .api()
        .changes(&p(path), false, None, &ChangesFilter::default())
        .await
        .unwrap();
    changes
        .changes
        .iter()
        .filter(|change| {
            matches!(
                change.op,
                ChangeOp::Create | ChangeOp::Write | ChangeOp::Edit
            )
        })
        .count()
}

/// Whether any save in the tenant has `size` bytes: content of that size reached the server.
async fn any_save_of_size(h: &Harness, size: usize) -> bool {
    let changes = h
        .api()
        .changes(&FsPath::root(), true, None, &ChangesFilter::default())
        .await
        .unwrap();
    changes
        .changes
        .iter()
        .any(|change| change.size_bytes == i64::try_from(size).ok())
}

/// Waits until the server holds `bytes` at `path`. Fails the test after `WAIT_LIMIT`.
async fn eventually_on_server(h: &Harness, path: &str, bytes: &[u8]) {
    let what = format!("{path} to hold {:?}", String::from_utf8_lossy(bytes));
    wait_for(&what, WAIT_LIMIT, async || {
        h.api()
            .read(&p(path))
            .await
            .is_ok_and(|read| read.as_ref() == bytes)
    })
    .await;
}

/// Waits until the errors file names `errno`. Fails the test after `WAIT_LIMIT`.
async fn eventually_in_errors(h: &Harness, errno: &str) {
    let what = format!("an {errno} line in the errors file");
    wait_for(&what, WAIT_LIMIT, async || {
        h.core.error_log_text().contains(errno)
    })
    .await;
}

#[tokio::test]
async fn nfs_quiet_writer_is_saved_once_through_group_commit() {
    let h = Harness::nfs().await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let before = h.counts();

    let id = create(&mount, mount.root_dir(), "notes.txt", unchecked()).await;
    for part in 0..4u64 {
        mount.write(id, part * 5, b"part.").await.unwrap();
    }
    eventually_on_server(&h, "/notes.txt", b"part.part.part.part.").await;
    tokio::time::sleep(PAST_SAVE_IDLE).await;

    assert_eq!(saves_of(&h, "/notes.txt").await, 1, "one save");
    let since = h.counts().since(&before);
    assert_eq!(since[RequestKind::Put], 0, "no direct upload");
    assert!(since[RequestKind::Batch] >= 1, "the save went in a batch");
    assert!(!mount.sessions().has_write_session(Ino(id)));
}

#[tokio::test]
async fn nfs_idle_timer_counts_from_the_last_write_finishing() {
    let h = Harness::nfs().await;
    h.put("/f.txt", "0123456789").await;
    let idle = Duration::from_millis(400);
    let mount = h.nfs_mount(idle);
    let id = nfs_lookup_path(&mount, "/f.txt").await;
    let before = h.counts();

    mount.write(id, 0, b"a").await.unwrap();
    mount.sessions().hold_changes();
    let second = tokio::spawn({
        let mount = mount.clone();
        async move { mount.write(id, 1, b"b").await }
    });
    mount.sessions().change_entered().await;
    tokio::time::sleep(idle * 2).await;
    assert_eq!(
        h.bodies_sent(&before),
        0,
        "a WRITE in flight keeps the file open"
    );

    mount.sessions().release_changes();
    second.await.unwrap().unwrap();
    tokio::time::sleep(idle / 2).await;
    assert_eq!(
        h.bodies_sent(&before),
        0,
        "the idle time counts from the last WRITE's finish"
    );
    eventually_on_server(&h, "/f.txt", b"ab23456789").await;
    assert_eq!(saves_of(&h, "/f.txt").await, 2, "the seed and one save");
}

#[tokio::test]
async fn nfs_write_during_an_idle_close_is_saved_too() {
    let h = Harness::nfs().await;
    h.put("/f.txt", "old content").await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let id = nfs_lookup_path(&mount, "/f.txt").await;

    // The idle close of an edited server file sends the queue and waits for it.
    let hold = h.core.hold_requests(RequestKind::Batch);
    mount.write(id, 0, b"FIRST").await.unwrap();
    hold.entered().await;
    let second = tokio::spawn({
        let mount = mount.clone();
        async move { mount.write(id, 0, b"AGAIN").await }
    });
    tokio::time::sleep(A_REQUEST_REACHES_ITS_WAIT).await;
    assert!(
        !second.is_finished(),
        "a WRITE waits for the closing session"
    );

    hold.release();
    second.await.unwrap().unwrap();
    eventually_on_server(&h, "/f.txt", b"AGAINontent").await;
    assert_eq!(saves_of(&h, "/f.txt").await, 3, "the seed and two saves");
}

#[tokio::test]
async fn nfs_shutdown_keeps_to_its_deadline_while_an_idle_save_runs() {
    const DEADLINE: Duration = Duration::from_millis(500);
    /// Room for a loaded box past the deadline.
    const SLACK: Duration = Duration::from_secs(2);
    let h = Harness::nfs().await;
    h.put("/f.txt", "old content").await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let id = nfs_lookup_path(&mount, "/f.txt").await;

    // The idle close's save waits on the held batch.
    let hold = h.core.hold_requests(RequestKind::Batch);
    mount.write(id, 0, b"FIRST").await.unwrap();
    hold.entered().await;

    let started = std::time::Instant::now();
    tokio::time::timeout(WAIT_LIMIT, mount.shutdown(DEADLINE))
        .await
        .expect("the shutdown does not wait for the idle save");
    let took = started.elapsed();
    assert!(took < DEADLINE + SLACK, "the shutdown took {took:?}");
    hold.release();
}

#[tokio::test]
async fn nfs_save_happens_before_rename() {
    let h = Harness::nfs().await;
    h.put("/repo/index", "old index").await;
    let mount = h.nfs_mount(NO_IDLE_CLOSE);
    let repo = nfs_lookup_path(&mount, "/repo").await;

    let lock = create(&mount, repo, "index.lock", CreateHow::Exclusive).await;
    mount.write(lock, 0, b"new index content").await.unwrap();
    mount
        .rename(repo, &nfs_name("index.lock"), repo, &nfs_name("index"))
        .await
        .unwrap();
    h.settle().await;

    assert_eq!(h.server_bytes("/repo/index").await, b"new index content");
    assert!(h.server_lacks("/repo/index.lock").await);
    let index = nfs_lookup_path(&mount, "/repo/index").await;
    assert_eq!(read(&mount, index).await, b"new index content");
}

#[tokio::test]
async fn nfs_folder_rename_saves_the_files_written_below_it() {
    let h = Harness::nfs().await;
    let mount = h.nfs_mount(NO_IDLE_CLOSE);
    let root = mount.root_dir();
    let (dir, _) = mount.mkdir(root, &nfs_name("dir")).await.unwrap();
    let (sub, _) = mount.mkdir(dir, &nfs_name("sub")).await.unwrap();
    let file = create(&mount, sub, "f.txt", unchecked()).await;
    mount.write(file, 0, b"written below").await.unwrap();

    mount
        .rename(root, &nfs_name("dir"), root, &nfs_name("moved"))
        .await
        .unwrap();
    h.settle().await;

    assert_eq!(h.server_bytes("/moved/sub/f.txt").await, b"written below");
    assert!(!mount.sessions().has_write_session(Ino(file)));
}

#[tokio::test]
async fn nfs_rename_over_a_file_with_a_session_does_not_upload_the_target() {
    const TARGET_EDIT: &[u8] = b"an edit of the replaced file, 41 bytes...";
    let h = Harness::nfs().await;
    h.put("/t.txt", "target").await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let root = mount.root_dir();
    let target = nfs_lookup_path(&mount, "/t.txt").await;
    mount.write(target, 0, TARGET_EDIT).await.unwrap();
    let source = create(&mount, root, "s.txt", unchecked()).await;
    mount.write(source, 0, b"source").await.unwrap();

    mount
        .rename(root, &nfs_name("s.txt"), root, &nfs_name("t.txt"))
        .await
        .unwrap();
    tokio::time::sleep(PAST_SAVE_IDLE).await;
    h.settle().await;

    assert_eq!(h.server_bytes("/t.txt").await, b"source");
    assert!(
        !any_save_of_size(&h, TARGET_EDIT.len()).await,
        "the replaced file's edit never reached the server"
    );
    assert_eq!(
        mount.getattr(target).await.err(),
        Some(nfsstat3::NFS3ERR_STALE)
    );
    assert!(!mount.sessions().has_write_session(Ino(target)));
}

#[tokio::test]
async fn nfs_rename_over_a_read_file_serves_the_new_content() {
    let h = Harness::nfs().await;
    h.put("/target.txt", "old content").await;
    let mount = h.nfs_mount(NO_IDLE_CLOSE);
    let root = mount.root_dir();
    let old = nfs_lookup_path(&mount, "/target.txt").await;
    assert_eq!(read(&mount, old).await, b"old content");

    let tmp = create(&mount, root, "tmp.txt", unchecked()).await;
    mount.write(tmp, 0, b"new content!").await.unwrap();
    mount
        .rename(root, &nfs_name("tmp.txt"), root, &nfs_name("target.txt"))
        .await
        .unwrap();
    h.settle().await;

    assert_eq!(h.server_bytes("/target.txt").await, b"new content!");
    let new = nfs_lookup_path(&mount, "/target.txt").await;
    assert_ne!(new, old, "the name now holds the renamed file");
    assert_eq!(read(&mount, new).await, b"new content!");
    assert_eq!(
        mount.read(old, 0, 100).await,
        Err(nfsstat3::NFS3ERR_STALE),
        "the replaced file's id is stale"
    );
    assert!(
        !mount.sessions().has_slot(Ino(old)),
        "the replaced file's read session is released"
    );
}

/// The client goes on writing to the file it renamed over another, then deletes it.
#[tokio::test]
async fn nfs_writes_after_a_rename_over_a_file_are_saved() {
    let h = Harness::nfs().await;
    let kept = h.put("/target.txt", "old content").await.node_id;
    let mount = h.nfs_mount(SAVE_IDLE);
    let root = mount.root_dir();
    let tmp = create(&mount, root, "tmp.txt", unchecked()).await;
    mount.write(tmp, 0, b"new").await.unwrap();
    mount
        .rename(root, &nfs_name("tmp.txt"), root, &nfs_name("target.txt"))
        .await
        .unwrap();
    mount.write(tmp, 3, b" content").await.unwrap();
    wait_for("the later write to be saved", WAIT_LIMIT, async || {
        h.server_bytes("/target.txt").await == b"new content"
    })
    .await;
    let entry = h.api().stat(&p("/target.txt")).await.unwrap();
    assert_eq!(entry.node_id, kept);

    mount.remove(root, &nfs_name("target.txt")).await.unwrap();
    h.settle().await;
    assert!(h.server_lacks("/target.txt").await);
}

#[tokio::test]
async fn nfs_remove_with_a_session_uploads_nothing() {
    let h = Harness::nfs().await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let root = mount.root_dir();
    let before = h.counts();

    let id = create(&mount, root, "gone.txt", unchecked()).await;
    mount.write(id, 0, b"never saved").await.unwrap();
    mount.remove(root, &nfs_name("gone.txt")).await.unwrap();
    tokio::time::sleep(PAST_SAVE_IDLE).await;
    h.settle().await;

    assert!(h.server_lacks("/gone.txt").await);
    assert_eq!(h.bodies_sent(&before), 0);
    assert!(!mount.sessions().has_write_session(Ino(id)));
    assert_eq!(mount.getattr(id).await.err(), Some(nfsstat3::NFS3ERR_STALE));
}

#[tokio::test]
async fn nfs_deleted_open_file_never_uploads() {
    const ORIGINAL: &[u8] = b"server bytes";
    const WRITTEN: &[u8] = b"written after the delete";
    let h = Harness::nfs().await;
    h.put("/work/tmp.bin", ORIGINAL.to_vec()).await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let work = nfs_lookup_path(&mount, "/work").await;
    let id = nfs_lookup_path(&mount, "/work/tmp.bin").await;
    assert_eq!(read(&mount, id).await, ORIGINAL);

    mount
        .rename(
            work,
            &nfs_name("tmp.bin"),
            work,
            &nfs_name(LINUX_SILLY_NAME),
        )
        .await
        .unwrap();
    assert_eq!(
        mount.lookup(work, &nfs_name(LINUX_SILLY_NAME)).await,
        Ok(id)
    );
    assert_eq!(
        mount.lookup(work, &nfs_name("tmp.bin")).await,
        Err(nfsstat3::NFS3ERR_NOENT)
    );
    h.core.send_queue_and_wait().await.unwrap();
    assert!(h.server_lacks("/work/tmp.bin").await, "the delete landed");
    assert_eq!(
        read(&mount, id).await,
        ORIGINAL,
        "a read handle keeps working after the delete"
    );

    mount.write(id, 0, WRITTEN).await.unwrap();
    assert_eq!(read(&mount, id).await, WRITTEN);
    tokio::time::sleep(PAST_SAVE_IDLE).await;
    assert_eq!(mount.getattr(id).await.unwrap().size, WRITTEN.len() as u64);
    assert_eq!(
        read(&mount, id).await,
        WRITTEN,
        "no idle close of a held file"
    );

    mount
        .remove(work, &nfs_name(LINUX_SILLY_NAME))
        .await
        .unwrap();
    h.settle().await;
    assert!(h.server_lacks("/work/tmp.bin").await);
    assert!(h.server_lacks(&format!("/work/{LINUX_SILLY_NAME}")).await);
    assert_eq!(saves_of(&h, "/work/tmp.bin").await, 1, "only the seed");
    assert!(!any_save_of_size(&h, WRITTEN.len()).await);
    assert_eq!(mount.getattr(id).await.err(), Some(nfsstat3::NFS3ERR_STALE));
    assert!(!mount.sessions().has_write_session(Ino(id)));
}

/// A local-only file's content is gone from disk once deleted: it is read through the
/// write session it keeps.
#[tokio::test]
async fn nfs_deleted_open_local_only_file_reads_its_writes() {
    let h = Harness::nfs().await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let root = mount.root_dir();
    let id = create(&mount, root, "._doc", unchecked()).await;
    mount.write(id, 0, b"finder info").await.unwrap();

    mount
        .rename(root, &nfs_name("._doc"), root, &nfs_name(MACOS_SILLY_NAME))
        .await
        .unwrap();
    mount.write(id, 0, b"FINDER").await.unwrap();
    assert_eq!(read(&mount, id).await, b"FINDER info");
    tokio::time::sleep(PAST_SAVE_IDLE).await;
    assert_eq!(read(&mount, id).await, b"FINDER info");

    mount
        .remove(root, &nfs_name(MACOS_SILLY_NAME))
        .await
        .unwrap();
    assert_eq!(mount.getattr(id).await.err(), Some(nfsstat3::NFS3ERR_STALE));
}

/// A server entry with a local-only name is never written, so its delete while open keeps
/// only its read session.
#[tokio::test]
async fn nfs_deleted_open_server_entry_with_a_local_only_name_keeps_its_read_session() {
    let h = Harness::nfs().await;
    h.put("/.DS_Store", "stored by an API user").await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let root = mount.root_dir();
    let id = nfs_lookup_path(&mount, "/.DS_Store").await;
    assert_eq!(read(&mount, id).await, b"stored by an API user");

    mount
        .rename(
            root,
            &nfs_name(".DS_Store"),
            root,
            &nfs_name(MACOS_SILLY_NAME),
        )
        .await
        .unwrap();
    h.settle().await;
    assert!(h.server_lacks("/.DS_Store").await);
    tokio::time::sleep(PAST_SAVE_IDLE).await;
    assert_eq!(
        read(&mount, id).await,
        b"stored by an API user",
        "a held file's read session gets no idle close"
    );
    assert_eq!(
        mount.write(id, 0, b"x").await.err(),
        Some(nfsstat3::NFS3ERR_PERM)
    );

    mount
        .remove(root, &nfs_name(MACOS_SILLY_NAME))
        .await
        .unwrap();
    assert_eq!(mount.getattr(id).await.err(), Some(nfsstat3::NFS3ERR_STALE));
}

/// `rm -rf dir` around an open file: the client removes the file's silly-rename name at its
/// close, after the folder is gone.
#[tokio::test]
async fn nfs_held_file_in_a_removed_folder_is_released() {
    let h = Harness::nfs().await;
    h.put("/dir/log.txt", "log").await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let root = mount.root_dir();
    let dir = nfs_lookup_path(&mount, "/dir").await;
    let id = nfs_lookup_path(&mount, "/dir/log.txt").await;
    mount.write(id, 3, b" more").await.unwrap();

    mount
        .rename(dir, &nfs_name("log.txt"), dir, &nfs_name(LINUX_SILLY_NAME))
        .await
        .unwrap();
    h.settle().await;
    mount.remove(root, &nfs_name("dir")).await.unwrap();
    h.settle().await;
    assert_eq!(
        mount.getattr(dir).await.err(),
        Some(nfsstat3::NFS3ERR_STALE)
    );

    mount
        .remove(dir, &nfs_name(LINUX_SILLY_NAME))
        .await
        .unwrap();
    assert!(!mount.sessions().has_write_session(Ino(id)));
    assert_eq!(mount.getattr(id).await.err(), Some(nfsstat3::NFS3ERR_STALE));
    assert!(h.server_lacks("/dir").await);
}

/// A `WRITE` answers from what the mount knows: past the freshness it sends no request.
#[tokio::test]
async fn nfs_write_past_freshness_makes_no_request() {
    let h = Harness::nfs_with(short_freshness).await;
    h.put("/f.txt", "0123456789").await;
    let mount = h.nfs_mount(NO_IDLE_CLOSE);
    let id = nfs_lookup_path(&mount, "/f.txt").await;
    mount.write(id, 0, b"a").await.unwrap();
    tokio::time::sleep(PAST_FRESHNESS).await;

    let before = h.counts();
    let attr = mount.write(id, 10, b"!!").await.unwrap();
    let set = sattr3 {
        size: set_size3::size(11),
        ..sattr3::default()
    };
    let cut = mount.setattr(id, set).await.unwrap();
    let since = h.counts().since(&before);
    assert_eq!(
        RequestKind::ALL
            .iter()
            .map(|kind| since[*kind])
            .sum::<u64>(),
        0,
        "no request for a WRITE or SETATTR(size) answer"
    );
    assert_eq!(attr.size, 12);
    assert_eq!(cut.size, 11);
}

/// An answer the core leaves to the program (`EFBIG` here) still reaches the errors file
/// when the save is an idle close's: no program gets it.
#[tokio::test]
async fn nfs_refused_save_at_an_idle_close_names_its_cause() {
    let h = Harness::nfs().await;
    let mount = h.nfs_mount(SAVE_IDLE);
    // Larger than a batch carries: saved by a direct upload, whose answer `flush` returns.
    let content = vec![b'x'; DEFAULT_INLINE_MAX_BYTES + 1];
    h.core.refuse_next(
        RequestKind::Put,
        413,
        ApiError {
            code: ErrorCode::TooLarge,
            message: "too large".into(),
            path: Some("/big.bin".into()),
            request_id: "test".into(),
            item_index: None,
        },
    );
    let id = create(&mount, mount.root_dir(), "big.bin", unchecked()).await;
    mount.write(id, 0, &content).await.unwrap();

    eventually_in_errors(&h, "EFBIG").await;
}

#[tokio::test]
async fn nfs_write_over_a_newer_save_is_refused() {
    let h = Harness::nfs_with(short_freshness).await;
    h.put("/shared.txt", "version one").await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let id = nfs_lookup_path(&mount, "/shared.txt").await;
    assert_eq!(read(&mount, id).await, b"version one");

    h.put("/shared.txt", "VERSION TWO, saved elsewhere").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    mount.write(id, 0, b"mine").await.unwrap();

    eventually_in_errors(&h, "ESTALE").await;
    h.settle().await;
    assert_eq!(
        h.server_bytes("/shared.txt").await,
        b"VERSION TWO, saved elsewhere"
    );
}

#[tokio::test]
async fn nfs_read_write_read_returns_the_written_bytes() {
    let h = Harness::nfs().await;
    h.put("/rw.txt", "hello world").await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let id = nfs_lookup_path(&mount, "/rw.txt").await;

    assert_eq!(read(&mount, id).await, b"hello world");
    mount.write(id, 6, b"WORLD").await.unwrap();
    assert_eq!(
        read(&mount, id).await,
        b"hello WORLD",
        "read your own writes"
    );
    eventually_on_server(&h, "/rw.txt", b"hello WORLD").await;
    assert_eq!(read(&mount, id).await, b"hello WORLD", "after the save");
}

#[tokio::test]
async fn nfs_unchecked_create_of_a_new_name() {
    let h = Harness::nfs().await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let (id, attr) = mount
        .create(mount.root_dir(), &nfs_name("new.txt"), unchecked())
        .await
        .unwrap();
    assert_eq!(attr.size, 0);
    assert!(matches!(attr.ftype, ftype3::NF3REG));
    assert_eq!(nfs_lookup_path(&mount, "/new.txt").await, id);

    tokio::time::sleep(PAST_SAVE_IDLE).await;
    h.settle().await;
    assert_eq!(
        h.server_bytes("/new.txt").await,
        b"",
        "an empty file is saved"
    );
}

#[tokio::test]
async fn nfs_unchecked_create_of_an_existing_file_keeps_its_content() {
    let h = Harness::nfs().await;
    h.put("/keep.txt", "content").await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let existing = nfs_lookup_path(&mount, "/keep.txt").await;

    let (id, attr) = mount
        .create(mount.root_dir(), &nfs_name("keep.txt"), unchecked())
        .await
        .unwrap();
    assert_eq!(id, existing);
    assert_eq!(attr.size, 7);
    tokio::time::sleep(PAST_SAVE_IDLE).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/keep.txt").await, b"content");
    assert_eq!(saves_of(&h, "/keep.txt").await, 1, "only the seed");
}

#[tokio::test]
async fn nfs_unchecked_create_with_size_zero_cuts_it() {
    let h = Harness::nfs().await;
    h.put("/cut.txt", "content").await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let size_zero = sattr3 {
        size: set_size3::size(0),
        ..sattr3::default()
    };

    let (_, attr) = mount
        .create(
            mount.root_dir(),
            &nfs_name("cut.txt"),
            CreateHow::Unchecked(size_zero),
        )
        .await
        .unwrap();
    assert_eq!(attr.size, 0);
    eventually_on_server(&h, "/cut.txt", b"").await;
}

#[tokio::test]
async fn nfs_guarded_create_of_an_existing_name_is_exist() {
    let h = Harness::nfs().await;
    h.put("/taken.txt", "content").await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let created = mount
        .create(
            mount.root_dir(),
            &nfs_name("taken.txt"),
            CreateHow::Guarded(sattr3::default()),
        )
        .await;
    assert_eq!(created.err(), Some(nfsstat3::NFS3ERR_EXIST));
}

#[tokio::test]
async fn nfs_exclusive_create_of_an_existing_name_is_exist() {
    let h = Harness::nfs().await;
    h.put("/taken.txt", "content").await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let created = mount
        .create(
            mount.root_dir(),
            &nfs_name("taken.txt"),
            CreateHow::Exclusive,
        )
        .await;
    assert_eq!(created.err(), Some(nfsstat3::NFS3ERR_EXIST));
    assert_eq!(h.server_bytes("/taken.txt").await, b"content");
}

#[tokio::test]
async fn nfs_create_over_a_folder_is_exist() {
    let h = Harness::nfs().await;
    h.put("/dir/x.txt", "x").await;
    let mount = h.nfs_mount(SAVE_IDLE);
    for how in [
        unchecked(),
        CreateHow::Guarded(sattr3::default()),
        CreateHow::Exclusive,
    ] {
        let created = mount.create(mount.root_dir(), &nfs_name("dir"), how).await;
        assert_eq!(created.err(), Some(nfsstat3::NFS3ERR_EXIST));
    }
}

#[tokio::test]
async fn nfs_exclusive_create_of_a_lock_file_claims_it_at_once() {
    let h = Harness::nfs().await;
    let mount = h.nfs_mount(NO_IDLE_CLOSE);
    create(&mount, mount.root_dir(), "a.lock", CreateHow::Exclusive).await;
    assert!(
        !h.server_lacks("/a.lock").await,
        "the server holds the lock file before any save"
    );
}

#[tokio::test]
async fn nfs_setattr_mode_0444_is_accepted() {
    let h = Harness::nfs().await;
    let mount = h.nfs_mount(SAVE_IDLE);
    let id = create(&mount, mount.root_dir(), "object", unchecked()).await;
    mount.write(id, 0, b"git object").await.unwrap();
    let read_only_mode = sattr3 {
        mode: set_mode3::mode(0o444),
        ..sattr3::default()
    };

    let attr = mount.setattr(id, read_only_mode).await.unwrap();
    assert_eq!(attr.size, 10);
    eventually_on_server(&h, "/object", b"git object").await;
}

#[tokio::test]
async fn nfs_shutdown_saves_queued_and_open_files() {
    let h = Harness::nfs_with(|config| config.group_commit_window = NO_IDLE_CLOSE).await;
    // One mount closes its file soon (its save waits in the queue); the other keeps its
    // file open. Both serve one core.
    let closing = h.nfs_mount(SAVE_IDLE);
    let keeping = h.nfs_mount(NO_IDLE_CLOSE);
    let root = closing.root_dir();
    let queued = create(&closing, root, "queued.txt", unchecked()).await;
    closing.write(queued, 0, b"queued").await.unwrap();
    tokio::time::sleep(PAST_SAVE_IDLE).await;
    assert!(!closing.sessions().has_write_session(Ino(queued)));
    assert!(h.server_lacks("/queued.txt").await, "still in the queue");
    let open = create(&keeping, root, "open.txt", unchecked()).await;
    keeping.write(open, 0, b"open").await.unwrap();

    let report = keeping.shutdown(Duration::from_secs(10)).await;

    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(h.server_bytes("/queued.txt").await, b"queued");
    assert_eq!(h.server_bytes("/open.txt").await, b"open");
    assert!(!keeping.sessions().has_write_session(Ino(open)));
}
