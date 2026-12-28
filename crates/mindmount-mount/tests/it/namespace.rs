use crate::common;

use std::time::Duration;

use bytes::Bytes;
use common::{
    Harness, PAST_DEFAULT_FRESHNESS, PAST_FRESHNESS, exclusive_mode, p, truncate_mode, write_mode,
};
use mindmount_mount::MountCore;
use mindmount_mount::attr::{Fh, Ino, ROOT_INO};
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;
use mindmount_mount::{Lookup, OpenMode, SetAttr};
use mindmount_proto::api::PrincipalType;

/// Editor-style save: write a temp file next to the target, then rename it over the target.
async fn editor_save(h: &Harness, path: &str, content: &[u8]) -> Result<(), Errno> {
    let tmp = format!("{path}.tmp");
    h.write_file(&tmp, content).await?;
    let (parent, tmp_name) = h.parent_and_name(&tmp).await;
    let name = p(path).name().to_owned();
    h.core.rename(parent, &tmp_name, parent, &name, false).await
}

#[tokio::test]
async fn an_editor_save_is_one_upload_and_one_move() {
    let h = Harness::new().await;
    h.put("/doc.md", "v1").await;
    assert_eq!(h.read_file("/doc.md").await.unwrap(), b"v1");
    let before = h.counts();
    editor_save(&h, "/doc.md", b"v2").await.unwrap();
    let used = h.counts().since(&before);
    // The rename sends the queued save first: one batch, then the move.
    assert_eq!((used[RequestKind::Batch], used[RequestKind::Move]), (1, 1));
    assert!(
        used.total() <= 5,
        "spec: an editor-style save costs at most 5 requests ({used:?})"
    );
    assert_eq!(h.server_bytes("/doc.md").await, b"v2");
    assert!(h.server_lacks("/doc.md.tmp").await);
}

/// The server keeps the replaced file, so the mount's next requests name the temp file's last
/// version, which the server accepts until the next save.
#[tokio::test]
async fn a_file_saved_by_rename_can_be_saved_written_and_deleted_again() {
    let h = Harness::new().await;
    let node_id = h.put("/doc.md", "v1").await.node_id;
    for content in [b"v2", b"v3"] {
        editor_save(&h, "/doc.md", content).await.unwrap();
        assert_eq!(h.server_bytes("/doc.md").await, content);
    }
    h.write_file("/doc.md", b"v4").await.unwrap();
    h.settle().await;
    assert_eq!(h.server_bytes("/doc.md").await, b"v4");
    editor_save(&h, "/doc.md", b"v5").await.unwrap();
    let kept = h.api().stat(&p("/doc.md")).await.unwrap();
    assert_eq!(kept.node_id, node_id, "every save kept the file");

    h.core.unlink(ROOT_INO, "doc.md").await.unwrap();
    h.settle().await;
    assert!(h.server_lacks("/doc.md").await);
}

/// `tmp` is opened, renamed over `target` and written on: both what was unsaved at the rename
/// and what comes after it land in `target`.
#[tokio::test]
async fn writes_through_a_file_renamed_over_another_are_saved() {
    let h = Harness::new().await;
    h.put("/target", "old").await;
    let (_, opened) = h.core.create(ROOT_INO, "tmp", write_mode()).await.unwrap();
    let fh = opened.fh;
    let write = async |at, text: &'static str| {
        let bytes = Bytes::from_static(text.as_bytes());
        h.core.write(fh, at, bytes).await.unwrap();
    };
    write(0, "one ").await;
    h.core.flush(fh).await.unwrap();
    write(4, "two ").await;
    h.core
        .rename(ROOT_INO, "tmp", ROOT_INO, "target", false)
        .await
        .unwrap();
    write(8, "three ").await;
    h.core.flush(fh).await.unwrap();
    write(14, "four").await;
    h.core.flush(fh).await.unwrap();
    h.core.release(fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/target").await, b"one two three four");
}

/// `a` renamed over `b`, then `b` over `c`, with `a` still open.
#[tokio::test]
async fn writes_through_a_file_renamed_twice_are_saved() {
    let h = Harness::new().await;
    for path in ["/a", "/b", "/c"] {
        h.put(path, "old").await;
    }
    let a = h.ino("/a").await;
    let fh = h.core.open(a, write_mode()).await.unwrap().fh;
    for (from, to) in [("a", "b"), ("b", "c")] {
        h.core
            .rename(ROOT_INO, from, ROOT_INO, to, false)
            .await
            .unwrap();
    }
    h.core
        .write(fh, 0, Bytes::from_static(b"new"))
        .await
        .unwrap();
    h.core.flush(fh).await.unwrap();
    h.core.release(fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/c").await, b"new");
}

/// The first read asks whether the cached copy still holds, and the second asks nothing.
#[tokio::test]
async fn a_file_saved_by_rename_is_read_from_the_cache() {
    let h = Harness::new().await;
    h.put("/doc.md", "v1").await;
    editor_save(&h, "/doc.md", b"v2").await.unwrap();
    h.settle().await;

    let before = h.counts();
    assert_eq!(h.read_file("/doc.md").await.unwrap(), b"v2");
    let used = h.counts().since(&before);
    assert_eq!(used[RequestKind::Get], 1, "{used:?}");
    let cached = h.cached_content_files();
    assert_eq!(cached.len(), 1, "a download adds a copy: {cached:?}");

    let before = h.counts();
    assert_eq!(h.read_file("/doc.md").await.unwrap(), b"v2");
    assert_eq!(h.counts().since(&before)[RequestKind::Get], 0);
}

#[tokio::test]
async fn replacing_a_target_changed_elsewhere_is_rejected() {
    let h = Harness::with_short_freshness().await;
    h.put("/doc.md", "v1").await;
    h.read_file("/doc.md").await.unwrap();
    h.put("/doc.md", "v2 from elsewhere").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    assert_eq!(
        editor_save(&h, "/doc.md", b"my edit").await,
        Err(Errno::ESTALE)
    );
    assert_eq!(h.server_bytes("/doc.md").await, b"v2 from elsewhere");
    assert!(h.core.error_log_text().contains("rename /doc.md ESTALE"));
}

#[tokio::test]
async fn a_no_replace_rename_onto_an_existing_name_is_eexist() {
    let h = Harness::new().await;
    h.put("/a", "a").await;
    h.put("/b", "b").await;
    h.ino("/a").await;
    assert_eq!(
        h.core.rename(ROOT_INO, "a", ROOT_INO, "b", true).await,
        Err(Errno::EEXIST)
    );
}

#[tokio::test]
async fn a_folder_rename_moves_the_subtree_and_open_files_follow() {
    let h = Harness::new().await;
    h.put("/d/a.txt", "old").await;
    let ino = h.ino("/d/a.txt").await;
    let opened = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"new"))
        .await
        .unwrap();
    h.core
        .rename(ROOT_INO, "d", ROOT_INO, "e", false)
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/e/a.txt").await, b"new");
    assert!(h.server_lacks("/d/a.txt").await);
}

#[tokio::test]
async fn unlinking_an_open_file_never_recreates_it() {
    let h = Harness::new().await;
    h.put("/f.txt", "x").await;
    let ino = h.ino("/f.txt").await;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"y"))
        .await
        .unwrap();
    h.core.unlink(ROOT_INO, "f.txt").await.unwrap();
    assert_eq!(
        h.core.read(opened.fh, 0, 1).await,
        Err(Errno::EBADF),
        "a write-only handle"
    );
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    assert!(h.server_lacks("/f.txt").await);
}

#[tokio::test]
async fn replacing_an_open_file_orphans_it() {
    let h = Harness::new().await;
    h.put("/target.txt", "old").await;
    let target = h.ino("/target.txt").await;
    let opened = h.core.open(target, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"stale handle"))
        .await
        .unwrap();
    editor_save(&h, "/target.txt", b"replacement")
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/target.txt").await, b"replacement");
}

#[tokio::test]
async fn unlinking_a_file_changed_elsewhere_is_rejected() {
    let h = Harness::with_short_freshness().await;
    h.put("/f.txt", "v1").await;
    h.read_file("/f.txt").await.unwrap();
    h.put("/f.txt", "v2").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    h.ino("/f.txt").await;
    // The delete is queued at once; the server rejects it in the batch, and the file shows
    // again (spec "Failures of one item").
    h.core.unlink(ROOT_INO, "f.txt").await.unwrap();
    h.settle().await;
    let errors = h.core.error_log_text();
    assert!(errors.contains("delete /f.txt ESTALE"), "{errors}");
    assert_eq!(h.server_bytes("/f.txt").await, b"v2");
    assert_eq!(h.read_file("/f.txt").await.unwrap(), b"v2");
}

#[tokio::test]
async fn mkdir_is_local_until_a_file_lands_inside() {
    let h = Harness::new().await;
    let other = h.second_mount();
    let before = h.counts();
    let out = h.core.mkdir(ROOT_INO, "out").await.unwrap();
    assert_eq!(
        h.counts().since(&before).total(),
        1,
        "one stat to check the name is free"
    );
    assert!(matches!(
        h.core.lookup(ROOT_INO, "out").await.unwrap(),
        Lookup::Found(_)
    ));
    assert!(matches!(
        other.core.lookup(ROOT_INO, "out").await.unwrap(),
        Lookup::NotFound { .. }
    ));
    h.write_file("/out/a.txt", b"x").await.unwrap();
    h.settle().await;
    // The other mount keeps its 404 for one window, as it keeps a record.
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    assert!(matches!(
        other.core.lookup(ROOT_INO, "out").await.unwrap(),
        Lookup::Found(_)
    ));
    assert_eq!(
        h.core.getattr(out.attr.ino).await.unwrap().attr.ino,
        out.attr.ino
    );
}

#[tokio::test]
async fn rmdir_follows_the_folder_rules() {
    let h = Harness::new().await;
    // On the server before the mount looks: a listing of the root answers for a while.
    h.server.anchor("/anchor", None).await;
    // A local empty folder is simply forgotten.
    h.core.mkdir(ROOT_INO, "empty").await.unwrap();
    h.core.rmdir(ROOT_INO, "empty").await.unwrap();
    assert!(matches!(
        h.core.lookup(ROOT_INO, "empty").await.unwrap(),
        Lookup::NotFound { .. }
    ));
    // A server folder with files.
    h.put("/full/a", "x").await;
    h.ino("/full").await;
    assert_eq!(h.core.rmdir(ROOT_INO, "full").await, Err(Errno::ENOTEMPTY));
    // `rm -r`: once the last file is gone, the implicit folder is gone and rmdir succeeds.
    let full = h.ino("/full").await;
    h.core.unlink(full, "a").await.unwrap();
    h.core.rmdir(ROOT_INO, "full").await.unwrap();
    // An empty anchor is managed through the API.
    h.ino("/anchor").await;
    assert_eq!(h.core.rmdir(ROOT_INO, "anchor").await, Err(Errno::EPERM));
}

#[tokio::test]
async fn renaming_onto_a_rejected_name_is_eperm() {
    let h = Harness::new().await;
    h.put("/notes.md", "x").await;
    h.ino("/notes.md").await;
    assert_eq!(
        h.core
            .rename(ROOT_INO, "notes.md", ROOT_INO, "notes.md~", false)
            .await,
        Err(Errno::EPERM)
    );
    assert_eq!(
        h.core.mkdir(ROOT_INO, "__pycache__").await.unwrap_err(),
        Errno::EPERM
    );
}

#[tokio::test]
async fn a_read_only_mount_refuses_namespace_changes() {
    let h = Harness::with_config(|c| c.read_only = true).await;
    h.put("/a", "x").await;
    h.ino("/a").await;
    assert_eq!(h.core.unlink(ROOT_INO, "a").await, Err(Errno::EROFS));
    assert_eq!(
        h.core.rename(ROOT_INO, "a", ROOT_INO, "b", false).await,
        Err(Errno::EROFS)
    );
    assert_eq!(h.core.mkdir(ROOT_INO, "d").await.unwrap_err(), Errno::EROFS);
}

// Concurrency model rule 1: name changes wait for an upload of the same file.

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rename_waits_for_an_upload_in_flight_and_the_file_ends_up_at_the_new_name() {
    let h = Harness::new().await;
    h.put("/draft.txt", "v1").await;
    let ino = h.ino("/draft.txt").await;
    let opened = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"v2"))
        .await
        .unwrap();
    let hold = h.core.hold_requests(RequestKind::Batch);
    let flush = tokio::spawn({
        let core = h.core.clone();
        let fh = opened.fh;
        async move { core.flush(fh).await }
    });
    hold.entered().await; // the upload has read the old path and is on the wire
    let rename = tokio::spawn({
        let core = h.core.clone();
        async move {
            core.rename(ROOT_INO, "draft.txt", ROOT_INO, "final.txt", false)
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !rename.is_finished(),
        "the rename waits for the upload's InodeLock"
    );
    hold.release();
    flush.await.unwrap().unwrap();
    rename.await.unwrap().unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/final.txt").await, b"v2");
    assert!(
        h.server_lacks("/draft.txt").await,
        "nothing left at the old name"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_rename_waits_for_an_upload_inside_it() {
    let h = Harness::new().await;
    h.put("/d/a.txt", "old").await;
    let ino = h.ino("/d/a.txt").await;
    let opened = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"new"))
        .await
        .unwrap();
    let hold = h.core.hold_requests(RequestKind::Batch);
    let flush = tokio::spawn({
        let core = h.core.clone();
        let fh = opened.fh;
        async move { core.flush(fh).await }
    });
    hold.entered().await;
    let rename = tokio::spawn({
        let core = h.core.clone();
        async move { core.rename(ROOT_INO, "d", ROOT_INO, "e", false).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !rename.is_finished(),
        "the folder rename waits for the upload below it"
    );
    hold.release();
    flush.await.unwrap().unwrap();
    rename.await.unwrap().unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/e/a.txt").await, b"new");
    assert!(h.server_lacks("/d/a.txt").await);
}

/// A record fresh for the whole test: opens during a held move make no `stat`.
const LONG_FRESHNESS: Duration = Duration::from_secs(60);
/// How long a save or create below a held folder move is given to finish early.
const EARLY: Duration = Duration::from_millis(300);

/// Spec B-04: the file is opened **after** the rename computed its lock set, so the rename
/// does not hold its InodeLock. Its save waits for the rename and goes to the new path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_save_opened_during_a_folder_rename_lands_at_the_new_path() {
    let h = Harness::with_config(|c| c.metadata_freshness = LONG_FRESHNESS).await;
    h.put("/d/x", "old").await;
    h.ino("/d").await;
    let x = h.ino("/d/x").await;
    let hold = h.core.hold_answers(RequestKind::Move);
    let rename = tokio::spawn({
        let core = h.core.clone();
        async move { core.rename(ROOT_INO, "d", ROOT_INO, "e", false).await }
    });
    hold.entered().await; // the server has moved `d`; the mount has not seen the answer
    let opened = h.core.open(x, truncate_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"new"))
        .await
        .unwrap();
    let mut flush = tokio::spawn({
        let core = h.core.clone();
        let fh = opened.fh;
        async move { core.flush(fh).await }
    });
    let early = tokio::time::timeout(EARLY, &mut flush).await;
    hold.release();
    assert_eq!(rename.await.unwrap(), Ok(()));
    let flushed = match early {
        Ok(joined) => joined.unwrap(),
        Err(_) => flush.await.unwrap(),
    };
    assert_eq!(flushed, Ok(()));
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/e/x").await, b"new");
    assert!(h.server_lacks("/d/x").await);
}

/// Spec X-8: an immediate claim (`O_EXCL` of a lock file) in a folder being renamed waits
/// for the rename and claims its name under the new path, instead of re-creating the old
/// folder on the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_exclusive_create_during_a_folder_rename_lands_at_the_new_path() {
    let h = Harness::with_config(|c| c.metadata_freshness = LONG_FRESHNESS).await;
    h.put("/d/seed", "seed").await;
    let d = h.ino("/d").await;
    let hold = h.core.hold_answers(RequestKind::Move);
    let rename = tokio::spawn({
        let core = h.core.clone();
        async move { core.rename(ROOT_INO, "d", ROOT_INO, "e", false).await }
    });
    hold.entered().await;
    let mut create = tokio::spawn({
        let core = h.core.clone();
        async move { core.create(d, "n.lock", exclusive_mode()).await }
    });
    let early = tokio::time::timeout(EARLY, &mut create).await;
    hold.release();
    assert_eq!(rename.await.unwrap(), Ok(()));
    let created = match early {
        Ok(joined) => joined.unwrap(),
        Err(_) => create.await.unwrap(),
    };
    let (_, opened) = created.expect("the create succeeds");
    h.core.release(opened.fh).await;
    assert!(
        h.server_lacks("/d/n.lock").await,
        "nothing re-created at the old path"
    );
    assert_eq!(h.server_bytes("/e/n.lock").await, b"");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unlink_during_a_new_files_first_upload_leaves_nothing_on_the_server() {
    let h = Harness::new().await;
    let (root, _) = h.parent_and_name("/x").await;
    let (_, opened) = h.core.create(root, "temp.txt", write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"scratch"))
        .await
        .unwrap();
    let hold = h.core.hold_requests(RequestKind::Batch);
    let flush = tokio::spawn({
        let core = h.core.clone();
        let fh = opened.fh;
        async move { core.flush(fh).await }
    });
    hold.entered().await; // the first upload (If-None-Match: *) is on the wire
    let unlink = tokio::spawn({
        let core = h.core.clone();
        async move { core.unlink(ROOT_INO, "temp.txt").await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !unlink.is_finished(),
        "the unlink waits for the upload's InodeLock"
    );
    hold.release();
    flush.await.unwrap().unwrap();
    unlink.await.unwrap().unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    assert!(
        h.server_lacks("/temp.txt").await,
        "the uploaded file was deleted after all"
    );
    assert!(matches!(
        h.core.lookup(ROOT_INO, "temp.txt").await.unwrap(),
        Lookup::NotFound { .. }
    ));
}

#[tokio::test]
async fn releasing_an_unlinked_pending_create_leaves_a_new_file_of_the_same_name_alone() {
    let h = Harness::new().await;
    let (_, old) = h
        .core
        .create(ROOT_INO, "scratch.txt", write_mode())
        .await
        .unwrap();
    h.core.unlink(ROOT_INO, "scratch.txt").await.unwrap();
    let (entry, new) = h
        .core
        .create(ROOT_INO, "scratch.txt", write_mode())
        .await
        .unwrap();
    h.core.release(old.fh).await;
    let Lookup::Found(found) = h.core.lookup(ROOT_INO, "scratch.txt").await.unwrap() else {
        panic!("the new file vanished when the unlinked one was released");
    };
    assert_eq!(found.attr.ino, entry.attr.ino);
    h.core
        .write(new.fh, 0, Bytes::from_static(b"kept"))
        .await
        .unwrap();
    h.core.flush(new.fh).await.unwrap();
    h.core.release(new.fh).await;
    h.settle().await;
    assert_eq!(h.server_bytes("/scratch.txt").await, b"kept");
}

#[tokio::test]
async fn an_unlinked_files_state_is_dropped_once_nothing_uses_it() {
    let h = Harness::new().await;
    h.put("/closed.txt", "x").await;
    h.read_file("/closed.txt").await.unwrap();
    let closed = h.ino("/closed.txt").await;
    assert!(h.core.tracks_file_state(closed));
    h.core.unlink(ROOT_INO, "closed.txt").await.unwrap();
    assert!(
        !h.core.tracks_file_state(closed),
        "nothing holds an unlinked closed file"
    );

    h.put("/open.txt", "x").await;
    let open = h.ino("/open.txt").await;
    let opened = h.core.open(open, write_mode()).await.unwrap();
    h.core.unlink(ROOT_INO, "open.txt").await.unwrap();
    assert!(
        h.core.tracks_file_state(open),
        "its write handle still shares the buffer"
    );
    h.core.release(opened.fh).await;
    assert!(!h.core.tracks_file_state(open));
}

#[tokio::test]
async fn a_replaced_files_state_is_dropped() {
    let h = Harness::new().await;
    h.put("/doc.md", "v1").await;
    h.read_file("/doc.md").await.unwrap();
    let old = h.ino("/doc.md").await;
    editor_save(&h, "/doc.md", b"v2").await.unwrap();
    assert!(!h.core.tracks_file_state(old));
}

#[tokio::test]
async fn the_status_folder_takes_no_new_names() {
    let h = Harness::new().await;
    let status = h.ino("/.mindmount").await;
    assert_eq!(
        h.core.create(status, "x", write_mode()).await.unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        h.core.mkdir(ROOT_INO, ".mindmount").await.unwrap_err(),
        Errno::EPERM
    );
    assert_eq!(h.core.unlink(status, "errors").await, Err(Errno::EROFS));
}

#[tokio::test]
async fn a_folder_rename_onto_a_local_folder_with_entries_is_enotempty() {
    let h = Harness::new().await;
    h.core.mkdir(ROOT_INO, "src").await.unwrap();
    let dst = h.core.mkdir(ROOT_INO, "dst").await.unwrap();
    h.core.mkdir(dst.attr.ino, "inner").await.unwrap();
    assert_eq!(
        h.core.rename(ROOT_INO, "src", ROOT_INO, "dst", false).await,
        Err(Errno::ENOTEMPTY)
    );
    h.core.rmdir(dst.attr.ino, "inner").await.unwrap();
    h.core
        .rename(ROOT_INO, "src", ROOT_INO, "dst", false)
        .await
        .unwrap();
    assert!(matches!(
        h.core.lookup(ROOT_INO, "src").await.unwrap(),
        Lookup::NotFound { .. }
    ));
}

#[tokio::test]
async fn renaming_onto_a_local_new_file_that_another_mount_created_is_estale() {
    let h = Harness::new().await;
    h.write_file("/a", b"mine").await.unwrap();
    let (_, pending) = h.core.create(ROOT_INO, "b", write_mode()).await.unwrap();
    h.put("/b", "theirs").await;
    assert_eq!(
        h.core.rename(ROOT_INO, "a", ROOT_INO, "b", false).await,
        Err(Errno::ESTALE)
    );
    assert_eq!(h.server_bytes("/b").await, b"theirs");
    assert_eq!(h.server_bytes("/a").await, b"mine");
    h.core.release(pending.fh).await;
}

#[tokio::test]
async fn renaming_onto_a_local_new_file_replaces_it() {
    let h = Harness::new().await;
    h.write_file("/a", b"mine").await.unwrap();
    let (entry, pending) = h.core.create(ROOT_INO, "b", write_mode()).await.unwrap();
    h.core
        .write(pending.fh, 0, Bytes::from_static(b"replaced"))
        .await
        .unwrap();
    h.core
        .rename(ROOT_INO, "a", ROOT_INO, "b", false)
        .await
        .unwrap();
    h.core.flush(pending.fh).await.unwrap();
    h.core.release(pending.fh).await;
    assert_eq!(h.server_bytes("/b").await, b"mine");
    assert!(!h.core.tracks_file_state(entry.attr.ino));
}

#[tokio::test]
async fn renaming_a_new_file_still_open_uploads_it_then_moves_it() {
    let h = Harness::new().await;
    let (_, opened) = h
        .core
        .create(ROOT_INO, "new.tmp", write_mode())
        .await
        .unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"unflushed"))
        .await
        .unwrap();
    let before = h.counts();
    h.core
        .rename(ROOT_INO, "new.tmp", ROOT_INO, "new.txt", false)
        .await
        .unwrap();
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Put], used[RequestKind::Move]), (1, 1));
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/new.txt").await, b"unflushed");
    assert!(h.server_lacks("/new.tmp").await);
}

#[tokio::test]
async fn a_move_to_a_name_that_appeared_since_the_mount_looked_is_estale() {
    let h = Harness::new().await;
    h.put("/a", "mine").await;
    h.ino("/a").await;
    assert!(matches!(
        h.core.lookup(ROOT_INO, "b").await.unwrap(),
        Lookup::NotFound { .. }
    ));
    let hold = h.core.hold_requests(RequestKind::Move);
    let rename = tokio::spawn({
        let core = h.core.clone();
        async move { core.rename(ROOT_INO, "a", ROOT_INO, "b", false).await }
    });
    hold.entered().await; // the mount believed `b` free and the move is on the wire
    h.put("/b", "theirs").await;
    hold.release();
    assert_eq!(rename.await.unwrap(), Err(Errno::ESTALE));
    assert_eq!(h.server_bytes("/b").await, b"theirs");
    assert!(h.core.error_log_text().contains("rename /b ESTALE"));
}

#[tokio::test]
async fn a_folder_cannot_move_into_its_own_subtree() {
    let h = Harness::new().await;
    h.put("/d/x", "x").await;
    let d = h.ino("/d").await;
    assert_eq!(
        h.core.rename(ROOT_INO, "d", d, "inside", false).await,
        Err(Errno::EINVAL)
    );
}

#[tokio::test]
async fn unlinking_a_local_folder_is_eisdir() {
    let h = Harness::new().await;
    h.core.mkdir(ROOT_INO, "local").await.unwrap();
    assert_eq!(h.core.unlink(ROOT_INO, "local").await, Err(Errno::EISDIR));
}

#[tokio::test]
async fn a_local_folder_renamed_to_a_free_name_stays_local() {
    let h = Harness::new().await;
    let folder = h.core.mkdir(ROOT_INO, "before").await.unwrap();
    let before = h.counts();
    h.core
        .rename(ROOT_INO, "before", ROOT_INO, "after", false)
        .await
        .unwrap();
    assert_eq!(
        h.counts().since(&before)[RequestKind::Move],
        0,
        "nothing on the server to move"
    );
    let Lookup::Found(found) = h.core.lookup(ROOT_INO, "after").await.unwrap() else {
        panic!("the renamed folder is missing");
    };
    assert_eq!(found.attr.ino, folder.attr.ino);
    assert!(matches!(
        h.core.lookup(ROOT_INO, "before").await.unwrap(),
        Lookup::NotFound { .. }
    ));
}

#[tokio::test]
async fn a_file_moved_into_a_new_folder_is_listed_there_and_keeps_it_non_empty() {
    let h = Harness::new().await;
    h.put("/data.csv", "a,b").await;
    h.ino("/data.csv").await;
    let out = h.core.mkdir(ROOT_INO, "out").await.unwrap().attr.ino;
    h.core
        .rename(ROOT_INO, "data.csv", out, "data.csv", false)
        .await
        .unwrap();
    assert_eq!(h.names_in(out).await, [".", "..", "data.csv"]);
    assert_eq!(h.core.rmdir(ROOT_INO, "out").await, Err(Errno::ENOTEMPTY));
    assert_eq!(h.server_bytes("/out/data.csv").await, b"a,b");
}

#[tokio::test]
async fn a_new_file_moved_into_a_new_folder_is_listed_there_and_keeps_it_non_empty() {
    let h = Harness::new().await;
    let (_, opened) = h
        .core
        .create(ROOT_INO, "new.txt", write_mode())
        .await
        .unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"unflushed"))
        .await
        .unwrap();
    let out = h.core.mkdir(ROOT_INO, "out").await.unwrap().attr.ino;
    h.core
        .rename(ROOT_INO, "new.txt", out, "new.txt", false)
        .await
        .unwrap();
    assert_eq!(h.names_in(out).await, [".", "..", "new.txt"]);
    assert_eq!(h.core.rmdir(ROOT_INO, "out").await, Err(Errno::ENOTEMPTY));
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/out/new.txt").await, b"unflushed");
}

#[tokio::test]
async fn a_folder_moved_into_a_new_folder_is_listed_there() {
    let h = Harness::new().await;
    h.put("/src/a.txt", "x").await;
    h.ino("/src").await;
    let out = h.core.mkdir(ROOT_INO, "out").await.unwrap().attr.ino;
    h.core
        .rename(ROOT_INO, "src", out, "src", false)
        .await
        .unwrap();
    assert_eq!(h.names_in(out).await, [".", "..", "src"]);
    assert_eq!(h.core.rmdir(ROOT_INO, "out").await, Err(Errno::ENOTEMPTY));
}

// Spec "Buffers belong to the inode": an unlinked or replaced file's open handles keep
// working, `fstat` and `ftruncate` included.

#[tokio::test]
async fn getattr_of_an_unlinked_open_file_answers_from_its_buffer() {
    let h = Harness::with_short_freshness().await;
    h.put("/f.txt", "abc").await;
    let ino = h.ino("/f.txt").await;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 3, Bytes::from_static(b"defg"))
        .await
        .unwrap();
    h.core.unlink(ROOT_INO, "f.txt").await.unwrap();
    tokio::time::sleep(PAST_FRESHNESS).await;
    let before = h.counts();
    let attr = h.core.getattr(ino).await.unwrap().attr;
    assert_eq!((attr.ino, attr.size), (ino, 7));
    assert_eq!(h.counts().since(&before).total(), 0, "never asks by path");
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn getattr_of_a_replaced_open_file_keeps_its_own_inode() {
    let h = Harness::new().await;
    h.put("/target.txt", "old").await;
    let old = h.ino("/target.txt").await;
    let reader = h.core.open(old, OpenMode::read_only()).await.unwrap();
    editor_save(&h, "/target.txt", b"replacement")
        .await
        .unwrap();
    let attr = h.core.getattr(old).await.unwrap().attr;
    assert_eq!((attr.ino, attr.size), (old, 3));
    assert_ne!(h.ino("/target.txt").await, old);
    h.core.release(reader.fh).await;
}

#[tokio::test]
async fn truncating_an_unlinked_open_file_cuts_its_buffer() {
    let h = Harness::new().await;
    h.put("/f.txt", "abcdef").await;
    let ino = h.ino("/f.txt").await;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    h.core.unlink(ROOT_INO, "f.txt").await.unwrap();
    let attr = h
        .core
        .setattr(
            ino,
            Some(opened.fh),
            SetAttr {
                size: Some(2),
                ..SetAttr::default()
            },
        )
        .await
        .unwrap()
        .attr;
    assert_eq!((attr.ino, attr.size), (ino, 2));
    h.core.release(opened.fh).await;
    h.settle().await;
    assert!(h.server_lacks("/f.txt").await);
}

/// Rounds of each concurrent rename and save in the deadlock guard.
const ROUNDS: usize = 20;
/// The deadlock guard's whole run: far longer than it needs, short of hanging CI.
const DEADLOCK_GUARD: Duration = Duration::from_secs(60);

/// The inode and name of the first of `names` that `parent` has now.
async fn first_found<'a>(
    core: &MountCore,
    parent: Ino,
    names: [&'a str; 2],
) -> Option<(Ino, &'a str)> {
    for name in names {
        if let Ok(Lookup::Found(entry)) = core.lookup(parent, name).await {
            return Some((entry.attr.ino, name));
        }
    }
    None
}

/// Renames whichever of `a` and `b` is in `parent` to the other. A rename racing a rename of
/// a folder above it may find its source gone (`ENOENT`); anything else is a failure.
async fn swap_names(core: &MountCore, parent: Ino, a: &str, b: &str) {
    let Some((_, from)) = first_found(core, parent, [a, b]).await else {
        return;
    };
    let to = if from == a { b } else { a };
    match core.rename(parent, from, parent, to, false).await {
        Ok(()) | Err(Errno::ENOENT) => {}
        Err(errno) => panic!("rename {from} -> {to}: {errno:?}"),
    }
}

/// Opens `ino` with `O_TRUNC`. An open is not held back by a rename: one whose `stat` lands
/// between the server move and the mount's own record of it finds no file (`ENOENT`), and the
/// program opens again.
async fn open_for_save(core: &MountCore, ino: Ino) -> Fh {
    loop {
        match core.open(ino, truncate_mode()).await {
            Ok(opened) => return opened.fh,
            Err(Errno::ENOENT) => tokio::task::yield_now().await,
            Err(errno) => panic!("open for a save: {errno:?}"),
        }
    }
}

/// The inner folder (`/o/i` under whichever names they have now).
async fn inner_folder(core: &MountCore) -> Option<Ino> {
    let (outer, _) = first_found(core, ROOT_INO, ["o", "o2"]).await?;
    let (inner, _) = first_found(core, outer, ["i", "j"]).await?;
    Some(inner)
}

/// Review Focus 1 and 2: nested folder renames and a rename of the file itself, each in its
/// own task, while every file below them is opened, saved and closed over and over (a file
/// opened after a rename computed its lock set is saved through the gate). Nothing waits forever, and
/// each file's last save is on the server at its final path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_renames_and_saves_never_deadlock() {
    const FILES: [&str; 3] = ["f0", "f1", "f2"];
    let h = Harness::new().await;
    for name in FILES {
        h.put(&format!("/o/i/{name}"), "initial").await;
    }
    let mut tasks = tokio::task::JoinSet::new();
    for (k, name) in FILES.into_iter().enumerate() {
        let ino = h.ino(&format!("/o/i/{name}")).await;
        let core = h.core.clone();
        tasks.spawn(async move {
            for round in 0..ROUNDS {
                let fh = open_for_save(&core, ino).await;
                let content = format!("f{k}-v{round:02}");
                core.write(fh, 0, Bytes::from(content)).await.unwrap();
                assert_eq!(core.flush(fh).await, Ok(()), "save {round} of f{k}");
                core.release(fh).await;
            }
        });
    }
    let core = h.core.clone();
    tasks.spawn(async move {
        for _ in 0..2 * ROUNDS {
            swap_names(&core, ROOT_INO, "o", "o2").await;
        }
    });
    let core = h.core.clone();
    tasks.spawn(async move {
        for _ in 0..2 * ROUNDS {
            if let Some((outer, _)) = first_found(&core, ROOT_INO, ["o", "o2"]).await {
                swap_names(&core, outer, "i", "j").await;
            }
        }
    });
    let core = h.core.clone();
    tasks.spawn(async move {
        for _ in 0..2 * ROUNDS {
            if let Some(inner) = inner_folder(&core).await {
                swap_names(&core, inner, "f0", "g0").await;
            }
        }
    });
    tokio::time::timeout(DEADLOCK_GUARD, async {
        while let Some(joined) = tasks.join_next().await {
            joined.unwrap();
        }
    })
    .await
    .expect("every rename and save finishes");

    for (k, names) in [["f0", "g0"], ["f1", "f1"], ["f2", "f2"]]
        .iter()
        .enumerate()
    {
        let mut found = Vec::new();
        for outer in ["o", "o2"] {
            for inner in ["i", "j"] {
                for name in names {
                    let path = format!("/{outer}/{inner}/{name}");
                    if !found.contains(&path) && !h.server_lacks(&path).await {
                        found.push(path);
                    }
                }
            }
        }
        assert_eq!(found.len(), 1, "f{k} is at exactly one path: {found:?}");
        let last = format!("f{k}-v{:02}", ROUNDS - 1);
        assert_eq!(h.server_bytes(&found[0]).await, last.as_bytes());
    }
}

#[tokio::test]
async fn renaming_a_folder_with_its_own_acl_without_write_access_above_it_is_eacces() {
    let h = Harness::as_user("alice").await;
    h.put("/projects/a/f", "x").await;
    h.put("/home/x", "x").await;
    h.server.set_acl("/projects", &[]).await;
    h.server.restrict("/projects/a", "alice").await;
    h.server.restrict("/home", "alice").await;
    let projects = h.ino("/projects").await;
    let home = h.ino("/home").await;

    assert_eq!(
        h.core.rename(projects, "a", home, "a", false).await,
        Err(Errno::EACCES)
    );
    assert_eq!(h.read_file("/projects/a/f").await.unwrap(), b"x");
}

/// Alice can write the file, not the folder it is in. A delete is sent later, so the answer must
/// not be a success that the server then refuses.
#[tokio::test]
async fn removing_a_file_with_its_own_acl_from_a_read_only_folder_is_eacces() {
    let h = Harness::as_user("alice").await;
    h.put("/ro/a", "x").await;
    h.put("/home/x", "x").await;
    h.server
        .set_acl("/ro", &[(PrincipalType::User, "alice", true, false)])
        .await;
    h.server.restrict("/ro/a", "alice").await;
    let ro = h.ino("/ro").await;
    let home = h.ino("/home").await;

    assert_eq!(h.core.unlink(ro, "a").await, Err(Errno::EACCES));
    assert_eq!(
        h.core.rename(ro, "a", home, "a", false).await,
        Err(Errno::EACCES)
    );
    assert_eq!(
        h.core.rename(ro, "a", home, "x", false).await,
        Err(Errno::EACCES)
    );
    h.write_file("/ro/a", b"edited").await.unwrap();
    assert_eq!(h.server_bytes("/ro/a").await, b"edited");
    assert_eq!(h.core.unlink(ro, "gone").await, Err(Errno::ENOENT));
}
