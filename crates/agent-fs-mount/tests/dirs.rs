mod common;

use agent_fs_mount::attr::{Kind, ROOT_INO, STATUS_DIR_INO};
use agent_fs_mount::remote::RequestKind;
use agent_fs_proto::api::WriteBatchItem;
use common::{Harness, p};

async fn names(h: &Harness, ino: u64) -> Vec<String> {
    let fh = h.core.opendir(ino).await.unwrap();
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
async fn lists_every_entry_in_name_order_across_pages() {
    let h = Harness::new().await;
    let items: Vec<WriteBatchItem> = (0..2500)
        .map(|i| WriteBatchItem {
            path: p(&format!("/big/f{i:05}.txt")),
            content: "x".into(),
            media_type: None,
            external_key: None,
            metadata: None,
            if_version: None,
        })
        .collect();
    for chunk in items.chunks(1000) {
        h.api().write_batch(chunk.to_vec()).await.unwrap();
    }
    let big = h.ino("/big").await;
    let before = h.counts();
    let listed = names(&h, big).await;
    assert_eq!(listed.len(), 2502, "2,500 files plus . and ..");
    assert_eq!(&listed[..3], [".", "..", "f00000.txt"]);
    assert_eq!(
        h.counts().since(&before)[RequestKind::List],
        3,
        "one list call per 1,000 entries"
    );

    // READDIRPLUS: the listing filled the records, so lookups of children are free.
    let before = h.counts();
    h.core.lookup(big, "f01234.txt").await.unwrap();
    assert_eq!(h.counts().since(&before).total(), 0);
}

#[tokio::test]
async fn readdir_resumes_from_an_offset() {
    let h = Harness::new().await;
    for name in ["a", "b", "c"] {
        h.put(&format!("/d/{name}"), "x").await;
    }
    let fh = h.core.opendir(h.ino("/d").await).await.unwrap();
    let all = h.core.readdir(fh, 0).unwrap();
    let rest = h.core.readdir(fh, all[2].offset).unwrap();
    assert_eq!(
        rest.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
        ["b", "c"]
    );
}

#[tokio::test]
async fn links_are_symlinks_and_the_status_folder_is_hidden() {
    let h = Harness::new().await;
    h.put("/docs/a.md", "x").await;
    h.put("/.agent-fs/real.txt", "x").await;
    h.server.link("/l", "/docs").await;
    let fh = h.core.opendir(ROOT_INO).await.unwrap();
    let items = h.core.readdir(fh, 0).unwrap();
    let kinds: Vec<(&str, Kind)> = items
        .iter()
        .map(|i| (i.name.as_str(), i.attr.kind))
        .collect();
    assert!(kinds.contains(&("l", Kind::Symlink)));
    assert!(kinds.contains(&("docs", Kind::Dir)));
    assert!(!items.iter().any(|i| i.name == ".agent-fs"));
}

#[tokio::test]
async fn the_status_folder_lists_its_files() {
    let h = Harness::new().await;
    assert_eq!(
        names(&h, STATUS_DIR_INO).await,
        [".", "..", "errors", "status"]
    );
}

#[tokio::test]
async fn each_opendir_re_lists_so_new_names_appear_at_once() {
    let h = Harness::new().await;
    h.put("/d/a", "x").await;
    let d = h.ino("/d").await;
    assert_eq!(names(&h, d).await.len(), 3);
    h.put("/d/b", "x").await;
    assert_eq!(names(&h, d).await.len(), 4);
}

#[tokio::test]
async fn a_listing_answered_before_this_mounts_save_never_rolls_the_file_back() {
    let h = Harness::new().await;
    h.put("/d/f.txt", "one").await;
    assert_eq!(h.read_file("/d/f.txt").await.unwrap(), b"one");
    let d = h.ino("/d").await;
    let hold = h.core.hold_answers(RequestKind::List);
    let listing = tokio::spawn({
        let core = h.core.clone();
        async move { core.opendir(d).await }
    });
    hold.entered().await; // the answer, naming the old version, is on its way
    h.write_file("/d/f.txt", b"two").await.unwrap();
    hold.release();
    h.core.releasedir(listing.await.unwrap().unwrap());
    assert_eq!(h.read_file("/d/f.txt").await.unwrap(), b"two");
    h.write_file("/d/f.txt", b"three").await.unwrap();
    assert_eq!(h.server_bytes("/d/f.txt").await, b"three");
}
