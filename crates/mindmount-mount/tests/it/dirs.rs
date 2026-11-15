use crate::common;

use std::time::Duration;

use common::{Harness, p, write_mode};
use mindmount_mount::Lookup;
use mindmount_mount::attr::{Fh, Kind, ROOT_INO, STATUS_DIR_INO};
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;

#[tokio::test]
async fn lists_every_entry_in_name_order_across_pages_and_fills_their_records() {
    let h = Harness::new().await;
    let files = (0..2500)
        .map(|i| (p(&format!("/big/f{i:05}.txt")), "x".to_owned()))
        .collect();
    h.put_many(files).await;
    let big = h.ino("/big").await;
    let before = h.counts();
    let listed = h.names_in(big).await;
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
    h.put("/.mindmount/real.txt", "x").await;
    h.server.link("/l", "/docs", false).await;
    let fh = h.core.opendir(ROOT_INO).await.unwrap();
    let items = h.core.readdir(fh, 0).unwrap();
    let kinds: Vec<(&str, Kind)> = items
        .iter()
        .map(|i| (i.name.as_str(), i.attr.kind))
        .collect();
    assert!(kinds.contains(&("l", Kind::Symlink)));
    assert!(kinds.contains(&("docs", Kind::Dir)));
    assert!(!items.iter().any(|i| i.name == ".mindmount"));
}

#[tokio::test]
async fn the_status_folder_lists_its_files() {
    let h = Harness::new().await;
    assert_eq!(
        h.names_in(STATUS_DIR_INO).await,
        [".", "..", "errors", "status"]
    );
}

#[tokio::test]
async fn each_opendir_re_lists_so_new_names_appear_at_once() {
    let h = Harness::new().await;
    h.put("/d/a", "x").await;
    let d = h.ino("/d").await;
    assert_eq!(h.names_in(d).await.len(), 3);
    h.put("/d/b", "x").await;
    assert_eq!(h.names_in(d).await.len(), 4);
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
    h.settle().await;
    assert_eq!(h.server_bytes("/d/f.txt").await, b"three");
}

#[tokio::test]
async fn local_names_sort_in_among_server_names() {
    let h = Harness::new().await;
    h.put("/d/a", "x").await;
    h.put("/d/c", "x").await;
    let d = h.ino("/d").await;
    h.core.create(d, "b", write_mode()).await.unwrap(); // not flushed: only in this mount
    assert_eq!(h.names_in(d).await, [".", "..", "a", "b", "c"]);
}

/// B-28: as in `lookup`, a local entry wins over a server entry of another kind at its name,
/// so the kernel never sees its number come back with another type.
#[tokio::test]
async fn a_local_entry_wins_over_a_server_name_of_another_kind() {
    let h = Harness::new().await;
    h.put("/d/other", "x").await;
    let d = h.ino("/d").await;
    h.core.mkdir(d, "a").await.unwrap(); // a folder only this mount has
    h.put("/d/a", "xyz").await; // another client saves a file under the same name
    let fh = h.core.opendir(d).await.unwrap();
    let items = h.core.readdir(fh, 0).unwrap();
    h.core.releasedir(fh);
    let listed_a: Vec<(Kind, u64)> = items
        .iter()
        .filter(|item| item.name == "a")
        .map(|item| (item.attr.kind, item.attr.size))
        .collect();
    assert_eq!(
        listed_a,
        [(Kind::Dir, 0)],
        "one entry: the local folder, not the server's record"
    );
}

#[tokio::test]
async fn a_local_folder_lists_only_local_children_without_asking_the_server() {
    let h = Harness::new().await;
    let folder = h.core.mkdir(ROOT_INO, "new").await.unwrap().attr.ino;
    h.core.create(folder, "file", write_mode()).await.unwrap();
    h.core.mkdir(folder, "sub").await.unwrap();
    let before = h.counts();
    let fh = h.core.opendir(folder).await.unwrap();
    let items = h.core.readdir(fh, 0).unwrap();
    h.core.releasedir(fh);
    let seen: Vec<(&str, Kind)> = items
        .iter()
        .map(|item| (item.name.as_str(), item.attr.kind))
        .collect();
    assert_eq!(
        seen,
        [
            (".", Kind::Dir),
            ("..", Kind::Dir),
            ("file", Kind::File),
            ("sub", Kind::Dir)
        ]
    );
    assert_eq!(h.counts().since(&before).total(), 0);
}

#[tokio::test]
async fn readdir_each_stops_when_the_reply_is_full() {
    let h = Harness::new().await;
    for name in ["a", "b", "c"] {
        h.put(&format!("/d/{name}"), "x").await;
    }
    let fh = h.core.opendir(h.ino("/d").await).await.unwrap();
    let mut seen = Vec::new();
    h.core
        .readdir_each(fh, 1, |item| {
            seen.push(item.name.clone());
            seen.len() == 2
        })
        .unwrap();
    assert_eq!(seen, ["..", "a"]);
    assert_eq!(
        h.core.readdir_each(Fh(fh.0 + 1), 0, |_| false).unwrap_err(),
        Errno::EBADF
    );
}

#[tokio::test]
async fn opendir_on_a_file_is_not_a_directory() {
    let h = Harness::new().await;
    h.put("/f", "x").await;
    let file = h.ino("/f").await;
    let before = h.counts();
    assert_eq!(h.core.opendir(file).await.unwrap_err(), Errno::ENOTDIR);
    assert_eq!(h.counts().since(&before).total(), 0);
}

const NEW_FOLDER_NOTE: Duration = Duration::from_millis(200);

#[tokio::test]
async fn a_local_folder_lists_another_mounts_files_after_a_lookup_inside() {
    let h = Harness::with_config(|c| c.negative_ttl = NEW_FOLDER_NOTE).await;
    let other = h.second_mount();
    let d_on_a = h.core.mkdir(ROOT_INO, "d").await.unwrap().attr.ino;
    other.core.mkdir(ROOT_INO, "d").await.unwrap();
    other.write_file("/d/f", b"x").await.unwrap();
    other.settle().await;

    // Another machine's file shows once the new folder's note has run out.
    tokio::time::sleep(NEW_FOLDER_NOTE + Duration::from_millis(50)).await;
    assert!(matches!(
        h.core.lookup(d_on_a, "f").await.unwrap(),
        Lookup::Found(_)
    ));

    assert_eq!(h.names_in(d_on_a).await, [".", "..", "f"]);
    assert_eq!(h.core.rmdir(ROOT_INO, "d").await, Err(Errno::ENOTEMPTY));
}

#[tokio::test]
async fn nested_local_folders_list_and_refuse_rmdir_after_a_lookup_inside() {
    let h = Harness::with_config(|c| c.negative_ttl = NEW_FOLDER_NOTE).await;
    let other = h.second_mount();
    let d_on_a = h.core.mkdir(ROOT_INO, "d").await.unwrap().attr.ino;
    let e_on_a = h.core.mkdir(d_on_a, "e").await.unwrap().attr.ino;
    let d_on_b = other.core.mkdir(ROOT_INO, "d").await.unwrap().attr.ino;
    other.core.mkdir(d_on_b, "e").await.unwrap();
    other.write_file("/d/e/f", b"x").await.unwrap();
    other.settle().await;

    // Another machine's file shows once the new folder's note has run out.
    tokio::time::sleep(NEW_FOLDER_NOTE + Duration::from_millis(50)).await;
    assert!(matches!(
        h.core.lookup(e_on_a, "f").await.unwrap(),
        Lookup::Found(_)
    ));

    assert!(h.names_in(d_on_a).await.contains(&"e".to_owned()));
    assert_eq!(h.names_in(e_on_a).await, [".", "..", "f"]);
    assert_eq!(h.core.rmdir(ROOT_INO, "d").await, Err(Errno::ENOTEMPTY));
}
