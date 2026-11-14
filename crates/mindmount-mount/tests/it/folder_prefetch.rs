//! Spec "Folder prefetch": the second lookup miss in a folder within one window lists the
//! folder once, and that listing answers for the folder until one window after it was sent.

use crate::common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::proxy::Mode;
use common::{Harness, PAST_DEFAULT_FRESHNESS, p, wait_until, write_mode};
use mindmount_mount::Lookup;
use mindmount_mount::attr::{Ino, Kind, ROOT_INO};
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::{Hold, RequestKind};
use tokio::task::JoinHandle;

/// The default `metadata_freshness`: how long a listing answers.
const WINDOW: Duration = Duration::from_secs(1);
/// How long a test waits for the listing it expects before it fails.
const LISTING_LIMIT: Duration = Duration::from_secs(5);
/// A window that outlasts a save by another mount, even on a slow box.
const LONG_WINDOW: Duration = Duration::from_secs(2);
/// Room for a loaded box past the end of a window.
const MARGIN: Duration = Duration::from_millis(200);
/// One more than a listing page (`remote::LIST_PAGE_SIZE`).
const MORE_THAN_A_PAGE: usize = 1_100;
/// An HTTP error answer: the server was reached and refused the listing.
const SERVER_ERROR: u16 = 503;
/// The server refuses the caller: not a sign the folder is missing.
const FORBIDDEN: u16 = 403;
/// Lookups that wait on one listing.
const WAITERS: usize = 5;

fn is_found(answer: &Lookup) -> bool {
    matches!(answer, Lookup::Found(_))
}

fn is_missing(answer: &Lookup) -> bool {
    matches!(answer, Lookup::NotFound { .. })
}

fn file_name(i: usize) -> String {
    format!("f{i:04}")
}

/// `/d` on the server with `count` files `f0000`, `f0001`, ..., and its inode.
async fn folder_with_files(h: &Harness, count: usize) -> Ino {
    let files = (0..count)
        .map(|i| (p(&format!("/d/{}", file_name(i))), "x".to_owned()))
        .collect();
    h.put_many(files).await;
    h.ino("/d").await
}

async fn lookup(h: &Harness, parent: Ino, name: &str) -> Lookup {
    h.core.lookup(parent, name).await.unwrap()
}

/// Two misses in `d`: the first stats, the second lists the folder.
async fn prefetch(h: &Harness, d: Ino) {
    assert!(is_missing(&lookup(h, d, "absent-1").await));
    assert!(is_missing(&lookup(h, d, "absent-2").await));
}

/// The first miss in `d` stats; the second starts the listing in its own task, and returns
/// once the listing's answer is held (the request was sent).
async fn prefetch_held_at(h: &Harness, d: Ino) -> (Arc<Hold>, JoinHandle<Lookup>) {
    assert!(is_missing(&lookup(h, d, "absent-1").await));
    let hold = h.core.hold_answers(RequestKind::List);
    let second = tokio::spawn({
        let core = h.core.clone();
        async move { core.lookup(d, "absent-2").await.unwrap() }
    });
    tokio::time::timeout(LISTING_LIMIT, hold.entered())
        .await
        .expect("the second miss lists the folder");
    (hold, second)
}

/// create, write, close (flush, release) without a lookup: a lookup in the folder would
/// wait for the listing the test holds.
async fn create_and_close(h: &Harness, d: Ino, name: &str) {
    let (_, opened) = h.core.create(d, name, write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, bytes::Bytes::from_static(b"new"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn the_second_miss_in_a_folder_lists_it_once() {
    let h = Harness::new().await;
    let d = folder_with_files(&h, 50).await;
    let before = h.counts();
    for i in 0..10 {
        let present = lookup(&h, d, &file_name(i * 5)).await;
        assert!(is_found(&present), "{} is on the server", file_name(i * 5));
        let absent = lookup(&h, d, &format!("missing-{i}")).await;
        assert!(is_missing(&absent), "missing-{i} is not");
    }
    let sent = h.counts().since(&before);
    assert_eq!(
        (sent[RequestKind::Stat], sent[RequestKind::List]),
        (1, 1),
        "the first miss stats, the second lists, the listing answers the rest"
    );
}

#[tokio::test]
async fn a_name_not_in_the_listing_is_cached_for_the_time_left() {
    let h = Harness::new().await;
    let d = folder_with_files(&h, 3).await;
    prefetch(&h, d).await;
    // The listing was sent before the prefetch returned: at least this much of its window
    // is gone once the next lookup returns.
    let listed_by = Instant::now();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let Lookup::NotFound { cache_for } = lookup(&h, d, "absent-3").await else {
        panic!("absent-3 is not on the server");
    };
    let gone = listed_by.elapsed();
    assert!(!cache_for.is_zero());
    assert!(
        cache_for <= WINDOW.saturating_sub(gone),
        "cached for {cache_for:?}, longer than the listing's time left"
    );
}

#[tokio::test]
async fn a_folder_larger_than_a_page_answers_only_inside_the_page() {
    let h = Harness::new().await;
    let d = folder_with_files(&h, MORE_THAN_A_PAGE).await;
    let before = h.counts();
    prefetch(&h, d).await;
    let inside = h.counts();
    let before_the_last_listed = format!("{}x", file_name(500));
    assert!(is_missing(&lookup(&h, d, &before_the_last_listed).await));
    assert_eq!(
        h.counts().since(&inside)[RequestKind::Stat],
        0,
        "inside the page"
    );

    let outside = h.counts();
    for after_the_last_listed in [
        format!("{}x", file_name(1_050)),
        format!("{}x", file_name(1_060)),
    ] {
        assert!(is_missing(&lookup(&h, d, &after_the_last_listed).await));
    }
    assert!(is_found(&lookup(&h, d, &file_name(1_070)).await));
    assert_eq!(
        h.counts().since(&outside)[RequestKind::Stat],
        3,
        "past the page: stats"
    );
    assert_eq!(
        h.counts().since(&before)[RequestKind::List],
        1,
        "a miss past the page never lists the same page again"
    );
}

#[tokio::test]
async fn a_failed_listing_never_answers_not_found() {
    let h = Harness::new().await;
    let d = folder_with_files(&h, 3).await;
    let lose = h.core.answer_status(RequestKind::List, SERVER_ERROR);
    let before = h.counts();
    for i in 0..3 {
        assert!(is_found(&lookup(&h, d, &file_name(i)).await));
        assert!(is_missing(&lookup(&h, d, &format!("missing-{i}")).await));
    }
    let failing = h.counts().since(&before);
    assert_eq!(
        (failing[RequestKind::Stat], failing[RequestKind::List]),
        (6, 3),
        "every lookup stats, and each failure starts the count again"
    );

    lose.release();
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    let after = h.counts();
    prefetch(&h, d).await;
    let listed = h.counts().since(&after);
    assert_eq!(
        (listed[RequestKind::Stat], listed[RequestKind::List]),
        (1, 1),
        "misses count from zero"
    );
}

#[tokio::test]
async fn a_listing_that_gets_no_answer_fails_the_lookup_without_a_stat() {
    let h = Harness::new().await;
    let d = folder_with_files(&h, 3).await;
    assert!(is_missing(&lookup(&h, d, "absent-1").await));
    let lose = h.core.lose_answers(RequestKind::List);
    let before = h.counts();
    let failed = h.core.lookup(d, "absent-2").await;
    assert_eq!(
        failed.err(),
        Some(Errno::ETIMEDOUT),
        "the error a stat gets"
    );
    let sent = h.counts().since(&before);
    assert_eq!(
        (sent[RequestKind::List], sent[RequestKind::Stat]),
        (1, 0),
        "no stat waits for a timeout again"
    );

    lose.release();
    let after = h.counts();
    assert!(is_missing(&lookup(&h, d, "absent-3").await));
    assert_eq!(
        h.counts().since(&after)[RequestKind::Stat],
        1,
        "misses count from zero"
    );
}

#[tokio::test]
async fn waiters_on_a_listing_that_gets_no_answer_fail_without_a_stat() {
    let (h, proxy) = Harness::behind_proxy().await;
    let d = folder_with_files(&h, 3).await;
    assert!(is_missing(&lookup(&h, d, "absent-1").await));
    proxy.set(Mode::Hang);
    let before = h.counts();
    let lister = tokio::spawn({
        let core = h.core.clone();
        async move { core.lookup(d, "absent-2").await }
    });
    wait_until("the second miss lists the folder", || {
        h.counts().since(&before)[RequestKind::List] == 1
    })
    .await;
    let waiters: Vec<JoinHandle<Result<Lookup, Errno>>> = (0..WAITERS)
        .map(|i| {
            let core = h.core.clone();
            tokio::spawn(async move { core.lookup(d, &file_name(i % 3)).await })
        })
        .collect();
    assert_eq!(lister.await.unwrap().err(), Some(Errno::ETIMEDOUT));
    for waiter in waiters {
        assert_eq!(waiter.await.unwrap().err(), Some(Errno::ETIMEDOUT));
    }
    let sent = h.counts().since(&before);
    assert_eq!(
        (sent[RequestKind::List], sent[RequestKind::Stat]),
        (1, 0),
        "the waiters share the listing's outcome"
    );
    proxy.set(Mode::Pass);
}

#[tokio::test]
async fn misses_during_the_listing_wait_for_it() {
    let h = Harness::new().await;
    let d = folder_with_files(&h, 20).await;
    let before = h.counts();
    let (hold, second) = prefetch_held_at(&h, d).await;
    let lookups: Vec<JoinHandle<(String, Lookup)>> = (0..20)
        .map(|i| {
            let core = h.core.clone();
            let name = if i % 2 == 0 {
                file_name(i)
            } else {
                format!("missing-{i}")
            };
            tokio::spawn(async move {
                let answer = core.lookup(d, &name).await.unwrap();
                (name, answer)
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let while_held = h.counts().since(&before);
    hold.release();
    assert!(is_missing(&second.await.unwrap()));
    for lookup in lookups {
        let (name, answer) = lookup.await.unwrap();
        assert_eq!(is_found(&answer), name.starts_with('f'), "{name}");
    }
    let sent = h.counts().since(&before);
    assert_eq!(
        (while_held[RequestKind::Stat], sent[RequestKind::Stat]),
        (1, 1),
        "only the first miss stats"
    );
    assert_eq!(sent[RequestKind::List], 1);
}

#[tokio::test]
async fn a_file_created_here_after_the_listing_was_sent_is_found() {
    let h = Harness::new().await;
    let d = folder_with_files(&h, 3).await;
    let (hold, second) = prefetch_held_at(&h, d).await;
    create_and_close(&h, d, "new").await;
    hold.release();
    second.await.unwrap();
    let answer = lookup(&h, d, "new").await;
    assert!(is_found(&answer), "{answer:?}");
}

#[tokio::test]
async fn a_file_saved_and_settled_after_the_listing_was_sent_is_found() {
    let h = Harness::new().await;
    let d = folder_with_files(&h, 3).await;
    let (hold, second) = prefetch_held_at(&h, d).await;
    create_and_close(&h, d, "new").await;
    h.settle().await;
    hold.release();
    second.await.unwrap();
    let answer = lookup(&h, d, "new").await;
    assert!(is_found(&answer), "{answer:?}");
}

#[tokio::test]
async fn a_file_deleted_here_after_the_listing_was_sent_is_not_found() {
    let h = Harness::new().await;
    let d = folder_with_files(&h, 3).await;
    let (hold, second) = prefetch_held_at(&h, d).await;
    h.core.unlink(d, &file_name(1)).await.unwrap();
    hold.release();
    second.await.unwrap();
    assert!(is_missing(&lookup(&h, d, &file_name(1)).await));
    h.settle().await;
    assert!(
        is_missing(&lookup(&h, d, &file_name(1)).await),
        "not resurrected"
    );
    assert!(h.server_lacks("/d/f0001").await);
}

#[tokio::test]
async fn a_name_another_mount_creates_shows_after_the_window() {
    // A longer window than the default, so the other mount's save surely lands inside it.
    let h = Harness::with_config(|c| c.metadata_freshness = LONG_WINDOW).await;
    let other = h.second_mount();
    let d = folder_with_files(&h, 3).await;
    prefetch(&h, d).await;
    // The listing was sent before this: its window ends at most `LONG_WINDOW` from here.
    let listed_by = Instant::now();
    other.write_file("/d/late", b"x").await.unwrap();
    other.settle().await;
    assert!(
        is_missing(&lookup(&h, d, "late").await),
        "the listing answers for its window"
    );
    tokio::time::sleep(LONG_WINDOW.saturating_sub(listed_by.elapsed()) + MARGIN).await;
    assert!(is_found(&lookup(&h, d, "late").await));
}

#[tokio::test]
async fn getattr_after_a_prefetch_sends_no_stat() {
    let h = Harness::new().await;
    let d = folder_with_files(&h, 3).await;
    let before = h.counts();
    prefetch(&h, d).await;
    for i in 0..3 {
        let Lookup::Found(entry) = lookup(&h, d, &file_name(i)).await else {
            panic!("{} is on the server", file_name(i));
        };
        assert_eq!(
            h.core.getattr(entry.attr.ino).await.unwrap().attr.kind,
            Kind::File
        );
    }
    assert_eq!(
        h.counts().since(&before)[RequestKind::Stat],
        1,
        "the first miss"
    );
}

#[tokio::test]
async fn unlink_after_a_prefetch_sends_no_stat() {
    let h = Harness::new().await;
    let d = folder_with_files(&h, 3).await;
    let before = h.counts();
    prefetch(&h, d).await;
    h.core.unlink(d, &file_name(2)).await.unwrap();
    assert_eq!(
        h.counts().since(&before)[RequestKind::Stat],
        1,
        "the first miss"
    );
    h.settle().await;
    assert!(h.server_lacks("/d/f0002").await);
}

#[tokio::test]
async fn an_opendir_listing_answers_absent_names() {
    let h = Harness::new().await;
    let d = folder_with_files(&h, 3).await;
    assert_eq!(h.names_in(d).await.len(), 5);
    let before = h.counts();
    assert!(is_missing(&lookup(&h, d, "absent").await));
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 0);
}

#[tokio::test]
async fn a_kept_emptied_folder_is_still_found() {
    let h = Harness::new().await;
    h.put("/d/f", "x").await;
    let d = h.ino("/d").await;
    h.ino("/d/f").await;
    h.core.unlink(d, "f").await.unwrap();
    h.settle().await;
    assert!(h.server_lacks("/d").await);
    let before = h.counts();
    prefetch(&h, ROOT_INO).await;
    assert_eq!(
        h.counts().since(&before)[RequestKind::List],
        1,
        "the root, without d"
    );
    let Lookup::Found(entry) = lookup(&h, ROOT_INO, "d").await else {
        panic!("a folder this mount emptied stays");
    };
    assert_eq!((entry.attr.ino, entry.attr.kind), (d, Kind::Dir));
}

#[tokio::test]
async fn renaming_a_prefetched_folder_forgets_its_listing() {
    // A window longer than the rename and the new folder's save, so the old listing would
    // still be fresh when the new folder is looked in.
    let h = Harness::with_config(|c| c.metadata_freshness = LONG_WINDOW).await;
    let d = folder_with_files(&h, 3).await;
    prefetch(&h, d).await;
    h.core
        .rename(ROOT_INO, "d", ROOT_INO, "e", false)
        .await
        .unwrap();
    h.settle().await;
    h.put("/d/late", "x").await;
    let new_d = h.ino("/d").await;
    assert_ne!(new_d, d, "the renamed folder kept its inode");

    let before = h.counts();
    assert!(
        is_found(&lookup(&h, new_d, "late").await),
        "not answered from the old listing"
    );
    assert!(is_missing(&lookup(&h, new_d, "absent-3").await));
    let sent = h.counts().since(&before);
    assert_eq!(
        (sent[RequestKind::Stat], sent[RequestKind::List]),
        (1, 1),
        "misses in the new folder count from zero: the first stats, the second lists"
    );
}

#[tokio::test]
async fn a_recursive_read_snapshot_answers_absent_names() {
    let h = Harness::new().await;
    let mut files = Vec::new();
    for a in 0..2 {
        for b in 0..2 {
            files.push((p(&format!("/tree/d{a}/d{b}/f.txt")), "x".to_owned()));
        }
    }
    h.put_many(files).await;
    // Three nested opendirs: the mount recognises a walk and reads the subtree.
    for folder in ["/tree", "/tree/d0", "/tree/d0/d0"] {
        let fh = h.core.opendir(h.ino(folder).await).await.unwrap();
        h.core.releasedir(fh);
    }
    assert_eq!(
        h.counts()[RequestKind::ReadBatch],
        1,
        "the subtree was read"
    );
    let walked = h.ino("/tree/d0/d1").await;

    let before = h.counts();
    assert_eq!(h.names_in(walked).await, [".", "..", "f.txt"]);
    assert_eq!(
        h.counts().since(&before).total(),
        0,
        "the folder is listed from the snapshot"
    );
    assert!(is_missing(&lookup(&h, walked, "absent").await));
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 0);
}

/// Spec "A missing folder answers not found": `/d`, known to this mount as a server folder,
/// whose last file was deleted elsewhere: the server has nothing at or below it, and this
/// mount's record of it is stale.
async fn folder_gone_from_the_server(h: &Harness) -> Ino {
    h.put("/d/f", "x").await;
    let d = h.ino("/d").await;
    h.api().delete(&p("/d/f")).await.unwrap();
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    d
}

#[tokio::test]
async fn a_prefetch_listing_that_answers_404_answers_every_name_absent() {
    let h = Harness::new().await;
    let d = folder_gone_from_the_server(&h).await;
    let before = h.counts();
    prefetch(&h, d).await;
    // The listing was sent before the prefetch returned.
    let listed_by = Instant::now();
    let sent = h.counts().since(&before);
    assert_eq!(
        (sent[RequestKind::Stat], sent[RequestKind::List]),
        (1, 1),
        "the first miss stats; the listing's 404 answers the second"
    );

    let within = h.counts();
    assert!(is_missing(&lookup(&h, d, "absent-3").await));
    assert!(listed_by.elapsed() < WINDOW, "the box was too slow to tell");
    assert_eq!(
        h.counts().since(&within).total(),
        0,
        "every name answers not found"
    );

    tokio::time::sleep(WINDOW + MARGIN).await;
    let after = h.counts();
    assert!(is_missing(&lookup(&h, d, "absent-4").await));
    assert!(
        h.counts().since(&after).total() > 0,
        "the answer ends one window after the listing was sent"
    );
}

#[tokio::test]
async fn an_opendir_of_a_missing_folder_answers_names_absent() {
    let h = Harness::new().await;
    let d = folder_gone_from_the_server(&h).await;
    assert_eq!(h.names_in(d).await, [".", ".."]);
    let before = h.counts();
    assert!(is_missing(&lookup(&h, d, "absent").await));
    assert_eq!(h.counts().since(&before).total(), 0);
}

#[tokio::test]
async fn a_404_listing_never_hides_this_mounts_own_entries() {
    let h = Harness::new().await;
    let d = folder_gone_from_the_server(&h).await;
    let (hold, second) = prefetch_held_at(&h, d).await;
    create_and_close(&h, d, "saved").await;
    h.settle().await;
    create_and_close(&h, d, "queued").await;
    hold.release();
    assert!(is_missing(&second.await.unwrap()));
    for name in ["saved", "queued"] {
        let answer = lookup(&h, d, name).await;
        assert!(is_found(&answer), "{name}: {answer:?}");
    }
}

#[tokio::test]
async fn a_403_listing_is_not_not_found() {
    let h = Harness::new().await;
    let d = folder_with_files(&h, 3).await;
    let refuse = h.core.answer_status(RequestKind::List, FORBIDDEN);
    let before = h.counts();
    for i in 0..3 {
        assert!(is_found(&lookup(&h, d, &file_name(i)).await));
        assert!(is_missing(&lookup(&h, d, &format!("missing-{i}")).await));
    }
    let sent = h.counts().since(&before);
    assert_eq!(
        (sent[RequestKind::Stat], sent[RequestKind::List]),
        (6, 3),
        "every lookup stats"
    );
    refuse.release();
}

#[tokio::test]
async fn the_first_miss_in_a_folder_this_mount_made_lists() {
    let h = Harness::new().await;
    let d = h.core.mkdir(ROOT_INO, "d").await.unwrap().attr.ino;
    // Past `negative_ttl`: the new folder no longer answers names absent on its own.
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    let before = h.counts();
    assert!(is_missing(&lookup(&h, d, "x").await));
    let sent = h.counts().since(&before);
    assert_eq!(
        (sent[RequestKind::Stat], sent[RequestKind::List]),
        (0, 1),
        "one listing, answered 404, instead of a stat"
    );
    let within = h.counts();
    assert!(is_missing(&lookup(&h, d, "y").await));
    assert_eq!(h.counts().since(&within).total(), 0);
}

#[tokio::test]
async fn mkdir_of_a_name_a_recent_listing_lacks_sends_no_stat() {
    let h = Harness::new().await;
    let d = folder_with_files(&h, 3).await;
    assert_eq!(h.names_in(d).await.len(), 5);
    let before = h.counts();
    let made = h.core.mkdir(d, "new").await.unwrap();
    assert_eq!(made.attr.kind, Kind::Dir);
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 0);
}
