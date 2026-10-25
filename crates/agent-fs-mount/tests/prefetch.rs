mod common;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use agent_fs_mount::OpenMode;
use agent_fs_mount::attr::{Ino, Kind};
use agent_fs_mount::remote::{Hold, RequestKind};
use agent_fs_proto::api::WriteBatchItem;
use common::{Harness, p};
use tokio::task::JoinHandle;

/// 4 × 4 × 4 folders with 2 small text files each (128 files, 84 folders).
async fn seed_tree(h: &Harness) {
    let mut items = Vec::new();
    for a in 0..4 {
        for b in 0..4 {
            for c in 0..4 {
                for f in 0..2 {
                    items.push(WriteBatchItem {
                        path: p(&format!("/tree/d{a}/d{b}/d{c}/f{f}.txt")),
                        content: format!("line {a}{b}{c}{f}\nNEEDLE\n"),
                        media_type: None,
                        external_key: None,
                        metadata: None,
                        if_version: None,
                    });
                }
            }
        }
    }
    h.api().write_batch(items).await.unwrap();
}

/// `grep -r`: depth-first, opendir + readdir every folder, open + read every file.
fn walk<'a>(h: &'a Harness, ino: Ino) -> Pin<Box<dyn Future<Output = usize> + 'a>> {
    Box::pin(async move {
        let fh = h.core.opendir(ino).await.unwrap();
        let items = h.core.readdir(fh, 0).unwrap();
        h.core.releasedir(fh);
        let mut matches = 0;
        for item in items.into_iter().skip(2) {
            match item.attr.kind {
                Kind::Dir => matches += walk(h, item.attr.ino).await,
                Kind::File => {
                    let opened = h
                        .core
                        .open(item.attr.ino, OpenMode::read_only())
                        .await
                        .unwrap();
                    let bytes = h.core.read(opened.fh, 0, 128 * 1024).await.unwrap();
                    h.core.release(opened.fh).await;
                    matches += usize::from(bytes.windows(6).any(|w| w == b"NEEDLE"));
                }
                Kind::Symlink => {}
            }
        }
        matches
    })
}

#[tokio::test]
async fn a_recursive_walk_reads_the_subtree_instead_of_every_folder_and_file() {
    let h = Harness::new().await;
    seed_tree(&h).await;
    let tree = h.ino("/tree").await;
    let before = h.counts();
    assert_eq!(walk(&h, tree).await, 128);
    let used = h.counts().since(&before);
    assert!(used[RequestKind::ReadBatch] >= 1, "{used:?}");
    assert!(
        used[RequestKind::List] <= 3,
        "only the opendirs before the walk was recognised: {used:?}"
    );
    assert_eq!(
        used[RequestKind::Get],
        0,
        "file content came inline with the subtree read: {used:?}"
    );
    assert!(used.total() <= 10, "{used:?}");
}

#[tokio::test]
async fn a_repeat_walk_reads_metadata_only_and_fetches_only_changed_files() {
    let h = Harness::new().await;
    seed_tree(&h).await;
    let tree = h.ino("/tree").await;
    assert_eq!(walk(&h, tree).await, 128);
    assert_eq!(
        h.core.subtree_pages_without_content(),
        0,
        "first walk: inline"
    );
    h.put("/tree/d1/d2/d3/f0.txt", "changed\nNEEDLE\n").await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    let before = h.counts();
    assert_eq!(walk(&h, tree).await, 128);
    let used = h.counts().since(&before);
    assert!(used[RequestKind::ReadBatch] >= 1, "{used:?}");
    assert_eq!(
        h.core.subtree_pages_without_content(),
        used[RequestKind::ReadBatch],
        "every page of the repeat read is metadata-only: {used:?}"
    );
    assert_eq!(
        used[RequestKind::Get],
        1,
        "only the changed file is fetched: {used:?}"
    );
    assert_eq!(
        h.read_file("/tree/d1/d2/d3/f0.txt").await.unwrap(),
        b"changed\nNEEDLE\n",
        "the changed file reads its new bytes"
    );
}

#[tokio::test]
async fn a_single_listing_never_prefetches() {
    let h = Harness::new().await;
    seed_tree(&h).await;
    // `ls` of three sibling folders: no call is inside the first one's folder.
    for folder in ["/tree/d0", "/tree/d1", "/tree/d2"] {
        let fh = h.core.opendir(h.ino(folder).await).await.unwrap();
        h.core.releasedir(fh);
    }
    assert_eq!(h.counts()[RequestKind::ReadBatch], 0);
}

const DEEP_FOLDER: &str = "/tree/d0/d0/d0";

/// Three nested `opendir`s: enough for the mount to recognise a walk and read the subtree.
async fn start_walk(h: &Harness) {
    for folder in ["/tree", "/tree/d0", "/tree/d0/d0"] {
        let fh = h.core.opendir(h.ino(folder).await).await.unwrap();
        h.core.releasedir(fh);
    }
    assert_eq!(h.counts()[RequestKind::ReadBatch], 1);
}

async fn list_names(h: &Harness, folder: &str) -> Vec<String> {
    let fh = h.core.opendir(h.ino(folder).await).await.unwrap();
    let names = h
        .core
        .readdir(fh, 0)
        .unwrap()
        .into_iter()
        .map(|i| i.name)
        .collect();
    h.core.releasedir(fh);
    names
}

#[tokio::test]
async fn a_file_this_mount_is_writing_is_read_from_its_buffer_not_the_snapshot() {
    let h = Harness::new().await;
    seed_tree(&h).await;
    start_walk(&h).await;
    let file = h.ino(&format!("{DEEP_FOLDER}/f0.txt")).await;
    let writer = h
        .core
        .open(
            file,
            OpenMode {
                write: true,
                truncate: true,
                ..OpenMode::default()
            },
        )
        .await
        .unwrap();
    h.core.write(writer.fh, 0, "mine".into()).await.unwrap();

    let reader = h.core.open(file, OpenMode::read_only()).await.unwrap();
    assert_eq!(&h.core.read(reader.fh, 0, 4096).await.unwrap()[..], b"mine");
    let fh = h.core.opendir(h.ino(DEEP_FOLDER).await).await.unwrap();
    let listed = h.core.readdir(fh, 0).unwrap();
    assert_eq!(
        listed
            .iter()
            .find(|i| i.name == "f0.txt")
            .unwrap()
            .attr
            .size,
        4
    );
}

/// The opendirs of `start_walk`, with the third (the one that reads the subtree) left
/// running in the background; `hold` keeps the subtree read's answer in transit.
async fn start_walk_with_answer_held(h: &Harness) -> (Arc<Hold>, JoinHandle<()>) {
    let mut inos = Vec::new();
    for folder in ["/tree", "/tree/d0", "/tree/d0/d0"] {
        inos.push(h.ino(folder).await);
    }
    let hold = h.core.hold_answers(RequestKind::ReadBatch);
    for ino in &inos[..2] {
        let fh = h.core.opendir(*ino).await.unwrap();
        h.core.releasedir(fh);
    }
    let core = h.core.clone();
    let third = inos[2];
    let walk = tokio::spawn(async move {
        let fh = core.opendir(third).await.unwrap();
        core.releasedir(fh);
    });
    hold.entered().await;
    (hold, walk)
}

#[tokio::test]
async fn a_subtree_read_answered_before_this_mounts_save_never_rolls_the_file_back() {
    let h = Harness::new().await;
    seed_tree(&h).await;
    let file = format!("{DEEP_FOLDER}/f0.txt");
    assert_eq!(h.read_file(&file).await.unwrap(), b"line 0000\nNEEDLE\n");
    let (hold, walk) = start_walk_with_answer_held(&h).await;
    h.write_file(&file, b"mine").await.unwrap();
    hold.release();
    walk.await.unwrap();
    list_names(&h, DEEP_FOLDER).await;
    assert_eq!(h.read_file(&file).await.unwrap(), b"mine");
    h.write_file(&file, b"mine again").await.unwrap();
    assert_eq!(h.server_bytes(&file).await, b"mine again");
}

#[tokio::test]
async fn an_unlink_during_a_subtree_read_stays_unlisted() {
    let h = Harness::new().await;
    seed_tree(&h).await;
    let folder = h.ino(DEEP_FOLDER).await;
    let (hold, walk) = start_walk_with_answer_held(&h).await;
    h.core.unlink(folder, "f1.txt").await.unwrap();
    hold.release();
    walk.await.unwrap();
    assert_eq!(list_names(&h, DEEP_FOLDER).await, [".", "..", "f0.txt"]);
}

#[tokio::test]
async fn an_exclusive_create_inside_a_walk_shows_in_the_next_listing() {
    let h = Harness::new().await;
    seed_tree(&h).await;
    start_walk(&h).await;
    let folder = h.ino(DEEP_FOLDER).await;
    let exclusive = OpenMode {
        write: true,
        exclusive: true,
        ..OpenMode::default()
    };
    let (_, created) = h.core.create(folder, "tmp1234", exclusive).await.unwrap();
    assert_eq!(
        list_names(&h, DEEP_FOLDER).await,
        [".", "..", "f0.txt", "f1.txt", "tmp1234"]
    );
    h.core.release(created.fh).await;
}

#[tokio::test]
async fn this_mounts_own_changes_show_up_inside_a_walk() {
    let h = Harness::new().await;
    seed_tree(&h).await;
    start_walk(&h).await;
    let folder = h.ino(DEEP_FOLDER).await;
    h.core.unlink(folder, "f1.txt").await.unwrap();
    assert_eq!(list_names(&h, DEEP_FOLDER).await, [".", "..", "f0.txt"]);
}

#[tokio::test]
async fn a_walk_longer_than_the_freshness_window_reads_the_subtree_again() {
    let h = Harness::with_config(|config| {
        config.metadata_freshness = std::time::Duration::from_millis(200);
    })
    .await;
    seed_tree(&h).await;
    start_walk(&h).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let before = h.counts();
    list_names(&h, DEEP_FOLDER).await;
    let used = h.counts().since(&before);
    assert_eq!(
        (used[RequestKind::ReadBatch], used[RequestKind::List]),
        (1, 0),
        "{used:?}"
    );
}

#[tokio::test]
async fn a_change_inside_a_walk_relists_only_the_changed_folders() {
    let h = Harness::new().await;
    seed_tree(&h).await;
    start_walk(&h).await;
    let folder = h.ino(DEEP_FOLDER).await;
    h.core.unlink(folder, "f1.txt").await.unwrap();

    let before = h.counts();
    let sibling = list_names(&h, "/tree/d0/d0/d1").await;
    assert_eq!(sibling, [".", "..", "f0.txt", "f1.txt"]);
    let used = h.counts().since(&before);
    assert_eq!(
        (used[RequestKind::ReadBatch], used[RequestKind::List]),
        (0, 0),
        "{used:?}"
    );

    let changed = list_names(&h, DEEP_FOLDER).await;
    assert_eq!(changed, [".", "..", "f0.txt"]);
    let used = h.counts().since(&before);
    assert_eq!(
        (used[RequestKind::ReadBatch], used[RequestKind::List]),
        (0, 1),
        "{used:?}"
    );
}

#[tokio::test]
async fn a_flush_inside_a_walk_shows_in_the_next_listing() {
    let h = Harness::new().await;
    seed_tree(&h).await;
    start_walk(&h).await;
    let folder = h.ino(DEEP_FOLDER).await;
    let existing = h.ino(&format!("{DEEP_FOLDER}/f0.txt")).await;
    let truncate = OpenMode {
        write: true,
        truncate: true,
        ..OpenMode::default()
    };
    let rewrite = h.core.open(existing, truncate).await.unwrap();
    h.core.write(rewrite.fh, 0, "six!!!".into()).await.unwrap();
    h.core.flush(rewrite.fh).await.unwrap();
    h.core.release(rewrite.fh).await;
    let write_only = OpenMode {
        write: true,
        ..OpenMode::default()
    };
    let (_, created) = h.core.create(folder, "new.txt", write_only).await.unwrap();
    h.core.write(created.fh, 0, "abc".into()).await.unwrap();
    h.core.flush(created.fh).await.unwrap();
    h.core.release(created.fh).await;

    let fh = h.core.opendir(folder).await.unwrap();
    let listed = h.core.readdir(fh, 0).unwrap();
    let size_of = |name: &str| listed.iter().find(|i| i.name == name).unwrap().attr.size;
    assert_eq!((size_of("f0.txt"), size_of("new.txt")), (6, 3));
    assert_eq!(h.counts()[RequestKind::ReadBatch], 1);
}

#[tokio::test]
async fn a_subtree_over_the_page_cap_is_abandoned_and_not_retried_during_the_backoff() {
    let h = Harness::with_config(|config| config.subtree_max_pages = 2).await;
    // The server pages a subtree read at 1000 entries: 2100 files take three pages.
    for chunk in (0..2100).collect::<Vec<_>>().chunks(700) {
        let items = chunk
            .iter()
            .map(|n| WriteBatchItem {
                path: p(&format!("/big/a/b/f{n:04}.txt")),
                content: "x".into(),
                media_type: None,
                external_key: None,
                metadata: None,
                if_version: None,
            })
            .collect();
        h.api().write_batch(items).await.unwrap();
    }
    for _ in 0..2 {
        for folder in ["/big", "/big/a"] {
            let fh = h.core.opendir(h.ino(folder).await).await.unwrap();
            h.core.releasedir(fh);
        }
        let names = list_names(&h, "/big/a/b").await;
        assert_eq!(names.len(), 2100 + 2, "listing still correct");
    }
    assert_eq!(
        h.counts()[RequestKind::ReadBatch],
        2,
        "two pages, then abandoned, then no retry"
    );
}
