//! Spec "Local-only names" (macOS mount): entries such as `.DS_Store`, `._*` and `.Trashes`
//! live in the mount's own work folder and are never sent to the server.
use crate::common;

use bytes::Bytes;
use common::{Harness, PAST_FRESHNESS, SHORT_FRESHNESS, is_missing, p, truncate_mode, write_mode};
use mindmount_mount::attr::{Ino, ROOT_INO, STATUS_DIR_INO};
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;
use mindmount_mount::{Lookup, MountConfig, OpenMode, SetAttr};

/// Records and "not found" answers expire after `SHORT_FRESHNESS`, so a test can wait past
/// them and see whether the mount asks the server again.
fn short_windows(config: &mut MountConfig) {
    config.metadata_freshness = SHORT_FRESHNESS;
    config.negative_ttl = SHORT_FRESHNESS;
}

/// `open(name, O_CREAT|O_WRONLY)`, one write of `data`, close: the new file's inode.
async fn create_file(h: &Harness, parent: Ino, name: &str, data: &[u8]) -> Ino {
    let (entry, opened) = h.core.create(parent, name, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::copy_from_slice(data))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    entry.attr.ino
}

#[tokio::test]
async fn ds_store_is_created_and_listed_without_a_request() {
    let h = Harness::nfs().await;
    h.put("/docs/a.md", "x").await;
    let docs = h.ino("/docs").await;
    let before = h.counts();
    let (_, opened) = h
        .core
        .create(docs, ".DS_Store", write_mode())
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    assert_eq!(h.counts().since(&before).total(), 0, "no request");
    assert_eq!(h.names_in(docs).await, [".", "..", ".DS_Store", "a.md"]);
    assert!(h.server_lacks("/docs/.DS_Store").await);
}

#[tokio::test]
async fn trashes_folder_and_its_children_are_local() {
    let h = Harness::nfs().await;
    let before = h.counts();
    let trashes = h.core.mkdir(ROOT_INO, ".Trashes").await.unwrap().attr.ino;
    create_file(&h, trashes, "x", b"trash").await;
    h.settle().await;
    assert_eq!(h.names_in(trashes).await, [".", "..", "x"]);
    assert_eq!(h.counts().since(&before).total(), 0, "no request");
    assert!(h.server_lacks("/.Trashes/x").await);
    assert!(h.server_lacks("/.Trashes").await);
}

#[tokio::test]
async fn lookup_finds_a_local_only_entry_without_a_request() {
    let h = Harness::nfs_with(short_windows).await;
    create_file(&h, ROOT_INO, ".DS_Store", b"finder").await;
    let trashes = h.core.mkdir(ROOT_INO, ".Trashes").await.unwrap().attr.ino;
    h.settle().await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    let before = h.counts();
    let Lookup::Found(entry) = h.core.lookup(ROOT_INO, ".DS_Store").await.unwrap() else {
        panic!(".DS_Store is found");
    };
    assert_eq!(entry.attr.size, 6);
    assert!(is_missing(
        &h.core.lookup(trashes, "nothing").await.unwrap()
    ));
    assert_eq!(h.counts().since(&before).total(), 0, "no request");
}

#[tokio::test]
async fn ds_store_reads_back_what_was_written() {
    let h = Harness::nfs().await;
    let ino = create_file(&h, ROOT_INO, ".DS_Store", b"finder view").await;
    let before = h.counts();
    assert_eq!(h.read_file("/.DS_Store").await.unwrap(), b"finder view");

    let opened = h.core.open(ino, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 7, Bytes::from_static(b"tags"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.read_file("/.DS_Store").await.unwrap(), b"finder tags");
    assert_eq!(h.core.getattr(ino).await.unwrap().attr.size, 11);
    assert_eq!(h.counts().since(&before).total(), 0, "no request");
}

#[tokio::test]
async fn appledouble_file_is_never_uploaded() {
    let h = Harness::nfs().await;
    h.put("/a", "data").await;
    let before = h.counts();
    let (_, opened) = h.core.create(ROOT_INO, "._a", write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"resource fork"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.fsync(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.core.send_queue_and_wait().await.unwrap();
    assert_eq!(h.counts().since(&before).total(), 0, "no request");
    assert!(h.server_lacks("/._a").await);
}

#[tokio::test]
async fn truncate_of_a_local_only_file_is_local() {
    let h = Harness::nfs().await;
    let ino = create_file(&h, ROOT_INO, ".DS_Store", b"0123456789").await;
    let before = h.counts();
    let cut = SetAttr {
        size: Some(4),
        ..SetAttr::default()
    };
    assert_eq!(h.core.setattr(ino, None, cut).await.unwrap().attr.size, 4);
    assert_eq!(h.read_file("/.DS_Store").await.unwrap(), b"0123");

    let opened = h.core.open(ino, truncate_mode()).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.read_file("/.DS_Store").await.unwrap(), b"");
    let read_only = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    h.core.release(read_only.fh).await;
    assert_eq!(h.counts().since(&before).total(), 0, "no request");
}

/// The files holding local-only content in the mount's work folder.
fn local_content_files(h: &Harness) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(h.core.work_dir().join("local"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn rename_within_local_only_names_is_local() {
    let h = Harness::nfs().await;
    create_file(&h, ROOT_INO, "._a", b"fork").await;
    create_file(&h, ROOT_INO, ".DS_Store", b"view").await;
    let trashes = h.core.mkdir(ROOT_INO, ".Trashes").await.unwrap().attr.ino;
    let before = h.counts();
    h.core
        .rename(ROOT_INO, "._a", ROOT_INO, "._b", false)
        .await
        .unwrap();
    h.core
        .rename(ROOT_INO, ".DS_Store", trashes, ".DS_Store", false)
        .await
        .unwrap();
    assert_eq!(h.counts().since(&before).total(), 0, "no request");
    assert_eq!(h.read_file("/._b").await.unwrap(), b"fork");
    assert_eq!(h.read_file("/.Trashes/.DS_Store").await.unwrap(), b"view");
    assert_eq!(h.names_in(trashes).await, [".", "..", ".DS_Store"]);
    assert!(h.server_lacks("/._b").await);
}

#[tokio::test]
async fn rename_across_the_boundary_is_exdev() {
    let h = Harness::nfs().await;
    h.put("/a", "server").await;
    h.ino("/a").await;
    create_file(&h, ROOT_INO, "._a", b"fork").await;
    let trashes = h.core.mkdir(ROOT_INO, ".Trashes").await.unwrap().attr.ino;
    assert_eq!(
        h.core.rename(ROOT_INO, "._a", ROOT_INO, "b", false).await,
        Err(Errno::EXDEV)
    );
    assert_eq!(
        h.core.rename(ROOT_INO, "a", trashes, "a", false).await,
        Err(Errno::EXDEV)
    );
    assert_eq!(
        h.core.rename(ROOT_INO, "a", ROOT_INO, "._c", false).await,
        Err(Errno::EXDEV)
    );
    assert_eq!(h.read_file("/._a").await.unwrap(), b"fork");
    assert_eq!(h.server_bytes("/a").await, b"server");
    assert!(h.server_lacks("/b").await);
}

#[tokio::test]
async fn folder_rename_carries_local_only_entries() {
    let h = Harness::nfs().await;
    h.put("/docs/a.md", "x").await;
    let docs = h.ino("/docs").await;
    let ds_store = create_file(&h, docs, ".DS_Store", b"view").await;
    let fresh = h.core.mkdir(ROOT_INO, "fresh").await.unwrap().attr.ino;
    create_file(&h, fresh, "._b", b"fork").await;

    h.core
        .rename(ROOT_INO, "docs", ROOT_INO, "notes", false)
        .await
        .unwrap();
    h.core
        .rename(ROOT_INO, "fresh", ROOT_INO, "newer", false)
        .await
        .unwrap();
    assert_eq!(h.ino("/notes/.DS_Store").await, ds_store);
    assert_eq!(h.read_file("/notes/.DS_Store").await.unwrap(), b"view");
    assert_eq!(h.read_file("/newer/._b").await.unwrap(), b"fork");
    assert!(h.server_lacks("/notes/.DS_Store").await);
    assert_eq!(h.server_bytes("/notes/a.md").await, b"x");
}

#[tokio::test]
async fn unlink_of_a_local_only_file_is_local() {
    let h = Harness::nfs().await;
    let ino = create_file(&h, ROOT_INO, ".DS_Store", b"view").await;
    let open = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let before = h.counts();
    h.core.unlink(ROOT_INO, ".DS_Store").await.unwrap();
    assert_eq!(h.counts().since(&before).total(), 0, "no request");
    assert!(local_content_files(&h).is_empty(), "its content is removed");
    assert_eq!(
        h.core.read(open.fh, 0, 64).await.unwrap(),
        Bytes::from_static(b"view"),
        "an open handle keeps reading"
    );
    h.core.release(open.fh).await;
    assert!(!h.names_in(ROOT_INO).await.contains(&".DS_Store".to_owned()));
}

#[tokio::test]
async fn rmdir_with_a_ds_store_is_enotempty() {
    let h = Harness::nfs().await;
    h.put("/s/a", "x").await;
    let s = h.ino("/s").await;
    create_file(&h, s, ".DS_Store", b"view").await;
    let d = h.core.mkdir(ROOT_INO, "d").await.unwrap().attr.ino;
    create_file(&h, d, ".DS_Store", b"view").await;
    let trashes = h.core.mkdir(ROOT_INO, ".Trashes").await.unwrap().attr.ino;
    create_file(&h, trashes, "x", b"trash").await;

    h.core.unlink(s, "a").await.unwrap();
    for folder in ["s", "d", ".Trashes"] {
        assert_eq!(
            h.core.rmdir(ROOT_INO, folder).await,
            Err(Errno::ENOTEMPTY),
            "{folder}"
        );
    }
    h.core.unlink(s, ".DS_Store").await.unwrap();
    h.core.unlink(d, ".DS_Store").await.unwrap();
    h.core.unlink(trashes, "x").await.unwrap();
    let before = h.counts();
    h.core.rmdir(ROOT_INO, ".Trashes").await.unwrap();
    assert_eq!(h.counts().since(&before).total(), 0, "no request");
    h.core.rmdir(ROOT_INO, "d").await.unwrap();
    h.core.rmdir(ROOT_INO, "s").await.unwrap();
    assert_eq!(h.names_in(ROOT_INO).await, [".", ".."]);
}

#[tokio::test]
async fn server_ds_store_is_readable_and_deletable_but_not_writable() {
    let h = Harness::nfs().await;
    h.put("/.DS_Store", "server view").await;
    h.put("/a", "a").await;
    let ino = h.ino("/.DS_Store").await;
    h.ino("/a").await;
    assert_eq!(h.read_file("/.DS_Store").await.unwrap(), b"server view");

    assert_eq!(
        h.core.open(ino, write_mode()).await.err(),
        Some(Errno::EPERM)
    );
    assert_eq!(
        h.core.open(ino, truncate_mode()).await.err(),
        Some(Errno::EPERM)
    );
    let cut = SetAttr {
        size: Some(0),
        ..SetAttr::default()
    };
    assert_eq!(
        h.core.setattr(ino, None, cut).await.err(),
        Some(Errno::EPERM)
    );
    assert_eq!(
        h.core
            .rename(ROOT_INO, ".DS_Store", ROOT_INO, "b", false)
            .await,
        Err(Errno::EPERM),
        "out of it"
    );
    assert_eq!(
        h.core
            .rename(ROOT_INO, "a", ROOT_INO, ".DS_Store", false)
            .await,
        Err(Errno::EPERM),
        "into it"
    );
    assert_eq!(
        h.core
            .create(ROOT_INO, ".DS_Store", write_mode())
            .await
            .err(),
        Some(Errno::EPERM),
        "no local entry over it"
    );
    assert_eq!(h.server_bytes("/.DS_Store").await, b"server view");

    h.core.unlink(ROOT_INO, ".DS_Store").await.unwrap();
    h.settle().await;
    assert!(h.server_lacks("/.DS_Store").await);
    assert_eq!(h.server_bytes("/a").await, b"a");
}

#[tokio::test]
async fn server_entry_appearing_drops_the_local_one() {
    let h = Harness::nfs().await;
    h.put("/d/a", "x").await;
    let d = h.ino("/d").await;
    let local_file = create_file(&h, d, ".DS_Store", b"local").await;
    let local_folder = h.core.mkdir(d, ".Trashes").await.unwrap().attr.ino;
    create_file(&h, local_folder, "x", b"trash").await;
    h.put("/d/.DS_Store", "server").await;
    h.put("/d/.Trashes", "a server file").await;

    let fh = h.core.opendir(d).await.unwrap();
    let listed: Vec<(String, Ino)> = h
        .core
        .readdir(fh, 0)
        .unwrap()
        .into_iter()
        .map(|item| (item.name, item.attr.ino))
        .collect();
    h.core.releasedir(fh);
    let names: Vec<&str> = listed.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, [".", "..", ".DS_Store", ".Trashes", "a"]);
    assert!(
        listed
            .iter()
            .all(|(_, ino)| *ino != local_file && *ino != local_folder),
        "the server's entries win"
    );
    assert_eq!(h.read_file("/d/.DS_Store").await.unwrap(), b"server");
    assert_eq!(h.read_file("/d/.Trashes").await.unwrap(), b"a server file");
    assert!(
        local_content_files(&h).is_empty(),
        "the local content is gone"
    );
}

#[tokio::test]
async fn folder_removed_elsewhere_drops_its_local_only_entries() {
    let h = Harness::nfs().await;
    h.put("/d/a", "x").await;
    let d = h.ino("/d").await;
    create_file(&h, d, ".DS_Store", b"view").await;
    let trashes = h.core.mkdir(d, ".Trashes").await.unwrap().attr.ino;
    create_file(&h, trashes, "x", b"trash").await;

    h.api().delete(&p("/d/a")).await.unwrap();
    assert!(!h.names_in(ROOT_INO).await.contains(&"d".to_owned()));
    assert!(
        local_content_files(&h).is_empty(),
        "the local content is gone"
    );
    assert!(is_missing(&h.core.lookup(d, ".DS_Store").await.unwrap()));

    h.put("/d/b", "y").await;
    assert_eq!(h.names_in(d).await, [".", "..", "b"]);
}

#[tokio::test]
async fn read_only_mount_refuses_local_only_creates() {
    let h = Harness::nfs_with(|config| config.read_only = true).await;
    let before = h.counts();
    assert_eq!(
        h.core
            .create(ROOT_INO, ".DS_Store", write_mode())
            .await
            .err(),
        Some(Errno::EROFS)
    );
    assert_eq!(
        h.core.mkdir(ROOT_INO, ".Trashes").await.err(),
        Some(Errno::EROFS)
    );
    assert_eq!(h.counts().since(&before).total(), 0, "no request");
}

#[tokio::test]
async fn status_folder_stays_read_only_for_local_only_names() {
    let h = Harness::nfs().await;
    assert_eq!(
        h.core
            .create(STATUS_DIR_INO, ".DS_Store", write_mode())
            .await
            .err(),
        Some(Errno::EROFS)
    );
    assert_eq!(
        h.core.mkdir(STATUS_DIR_INO, ".Trashes").await.err(),
        Some(Errno::EROFS)
    );
    assert!(is_missing(
        &h.core.lookup(STATUS_DIR_INO, ".DS_Store").await.unwrap()
    ));
    assert_eq!(
        h.names_in(STATUS_DIR_INO).await,
        [".", "..", "errors", "status"]
    );
}

#[tokio::test]
async fn local_only_content_is_gone_after_the_core_is_dropped() {
    let h = Harness::nfs().await;
    let ino = create_file(&h, ROOT_INO, ".DS_Store", b"view").await;
    let work_dir = h.core.work_dir().to_owned();
    let content = work_dir.join("local").join(ino.0.to_string());
    assert_eq!(std::fs::read(&content).unwrap(), b"view");
    drop(h.core);
    assert!(!content.exists());
    assert!(!work_dir.exists());
}

#[tokio::test]
async fn fuse_backend_uploads_ds_store_as_before() {
    let h = Harness::new().await;
    create_file(&h, ROOT_INO, ".DS_Store", b"view").await;
    h.settle().await;
    assert_eq!(h.server_bytes("/.DS_Store").await, b"view");
    assert!(local_content_files(&h).is_empty());
}

#[tokio::test]
async fn create_over_a_stale_record_of_a_server_entry_is_refused() {
    let h = Harness::nfs_with(short_windows).await;
    h.put("/.DS_Store", "server view").await;
    h.put("/.Trashes/x", "server trash").await;
    h.ino("/.DS_Store").await;
    h.ino("/.Trashes").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    assert_eq!(
        h.core
            .create(ROOT_INO, ".DS_Store", write_mode())
            .await
            .err(),
        Some(Errno::EPERM)
    );
    assert_eq!(
        h.core.mkdir(ROOT_INO, ".Trashes").await.err(),
        Some(Errno::EEXIST)
    );
    assert_eq!(h.read_file("/.DS_Store").await.unwrap(), b"server view");
    assert_eq!(h.server_bytes("/.DS_Store").await, b"server view");

    // Gone from the server since: the name is free for a local-only entry again.
    h.api().delete(&p("/.DS_Store")).await.unwrap();
    tokio::time::sleep(PAST_FRESHNESS).await;
    create_file(&h, ROOT_INO, ".DS_Store", b"local view").await;
    assert_eq!(h.read_file("/.DS_Store").await.unwrap(), b"local view");
    assert!(h.server_lacks("/.DS_Store").await);
}

#[tokio::test]
async fn a_folder_renamed_here_during_a_listing_keeps_its_local_only_entries() {
    let h = Harness::nfs().await;
    h.put("/p/x", "x").await;
    h.put("/src/d/a", "a").await;
    let parent = h.ino("/p").await;
    let d = h.ino("/src/d").await;
    create_file(&h, d, ".DS_Store", b"view").await;

    let hold = h.core.hold_answers(RequestKind::List);
    let listing = tokio::spawn({
        let core = h.core.clone();
        async move { core.opendir(parent).await }
    });
    hold.entered().await; // the answer, without `d`, is on its way
    let src = h.ino("/src").await;
    h.core.rename(src, "d", parent, "d", false).await.unwrap();
    hold.release();
    h.core.releasedir(listing.await.unwrap().unwrap());

    assert_eq!(local_content_files(&h).len(), 1, "the content is kept");
    assert_eq!(h.read_file("/p/d/.DS_Store").await.unwrap(), b"view");
}
