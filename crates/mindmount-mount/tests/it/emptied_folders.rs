//! Spec "Folders": a folder this mount empties itself (unlink, rename) stays, as a folder
//! that exists only in this mount; one emptied by another client vanishes.

use crate::common;

use common::{Harness, PAST_DEFAULT_FRESHNESS, PAST_FRESHNESS, p};
use mindmount_mount::Lookup;
use mindmount_mount::attr::{Ino, Kind, ROOT_INO};
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;

fn is_folder(found: Lookup) -> bool {
    matches!(found, Lookup::Found(entry) if entry.attr.kind == Kind::Dir)
}

fn is_missing(found: Lookup) -> bool {
    matches!(found, Lookup::NotFound { .. })
}

/// `/d/f` on the server, looked up by the mount, then unlinked by it (the queued delete
/// applied).
async fn emptied_by_unlink(h: &Harness) -> Ino {
    h.put("/d/f", "x").await;
    let d = h.ino("/d").await;
    h.ino("/d/f").await;
    h.core.unlink(d, "f").await.unwrap();
    h.settle().await;
    d
}

#[tokio::test]
async fn a_folder_whose_last_file_this_mount_unlinks_is_still_a_folder() {
    let h = Harness::new().await;
    let d = emptied_by_unlink(&h).await;
    let attr = h.core.getattr(d).await.unwrap().attr;
    assert_eq!((attr.ino, attr.kind), (d, Kind::Dir));
    assert!(is_folder(h.core.lookup(ROOT_INO, "d").await.unwrap()));
    assert_eq!(h.names_in(d).await, [".", ".."]);
}

#[tokio::test]
async fn listing_the_parent_shows_a_folder_this_mount_emptied() {
    let h = Harness::new().await;
    h.put("/keep.txt", "x").await;
    emptied_by_unlink(&h).await;
    assert_eq!(h.names_in(ROOT_INO).await, [".", "..", "d", "keep.txt"]);
    assert!(is_folder(h.core.lookup(ROOT_INO, "d").await.unwrap()));
}

#[tokio::test]
async fn a_file_created_in_an_emptied_folder_makes_it_a_server_folder_again() {
    let h = Harness::new().await;
    let d = emptied_by_unlink(&h).await;
    assert!(is_folder(h.core.lookup(ROOT_INO, "d").await.unwrap()));
    h.write_file("/d/g", b"new").await.unwrap();
    h.settle().await;
    assert_eq!(h.server_bytes("/d/g").await, b"new");
    // Listed from the server again: a file added elsewhere shows up.
    h.put("/d/h", "x").await;
    assert_eq!(h.names_in(d).await, [".", "..", "g", "h"]);
}

#[tokio::test]
async fn rmdir_removes_a_folder_this_mount_emptied() {
    let h = Harness::new().await;
    emptied_by_unlink(&h).await;
    let before = h.counts();
    h.core.rmdir(ROOT_INO, "d").await.unwrap();
    let rmdir = h.counts().since(&before);
    assert_eq!(
        (rmdir.total(), rmdir[RequestKind::Stat]),
        (1, 1),
        "one stat"
    );
    assert!(is_missing(h.core.lookup(ROOT_INO, "d").await.unwrap()));

    // The same after the kernel looked it up again (it is a mount-local folder by then).
    // `/d` comes back through the API: the root's listing from the misses above must end first.
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    emptied_by_unlink(&h).await;
    assert!(is_folder(h.core.lookup(ROOT_INO, "d").await.unwrap()));
    let before = h.counts();
    h.core.rmdir(ROOT_INO, "d").await.unwrap();
    assert_eq!(h.counts().since(&before).total(), 0, "a local folder");
    assert!(is_missing(h.core.lookup(ROOT_INO, "d").await.unwrap()));
}

#[tokio::test]
async fn unlinking_the_only_file_deep_down_keeps_every_folder_above_it() {
    let h = Harness::new().await;
    h.put("/a/b/c/f", "x").await;
    let c = h.ino("/a/b/c").await;
    h.ino("/a/b/c/f").await;
    h.core.unlink(c, "f").await.unwrap();
    assert_eq!(h.names_at("/a").await, [".", "..", "b"]);
    assert_eq!(h.names_at("/a/b").await, [".", "..", "c"]);
    assert_eq!(h.names_at("/a/b/c").await, [".", ".."]);
    assert_eq!(h.ino("/a/b/c").await, c);
}

#[tokio::test]
async fn renaming_the_only_entry_out_of_a_folder_keeps_the_folder() {
    let h = Harness::new().await;
    h.put("/src/f", "x").await;
    let src = h.ino("/src").await;
    h.ino("/src/f").await;
    h.core.rename(src, "f", ROOT_INO, "f", false).await.unwrap();
    assert!(is_folder(h.core.lookup(ROOT_INO, "src").await.unwrap()));
    assert_eq!(h.names_in(src).await, [".", ".."]);
    assert_eq!(h.server_bytes("/f").await, b"x");
}

#[tokio::test]
async fn a_folder_emptied_by_another_client_vanishes() {
    let h = Harness::with_short_freshness().await;
    h.put("/d/f", "x").await;
    h.ino("/d/f").await;
    h.api().delete(&p("/d/f")).await.unwrap();
    // The other client's delete is invisible until the record expires.
    tokio::time::sleep(PAST_FRESHNESS).await;
    assert!(is_missing(h.core.lookup(ROOT_INO, "d").await.unwrap()));
}

#[tokio::test]
async fn a_folder_refilled_elsewhere_is_listed_from_the_server_and_can_vanish_again() {
    let h = Harness::with_short_freshness().await;
    let d = emptied_by_unlink(&h).await;
    h.put("/d/g", "x").await;
    assert!(is_folder(h.core.lookup(ROOT_INO, "d").await.unwrap()));
    assert_eq!(h.names_in(d).await, [".", "..", "g"]);
    h.api().delete(&p("/d/g")).await.unwrap();
    tokio::time::sleep(PAST_FRESHNESS).await;
    assert!(is_missing(h.core.lookup(ROOT_INO, "d").await.unwrap()));
}

#[tokio::test]
async fn mkdir_of_a_folder_this_mount_emptied_is_eexist() {
    let h = Harness::new().await;
    emptied_by_unlink(&h).await;
    assert_eq!(h.core.mkdir(ROOT_INO, "d").await, Err(Errno::EEXIST));
}

#[tokio::test]
async fn unlinking_a_folder_this_mount_emptied_is_eisdir() {
    let h = Harness::new().await;
    emptied_by_unlink(&h).await;
    assert_eq!(h.core.unlink(ROOT_INO, "d").await, Err(Errno::EISDIR));
}

#[tokio::test]
async fn a_file_cannot_replace_a_folder_this_mount_emptied() {
    let h = Harness::new().await;
    h.put("/other", "x").await;
    h.ino("/other").await;
    emptied_by_unlink(&h).await;
    assert_eq!(
        h.core.rename(ROOT_INO, "other", ROOT_INO, "d", false).await,
        Err(Errno::EISDIR)
    );
}

#[tokio::test]
async fn keeping_an_emptied_folder_costs_no_extra_request() {
    let h = Harness::new().await;
    h.put("/d/f", "x").await;
    let d = h.ino("/d").await;
    h.ino("/d/f").await;
    let before = h.counts();
    h.core.unlink(d, "f").await.unwrap();
    h.settle().await;
    let unlink = h.counts().since(&before);
    assert_eq!(
        (unlink.total(), unlink[RequestKind::Batch]),
        (1, 1),
        "the delete only"
    );
    // Not a second miss in the root within a window, which would list it: this counts the stat.
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    let before = h.counts();
    h.core.lookup(ROOT_INO, "d").await.unwrap();
    let lookup = h.counts().since(&before);
    assert_eq!(
        (lookup.total(), lookup[RequestKind::Stat]),
        (1, 1),
        "one stat"
    );
    let before = h.counts();
    h.core.lookup(ROOT_INO, "d").await.unwrap();
    assert_eq!(h.counts().since(&before).total(), 0, "a local folder now");
}

#[tokio::test]
async fn an_emptied_folder_keeps_its_parent_non_empty_and_moves_with_it() {
    let h = Harness::new().await;
    h.put("/a/b/f", "x").await;
    let b = h.ino("/a/b").await;
    h.ino("/a/b/f").await;
    h.core.unlink(b, "f").await.unwrap();
    h.settle().await;
    assert_eq!(h.core.rmdir(ROOT_INO, "a").await, Err(Errno::ENOTEMPTY));
    let before = h.counts();
    h.core
        .rename(ROOT_INO, "a", ROOT_INO, "z", false)
        .await
        .unwrap();
    let rename = h.counts().since(&before);
    assert_eq!(
        (
            rename.total(),
            rename[RequestKind::Stat],
            rename[RequestKind::Move]
        ),
        (2, 2, 0),
        "a stat of each name; nothing on the server to move"
    );
    assert_eq!(h.names_at("/z").await, [".", "..", "b"]);
    assert_eq!(h.ino("/z/b").await, b);
    assert!(is_missing(h.core.lookup(ROOT_INO, "a").await.unwrap()));
}

#[tokio::test]
async fn a_folder_listed_with_other_entries_vanishes_once_another_client_empties_it() {
    let h = Harness::with_short_freshness().await;
    h.put("/d/f", "x").await;
    h.put("/d/g", "x").await;
    let d = h.ino("/d").await;
    h.ino("/d/f").await;
    h.core.unlink(d, "f").await.unwrap();
    assert_eq!(h.names_in(d).await, [".", "..", "g"]);
    h.api().delete(&p("/d/g")).await.unwrap();
    tokio::time::sleep(PAST_FRESHNESS).await;
    assert_eq!(h.names_in(ROOT_INO).await, [".", ".."]);
    assert!(is_missing(h.core.lookup(ROOT_INO, "d").await.unwrap()));
}

#[tokio::test]
async fn a_kept_folder_another_client_writes_in_is_listed_from_the_server_again() {
    let h = Harness::with_short_freshness().await;
    let d = emptied_by_unlink(&h).await;
    assert!(is_folder(h.core.lookup(ROOT_INO, "d").await.unwrap()));
    h.put("/d/x", "x").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    assert_eq!(h.names_in(ROOT_INO).await, [".", "..", "d"]);
    assert_eq!(h.names_in(d).await, [".", "..", "x"]);
}

#[tokio::test]
async fn a_listing_answered_before_this_mount_emptied_the_folder_keeps_the_note() {
    let h = Harness::new().await;
    h.put("/d/f", "x").await;
    let d = h.ino("/d").await;
    h.ino("/d/f").await;
    let hold = h.core.hold_answers(RequestKind::List);
    let listing = tokio::spawn({
        let core = h.core.clone();
        async move { core.opendir(ROOT_INO).await }
    });
    hold.entered().await; // the answer, still naming `d` with its file, is on its way
    h.core.unlink(d, "f").await.unwrap();
    hold.release();
    h.core.releasedir(listing.await.unwrap().unwrap());
    assert!(is_folder(h.core.lookup(ROOT_INO, "d").await.unwrap()));
}

#[tokio::test]
async fn a_listing_that_shows_a_folder_on_the_server_drops_the_notes_above_it_too() {
    let h = Harness::with_short_freshness().await;
    h.put("/a/b/f", "x").await;
    h.put("/a/b/g", "x").await;
    let b = h.ino("/a/b").await;
    h.ino("/a/b/f").await;
    h.core.unlink(b, "f").await.unwrap();
    assert_eq!(h.names_in(b).await, [".", "..", "g"]);
    h.api().delete(&p("/a/b/g")).await.unwrap();
    tokio::time::sleep(PAST_FRESHNESS).await;
    assert_eq!(h.names_in(ROOT_INO).await, [".", ".."]);
    assert!(is_missing(h.core.lookup(ROOT_INO, "a").await.unwrap()));
}

/// A listing asked for while the batch deleting `f` was in flight, answered before the
/// server applied it, does not show `f` once the delete's result is applied.
#[tokio::test]
async fn a_listing_answered_while_a_delete_lands_leaves_the_file_out() {
    let h = Harness::with_short_freshness().await;
    h.put("/d/f", "x").await;
    let d = h.ino("/d").await;
    h.ino("/d/f").await;
    h.core.unlink(d, "f").await.unwrap();
    h.put("/d/g", "x").await;
    assert!(is_folder(h.core.lookup(ROOT_INO, "d").await.unwrap()));
    assert_eq!(h.names_in(d).await, [".", "..", "g"]);
}
