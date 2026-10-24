mod common;

use std::future::Future;
use std::pin::Pin;

use agent_fs_mount::OpenMode;
use agent_fs_mount::attr::{Ino, Kind};
use agent_fs_proto::api::WriteBatchItem;
use common::{Harness, p};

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
    assert!(used.read_batch >= 1, "{used:?}");
    assert!(
        used.list <= 3,
        "only the opendirs before the walk was recognised: {used:?}"
    );
    assert_eq!(
        used.get, 0,
        "file content came inline with the subtree read: {used:?}"
    );
    assert!(used.total() <= 10, "{used:?}");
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
    assert_eq!(h.counts().read_batch, 0);
}

const DEEP_FOLDER: &str = "/tree/d0/d0/d0";

/// Three nested `opendir`s: enough for the mount to recognise a walk and read the subtree.
async fn start_walk(h: &Harness) {
    for folder in ["/tree", "/tree/d0", "/tree/d0/d0"] {
        let fh = h.core.opendir(h.ino(folder).await).await.unwrap();
        h.core.releasedir(fh);
    }
    assert_eq!(h.counts().read_batch, 1);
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
    assert_eq!((used.read_batch, used.list), (1, 0), "{used:?}");
}
