mod common;

use std::time::Duration;

use agent_fs_mount::attr::ROOT_INO;
use agent_fs_mount::errno::Errno;
use agent_fs_mount::remote::RequestKind;
use agent_fs_mount::{Lookup, OpenMode, SetAttr};
use bytes::Bytes;
use common::{Harness, p};

fn write_mode() -> OpenMode {
    OpenMode {
        write: true,
        ..OpenMode::default()
    }
}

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
    assert_eq!((used[RequestKind::Put], used[RequestKind::Move]), (1, 1));
    assert!(
        used.total() <= 5,
        "spec: an editor-style save costs at most 5 requests ({used:?})"
    );
    assert_eq!(h.server_bytes("/doc.md").await, b"v2");
    assert!(h.api().stat(&p("/doc.md.tmp")).await.is_err());
}

#[tokio::test]
async fn replacing_a_target_changed_elsewhere_is_rejected() {
    let h = Harness::new().await;
    h.put("/doc.md", "v1").await;
    h.read_file("/doc.md").await.unwrap();
    h.put("/doc.md", "v2 from elsewhere").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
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
    let opened = h
        .core
        .open(
            ino,
            OpenMode {
                write: true,
                truncate: true,
                ..OpenMode::default()
            },
        )
        .await
        .unwrap();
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
    assert_eq!(h.server_bytes("/e/a.txt").await, b"new");
    assert!(h.api().stat(&p("/d/a.txt")).await.is_err());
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
    assert!(h.api().stat(&p("/f.txt")).await.is_err());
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
    let h = Harness::new().await;
    h.put("/f.txt", "v1").await;
    h.read_file("/f.txt").await.unwrap();
    h.put("/f.txt", "v2").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    h.ino("/f.txt").await;
    assert_eq!(h.core.unlink(ROOT_INO, "f.txt").await, Err(Errno::ESTALE));
    assert_eq!(h.server_bytes("/f.txt").await, b"v2");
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
    h.server.anchor("/anchor").await;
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
        h.core.mkdir(ROOT_INO, "node_modules").await.unwrap_err(),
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

#[tokio::test]
async fn a_rename_waits_for_an_upload_in_flight_and_the_file_ends_up_at_the_new_name() {
    let h = Harness::new().await;
    h.put("/draft.txt", "v1").await;
    let ino = h.ino("/draft.txt").await;
    let opened = h
        .core
        .open(
            ino,
            OpenMode {
                write: true,
                truncate: true,
                ..OpenMode::default()
            },
        )
        .await
        .unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"v2"))
        .await
        .unwrap();
    let hold = h.core.hold_requests(RequestKind::Put);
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
        h.api().stat(&p("/draft.txt")).await.is_err(),
        "nothing left at the old name"
    );
}

#[tokio::test]
async fn a_folder_rename_waits_for_an_upload_inside_it() {
    let h = Harness::new().await;
    h.put("/d/a.txt", "old").await;
    let ino = h.ino("/d/a.txt").await;
    let opened = h
        .core
        .open(
            ino,
            OpenMode {
                write: true,
                truncate: true,
                ..OpenMode::default()
            },
        )
        .await
        .unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"new"))
        .await
        .unwrap();
    let hold = h.core.hold_requests(RequestKind::Put);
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
    assert!(h.api().stat(&p("/d/a.txt")).await.is_err());
}

#[tokio::test]
async fn an_unlink_during_a_new_files_first_upload_leaves_nothing_on_the_server() {
    let h = Harness::new().await;
    let (root, _) = h.parent_and_name("/x").await;
    let (_, opened) = h.core.create(root, "temp.txt", write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"scratch"))
        .await
        .unwrap();
    let hold = h.core.hold_requests(RequestKind::Put);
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
    assert!(
        h.api().stat(&p("/temp.txt")).await.is_err(),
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
    let status = h.ino("/.agent-fs").await;
    assert_eq!(
        h.core.create(status, "x", write_mode()).await.unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        h.core.mkdir(ROOT_INO, ".agent-fs").await.unwrap_err(),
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
    assert!(h.api().stat(&p("/new.tmp")).await.is_err());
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

async fn listed_names(h: &Harness, folder: u64) -> Vec<String> {
    let fh = h.core.opendir(folder).await.unwrap();
    let names = h
        .core
        .readdir(fh, 0)
        .unwrap()
        .into_iter()
        .map(|item| item.name)
        .collect();
    h.core.releasedir(fh);
    names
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
    assert_eq!(listed_names(&h, out).await, [".", "..", "data.csv"]);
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
    assert_eq!(listed_names(&h, out).await, [".", "..", "new.txt"]);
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
    assert_eq!(listed_names(&h, out).await, [".", "..", "src"]);
    assert_eq!(h.core.rmdir(ROOT_INO, "out").await, Err(Errno::ENOTEMPTY));
}

// Spec "Buffers belong to the inode": an unlinked or replaced file's open handles keep
// working, `fstat` and `ftruncate` included.

#[tokio::test]
async fn getattr_of_an_unlinked_open_file_answers_from_its_buffer() {
    let h = Harness::new().await;
    h.put("/f.txt", "abc").await;
    let ino = h.ino("/f.txt").await;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 3, Bytes::from_static(b"defg"))
        .await
        .unwrap();
    h.core.unlink(ROOT_INO, "f.txt").await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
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
        .setattr(ino, Some(opened.fh), SetAttr { size: Some(2) })
        .await
        .unwrap()
        .attr;
    assert_eq!((attr.ino, attr.size), (ino, 2));
    h.core.release(opened.fh).await;
    assert!(h.api().stat(&p("/f.txt")).await.is_err());
}
