//! Spec "5. The mount": the change feed in the mount. While a folder is subscribed, the mount
//! answers from its cache with no request; a change from elsewhere shows within about 1 s.
//! Most tests use the real server's feed; a few drive a fake feed server (`fake`) to send
//! exact messages, while files still come from the real server.

use crate::common;

use std::ffi::OsString;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{
    Harness, PAST_DEFAULT_FRESHNESS, is_found, is_missing, p, unreachable_core, wait_for,
};
use mindmount_client::ClientError;
use mindmount_mount::Lookup;
use mindmount_mount::attr::Ino;
use mindmount_mount::attr::ROOT_INO;
use mindmount_mount::errno::Errno;
use mindmount_mount::feed::state::NOT_VISIBLE_RETRY;
use mindmount_mount::feed::task::SILENCE_LIMIT;
use mindmount_mount::feed::{FeedTask, FolderStatus, OpenFeed};
use mindmount_mount::remote::RequestKind;
use mindmount_proto::api::PrincipalType;
use mindmount_proto::feed::{GoingAwayReason, Line, ServerMessage, close_code};
use mindmount_proto::ids::{NodeId, Version};
use mindmount_testkit::TestServer;

/// How long a change made elsewhere may take to show (the spec's goal).
const WITHIN: Duration = Duration::from_secs(1);
/// How long a test waits for the feed to do something it must do before it fails.
pub(crate) const FEED_LIMIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(20);

/// Awaits `future` for at most `FEED_LIMIT`: a bug fails the test, naming `what`, instead of
/// hanging it.
async fn bounded<T>(what: &str, future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(FEED_LIMIT, future)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

async fn wait_connected(h: &Harness) {
    wait_for("the feed to connect", FEED_LIMIT, async || {
        h.status_text().await.contains("feed: connected\n")
    })
    .await;
}

pub(crate) async fn wait_confirmed(h: &Harness, folder: &str) {
    let folder = p(folder);
    wait_for("the folder's confirmation", FEED_LIMIT, async || {
        h.core.feed_confirmed(&folder)
    })
    .await;
}

/// Waits until a line arrived since `before` lines were received.
async fn wait_line(h: &Harness, before: u64) {
    wait_for("a feed line", FEED_LIMIT, async || {
        h.core.feed_lines_received() > before
    })
    .await;
}

/// A mount on a fresh server whose feed is connected.
pub(crate) async fn feed_mount() -> (Harness, FeedTask) {
    let h = Harness::new().await;
    let feed = h.core.start_feed();
    wait_connected(&h).await;
    (h, feed)
}

async fn lookup(h: &Harness, parent: Ino, name: &str) -> Lookup {
    h.core.lookup(parent, name).await.unwrap()
}

async fn size_of(h: &Harness, ino: Ino) -> u64 {
    h.core.getattr(ino).await.unwrap().attr.size
}

#[tokio::test]
async fn a_subscribed_folder_answers_lookups_and_not_found_with_no_request_after_1s() {
    let (h, _feed) = feed_mount().await;
    h.put("/p/a", "x").await;
    let folder = h.ino("/p").await;
    let file = h.ino("/p/a").await;
    assert!(is_missing(&lookup(&h, folder, "missing").await));
    wait_confirmed(&h, "/p").await;
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;

    let before = h.counts();
    assert!(is_found(&lookup(&h, folder, "a").await));
    assert!(is_missing(&lookup(&h, folder, "missing").await));
    assert_eq!(size_of(&h, file).await, 1);
    assert_eq!(h.counts().since(&before).total(), 0);
}

#[tokio::test]
async fn a_change_from_another_client_shows_within_1s_and_clears_the_kernel_entry() {
    let (h, _feed) = feed_mount().await;
    h.put("/p/f", "one").await;
    let folder = h.ino("/p").await;
    let file = h.ino("/p/f").await;
    assert_eq!(size_of(&h, file).await, 3);
    wait_confirmed(&h, "/p").await;
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;

    let before = h.counts();
    h.put("/p/f", "second").await;
    let changed = Instant::now();
    while size_of(&h, file).await != 6 {
        assert!(
            changed.elapsed() < WITHIN,
            "the change did not show within 1 s"
        );
        tokio::time::sleep(POLL).await;
    }
    assert_eq!(
        h.counts().since(&before)[RequestKind::Stat],
        0,
        "the line, not a stat after the 1 s rule, brought the change"
    );
    assert!(
        h.notifier
            .invalidated_entries()
            .contains(&(folder, OsString::from("f")))
    );
    assert!(h.notifier.invalidated_inodes().contains(&file));
}

#[tokio::test]
async fn readdir_of_a_confirmed_folder_sends_no_request() {
    let (h, _feed) = feed_mount().await;
    h.put("/p/a", "x").await;
    h.put("/p/b", "x").await;
    let folder = h.ino("/p").await;
    let listed = h.names_in(folder).await;
    wait_confirmed(&h, "/p").await;
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;

    let before = h.counts();
    assert_eq!(h.names_in(folder).await, listed);
    assert_eq!(h.counts().since(&before).total(), 0);
}

/// `cp -r` then `rm -rf`: a folder listed while this mount was still saving into it, then
/// read again once those saves landed. Its kept listing predates them and their lines match
/// the records the saves left, so only this mount's own changes since the listing tell.
#[tokio::test]
async fn readdir_of_a_confirmed_folder_lists_what_this_mount_saved_since_its_listing() {
    let (h, _feed) = feed_mount().await;
    h.put("/p/seed", "x").await;
    let folder = h.ino("/p").await;
    assert_eq!(h.names_in(folder).await, [".", "..", "seed"]);
    wait_confirmed(&h, "/p").await;
    h.write_file("/p/file", b"mine").await.unwrap();
    h.core.mkdir(folder, "sub").await.unwrap();
    h.write_file("/p/sub/inner", b"mine").await.unwrap();
    h.settle().await;

    let mut names = h.names_in(folder).await;
    names.sort();
    assert_eq!(names, [".", "..", "file", "seed", "sub"]);
}

/// Folders of the walk tree: `/tree/d{a}`, `/tree/d{a}/d{b}` and the leaves
/// `/tree/d{a}/d{b}/d{c}`, `WALK_FAN_OUT` of each.
const WALK_FAN_OUT: usize = 4;

/// Every folder of the walk tree below `/tree`, the leaves first and the top last: listed in
/// this order, no `opendir` follows one of its own folder's, so no recursive walk is seen.
fn walk_tree_bottom_up() -> Vec<String> {
    let mut leaves = Vec::new();
    let mut middles = Vec::new();
    let mut tops = Vec::new();
    for a in 0..WALK_FAN_OUT {
        tops.push(format!("/tree/d{a}"));
        for b in 0..WALK_FAN_OUT {
            middles.push(format!("/tree/d{a}/d{b}"));
            for c in 0..WALK_FAN_OUT {
                leaves.push(format!("/tree/d{a}/d{b}/d{c}"));
            }
        }
    }
    [leaves, middles, tops].concat()
}

/// `rm -r`: depth first, `opendir` and `readdir` each folder, unlink its files, remove each
/// folder after its content.
fn remove_tree<'a>(
    h: &'a Harness,
    folder: Ino,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>> {
    use mindmount_mount::attr::Kind;
    Box::pin(async move {
        let fh = h.core.opendir(folder).await.unwrap();
        let items = h.core.readdir(fh, 0).unwrap();
        h.core.releasedir(fh);
        for item in items.into_iter().skip(2) {
            match item.attr.kind {
                Kind::Dir => {
                    remove_tree(h, item.attr.ino).await;
                    h.core.rmdir(folder, &item.name).await.unwrap();
                }
                _ => h.core.unlink(folder, &item.name).await.unwrap(),
            }
        }
    })
}

/// `find`: depth first, `opendir` and `readdir` each folder, nothing else.
fn walk_folders<'a>(
    h: &'a Harness,
    folder: Ino,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>> {
    use mindmount_mount::attr::Kind;
    Box::pin(async move {
        let fh = h.core.opendir(folder).await.unwrap();
        let items = h.core.readdir(fh, 0).unwrap();
        h.core.releasedir(fh);
        for item in items.into_iter().skip(2) {
            if item.attr.kind == Kind::Dir {
                walk_folders(h, item.attr.ino).await;
            }
        }
    })
}

/// The walk tree on the server, every folder listed (in an order no walk is seen in) and
/// confirmed by the feed, and the leaves' names.
async fn listed_walk_tree(h: &Harness) -> Vec<String> {
    let folders = walk_tree_bottom_up();
    let leaves: Vec<String> = folders
        .iter()
        .filter(|f| f.matches('/').count() == 4)
        .cloned()
        .collect();
    h.put_many(
        leaves
            .iter()
            .map(|leaf| (p(&format!("{leaf}/seed")), "x".to_owned()))
            .collect(),
    )
    .await;
    let before = h.counts();
    for folder in folders.iter().chain(std::iter::once(&"/tree".to_owned())) {
        h.names_at(folder).await;
        wait_confirmed(h, folder).await;
    }
    assert_eq!(h.counts().since(&before)[RequestKind::ReadBatch], 0);
    leaves
}

/// A warm `find` over a tree whose listings the feed keeps: every folder answers from its
/// kept listing, and the walk it makes starts no read of the tree.
#[tokio::test]
async fn a_walk_over_an_unchanged_kept_tree_sends_no_request() {
    let (h, _feed) = feed_mount().await;
    listed_walk_tree(&h).await;
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;

    let tree = h.ino("/tree").await;
    let before = h.counts();
    walk_folders(&h, tree).await;
    let used = h.counts().since(&before);
    assert_eq!(used.total(), 0, "{used:?}");
}

/// `git checkout` then `rm -rf`: the checkout's own saves refuse the leaves' kept listings
/// until they are listed again, while the folders above still answer from theirs. The walk
/// detector sees every `opendir` of a server folder, answered from a kept listing or not, so
/// the walk is one read of the whole tree, not one listing per leaf.
#[tokio::test]
async fn a_walk_through_kept_and_refused_listings_reads_the_tree_in_one_go() {
    let (h, _feed) = feed_mount().await;
    let leaves = listed_walk_tree(&h).await;
    for leaf in &leaves {
        h.write_file(&format!("{leaf}/mine"), b"mine")
            .await
            .unwrap();
    }
    h.settle().await;
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;

    let before = h.counts();
    remove_tree(&h, h.ino("/tree").await).await;
    h.settle().await;
    let used = h.counts().since(&before);
    assert!(
        used[RequestKind::ReadBatch] >= 1,
        "a read of the tree: {used:?}"
    );
    assert!(
        used[RequestKind::List] < u64::try_from(leaves.len() / 4).unwrap(),
        "not one listing per leaf: {used:?}"
    );
}

#[tokio::test]
async fn relist_lists_once_at_next_use() {
    let (h, _feed) = feed_mount().await;
    h.put("/p/seed", "x").await;
    let folder = h.ino("/p").await;
    h.names_in(folder).await;
    wait_confirmed(&h, "/p").await;

    // More than 100 lines for one folder in one check: the server sends `relist` instead.
    let lines = h.core.feed_lines_received();
    let files = (0..150)
        .map(|i| (p(&format!("/p/n{i:03}")), "x".to_owned()))
        .collect();
    h.put_many(files).await;
    wait_line(&h, lines).await;
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;

    let before = h.counts();
    for name in ["n000", "n001", "n077", "n149", "seed"] {
        assert!(is_found(&lookup(&h, folder, name).await), "{name}");
    }
    assert!(is_missing(&lookup(&h, folder, "n150").await));
    let sent = h.counts().since(&before);
    assert_eq!((sent[RequestKind::List], sent[RequestKind::Stat]), (1, 0));
}

#[tokio::test]
async fn a_line_racing_a_stat_leaves_it_on_the_1s_rule() {
    let h = Harness::new().await;
    h.put("/p/f", "x").await;
    // `/p` stays when `/p/f` goes, so only the line for `/p/f` arrives.
    h.put("/p/keep", "x").await;
    // Looked up before the feed: the record is never trusted past the freshness window.
    let folder = h.ino("/p").await;
    let file = h.ino("/p/f").await;
    let _feed = h.core.start_feed();
    wait_connected(&h).await;
    // A first miss in `/p` again (a second within 1 s would list the folder and refresh the
    // record of `/p/f`): it subscribes `/p` with one stat of its own.
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    let before = h.counts();
    assert!(is_missing(&lookup(&h, folder, "other").await));
    assert_eq!(h.counts().since(&before)[RequestKind::List], 0);
    wait_confirmed(&h, "/p").await;
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;

    let hold = h.core.hold_answers(RequestKind::Stat);
    let stat = tokio::spawn({
        let core = h.core.clone();
        async move { core.getattr(file).await }
    });
    bounded("the held answer", hold.entered()).await;
    let lines = h.core.feed_lines_received();
    h.api().delete(&p("/p/f")).await.unwrap();
    wait_line(&h, lines).await;
    hold.release();
    let stat = bounded("the held stat", stat).await.unwrap();
    assert!(stat.is_ok(), "answered before the delete");

    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    let before = h.counts();
    assert_eq!(h.core.getattr(file).await.err(), Some(Errno::ENOENT));
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 1);
}

#[tokio::test]
async fn a_line_racing_a_listing_page_leaves_the_listing_on_the_1s_rule() {
    let (h, _feed) = feed_mount().await;
    h.put("/p/a", "x").await;
    let folder = h.ino("/p").await;
    assert!(is_found(&lookup(&h, folder, "a").await));
    wait_confirmed(&h, "/p").await;

    let hold = h.core.hold_answers(RequestKind::List);
    let listing = tokio::spawn({
        let core = h.core.clone();
        async move {
            let fh = core.opendir(folder).await.unwrap();
            core.releasedir(fh);
        }
    });
    bounded("the held answer", hold.entered()).await;
    let lines = h.core.feed_lines_received();
    h.put("/p/new", "x").await;
    wait_line(&h, lines).await;
    hold.release();
    bounded("the held listing", listing).await.unwrap();

    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    let before = h.counts();
    assert!(h.names_in(folder).await.contains(&"new".to_owned()));
    assert_eq!(h.counts().since(&before)[RequestKind::List], 1);
}

#[tokio::test]
async fn a_gone_for_a_folder_above_races_answers_below() {
    let h = Harness::new().await;
    h.put("/p/d/f", "x").await;
    h.put("/p/d/g", "x").await;
    let mut fake = fake::FakeFeed::start(fake::Script::Auto).await;
    let _feed = h.core.start_feed_with(fake.opener());
    let mut connection = fake.next_connection().await;
    wait_connected(&h).await;
    let folder = h.ino("/p/d").await;
    assert!(is_found(&lookup(&h, folder, "f").await));
    wait_confirmed(&h, "/p/d").await;
    wait_confirmed(&h, "/p").await;
    // Past the window of the miss for `f`: the miss for `g` stats instead of listing.
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;

    let hold = h.core.hold_answers(RequestKind::Stat);
    let stat = tokio::spawn({
        let core = h.core.clone();
        async move { core.lookup(folder, "g").await }
    });
    bounded("the held answer", hold.entered()).await;
    let lines = h.core.feed_lines_received();
    connection.send(ServerMessage::Lines {
        lines: vec![Line::Gone { path: p("/p/d") }],
    });
    wait_line(&h, lines).await;
    hold.release();
    assert!(is_found(
        &bounded("the held lookup", stat).await.unwrap().unwrap()
    ));

    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    let before = h.counts();
    assert!(is_found(&lookup(&h, folder, "g").await));
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 1);
}

#[tokio::test]
async fn a_line_drops_its_folder_from_the_subtree_snapshot() {
    let (h, _feed) = feed_mount().await;
    h.put("/t/a/c/z", "x").await;
    h.put("/t/b/y", "x").await;
    // Three nested listings make a recursive walk: the third reads `/t` in one go.
    for folder in ["/t", "/t/a", "/t/a/c"] {
        h.names_at(folder).await;
    }
    let lines = h.core.feed_lines_received();
    h.put("/t/b/new", "x").await;
    wait_line(&h, lines).await;

    assert!(h.names_at("/t/b").await.contains(&"new".to_owned()));
}

#[tokio::test]
async fn own_saves_echo_without_requests() {
    let (h, _feed) = feed_mount().await;
    h.put("/p/seed", "x").await;
    let folder = h.ino("/p").await;
    assert!(is_found(&lookup(&h, folder, "seed").await));
    wait_confirmed(&h, "/p").await;
    let lines = h.core.feed_lines_received();
    h.write_file("/p/f", b"mine").await.unwrap();
    h.settle().await;
    let file = h.ino("/p/f").await;
    wait_line(&h, lines).await;
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;

    let before = h.counts();
    assert_eq!(size_of(&h, file).await, 4);
    assert!(is_found(&lookup(&h, folder, "f").await));
    assert_eq!(h.counts().since(&before).total(), 0);
}

#[tokio::test]
async fn own_delete_and_recreate_is_not_rolled_back() {
    let h = Harness::new().await;
    h.put("/p/seed", "x").await;
    let mut fake = fake::FakeFeed::start(fake::Script::Auto).await;
    let _feed = h.core.start_feed_with(fake.opener());
    let mut connection = fake.next_connection().await;
    wait_connected(&h).await;
    let folder = h.ino("/p").await;
    h.write_file("/p/f", b"first").await.unwrap();
    h.settle().await;
    let first = h.api().stat(&p("/p/f")).await.unwrap();
    h.core.unlink(folder, "f").await.unwrap();
    h.settle().await;
    h.write_file("/p/f", b"second!").await.unwrap();
    h.settle().await;
    let file = h.ino("/p/f").await;
    wait_confirmed(&h, "/p").await;

    // Lines built before this mount's delete and re-create arrive late.
    let lines = h.core.feed_lines_received();
    connection.send(ServerMessage::Lines {
        lines: vec![Line::Entry {
            path: p("/p/f"),
            meta: first,
        }],
    });
    wait_line(&h, lines).await;
    let before = h.counts();
    assert_eq!(size_of(&h, file).await, 7);
    assert_eq!(
        h.counts().since(&before)[RequestKind::Stat],
        1,
        "the line dropped the record"
    );
    let lines = h.core.feed_lines_received();
    connection.send(ServerMessage::Lines {
        lines: vec![Line::Gone { path: p("/p/f") }],
    });
    wait_line(&h, lines).await;
    assert!(is_found(&lookup(&h, folder, "f").await));
    assert_eq!(h.read_file("/p/f").await.unwrap(), b"second!");
}

#[tokio::test]
async fn a_line_about_an_earlier_file_arriving_late_never_rolls_back() {
    let h = Harness::new().await;
    let current = h.put("/p/f", "third version").await;
    let mut fake = fake::FakeFeed::start(fake::Script::Auto).await;
    let _feed = h.core.start_feed_with(fake.opener());
    let mut connection = fake.next_connection().await;
    wait_connected(&h).await;
    let file = h.ino("/p/f").await;
    assert_eq!(size_of(&h, file).await, 13);
    wait_confirmed(&h, "/p").await;

    // The file before it was deleted and written again: another node, built before this mount's
    // stat.
    let mut earlier = current.clone();
    earlier.node_id = Some(NodeId::new_v4());
    earlier.version = Some(Version::new(1));
    earlier.size_bytes = Some(2);
    let lines = h.core.feed_lines_received();
    connection.send(ServerMessage::Lines {
        lines: vec![Line::Entry {
            path: p("/p/f"),
            meta: earlier,
        }],
    });
    wait_line(&h, lines).await;

    let before = h.counts();
    assert_eq!(size_of(&h, file).await, 13);
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 1);
    assert_eq!(h.read_file("/p/f").await.unwrap(), b"third version");
}

#[tokio::test]
async fn after_a_grant_the_mount_sees_the_file_within_1s() {
    let h = Harness::as_user("alice").await;
    h.put("/s/open.txt", "x").await;
    h.put("/s/inner/f", "x").await;
    h.server.restrict("/s/inner", "bob").await;
    let _feed = h.core.start_feed();
    wait_connected(&h).await;
    let folder = h.ino("/s").await;
    assert!(is_missing(&lookup(&h, folder, "inner").await));
    wait_confirmed(&h, "/s").await;
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    let before = h.counts();
    assert!(is_missing(&lookup(&h, folder, "inner").await));
    assert_eq!(h.counts().since(&before).total(), 0, "trusted by the feed");

    h.server
        .set_acl(
            "/s/inner",
            &[
                (PrincipalType::User, "bob", true, true),
                (PrincipalType::User, "alice", true, false),
            ],
        )
        .await;
    let granted = Instant::now();
    while !is_found(&lookup(&h, folder, "inner").await) {
        assert!(
            granted.elapsed() < WITHIN,
            "the grant did not show within 1 s"
        );
        tokio::time::sleep(POLL).await;
    }
    assert_eq!(h.read_file("/s/inner/f").await.unwrap(), b"x");
}

#[tokio::test]
async fn an_anchor_created_or_removed_under_a_subscribed_folder_shows_within_1s() {
    let (h, _feed) = feed_mount().await;
    h.put("/p/seed", "x").await;
    let folder = h.ino("/p").await;
    h.names_in(folder).await;
    assert!(is_missing(&lookup(&h, folder, "new").await));
    wait_confirmed(&h, "/p").await;
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;

    h.server.anchor("/p/new", None).await;
    let created = Instant::now();
    while !is_found(&lookup(&h, folder, "new").await) {
        assert!(
            created.elapsed() < WITHIN,
            "the anchor did not show within 1 s"
        );
        tokio::time::sleep(POLL).await;
    }
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;

    h.api().delete_anchor(&p("/p/new")).await.unwrap();
    let removed = Instant::now();
    while !is_missing(&lookup(&h, folder, "new").await) {
        assert!(
            removed.elapsed() < WITHIN,
            "the removal did not show within 1 s"
        );
        tokio::time::sleep(POLL).await;
    }
}

#[tokio::test]
async fn ended_link_is_not_subscribed_again_until_its_use_starts_afresh() {
    const IDLE: Duration = Duration::from_secs(1);
    let server = TestServer::spawn_with(|config| config.feed.idle = IDLE).await;
    let client = server.client();
    let h = Harness::over(server, client, |_| {});
    let _feed = h.core.start_feed();
    wait_connected(&h).await;
    h.put("/q/f", "x").await;
    h.put("/t/g", "x").await;
    let folder = h.ino("/q").await;
    assert!(is_found(&lookup(&h, folder, "f").await));
    wait_confirmed(&h, "/q").await;

    h.api().delete(&p("/q/f")).await.unwrap();
    h.server.link("/q", "/t", false).await;
    let status = || h.core.feed_folder(&p("/q")).map(|folder| folder.status);
    wait_for("the subscription to end", FEED_LIMIT, async || {
        status() == Some(FolderStatus::Refused)
    })
    .await;
    let _ = h.core.lookup(folder, "x").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        status(),
        Some(FolderStatus::Refused),
        "not subscribed again"
    );

    wait_for("the idle folder to go", FEED_LIMIT, async || {
        status().is_none()
    })
    .await;
    let _ = h.core.lookup(folder, "x").await;
    assert!(
        status().is_some(),
        "its use starts afresh: subscribed again"
    );
}

#[tokio::test]
async fn ended_access_changed_drops_and_resubscribes_on_use() {
    let h = Harness::as_user("alice").await;
    h.put("/s/inner/f", "x").await;
    h.server
        .set_acl("/s/inner", &[(PrincipalType::User, "alice", true, true)])
        .await;
    let _feed = h.core.start_feed();
    wait_connected(&h).await;
    let folder = h.ino("/s/inner").await;
    let file = h.ino("/s/inner/f").await;
    wait_confirmed(&h, "/s/inner").await;

    h.server
        .set_acl(
            "/s/inner",
            &[
                (PrincipalType::User, "alice", true, true),
                (PrincipalType::User, "bob", true, false),
            ],
        )
        .await;
    let inner = p("/s/inner");
    wait_for("the subscription to end", FEED_LIMIT, async || {
        h.core.feed_folder(&inner).is_none()
    })
    .await;
    let before = h.counts();
    assert_eq!(size_of(&h, file).await, 1);
    assert_eq!(
        h.counts().since(&before)[RequestKind::Stat],
        1,
        "what was cached there was dropped"
    );
    assert!(is_found(&lookup(&h, folder, "f").await));
    wait_confirmed(&h, "/s/inner").await;
}

/// A folder this mount made is not on the server until something in it is saved, so its
/// subscribe is refused `not_visible` (the server confirms only folders the token's stat
/// shows). A use at least `NOT_VISIBLE_RETRY` later subscribes it again, and once the server
/// has it, it is confirmed: folders npm or git make through the mount do not stay untrusted.
#[tokio::test]
async fn a_folder_made_here_is_confirmed_at_a_later_use_once_the_server_has_it() {
    let (h, _feed) = feed_mount().await;
    let made = h.core.mkdir(ROOT_INO, "made").await.unwrap().attr.ino;
    let folder = p("/made");
    assert!(is_missing(&lookup(&h, made, "missing").await));
    wait_for("the refusal", FEED_LIMIT, async || {
        matches!(
            h.core.feed_folder(&folder).map(|feed| feed.status),
            Some(FolderStatus::NotVisible { .. })
        )
    })
    .await;

    h.put("/made/f", "x").await;
    tokio::time::sleep(NOT_VISIBLE_RETRY).await;
    lookup(&h, made, "f").await;
    wait_confirmed(&h, "/made").await;
}

#[tokio::test]
async fn losing_the_feed_falls_back_to_the_1s_rule() {
    let h = Harness::new().await;
    h.put("/p/f", "x").await;
    let mut fake = fake::FakeFeed::start(fake::Script::Auto).await;
    let _feed = h.core.start_feed_with(fake.opener());
    let mut connection = fake.next_connection().await;
    wait_connected(&h).await;
    let file = h.ino("/p/f").await;
    wait_confirmed(&h, "/p").await;
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    let before = h.counts();
    size_of(&h, file).await;
    assert_eq!(h.counts().since(&before).total(), 0, "trusted by the feed");

    fake.refuse_new();
    connection.drop_connection();
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    let before = h.counts();
    size_of(&h, file).await;
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 1);
    assert!(h.status_text().await.contains("feed: reconnecting\n"));
}

/// An absence the feed keeps valid goes to the kernel only for the trust it has left: when
/// no cursor follows (a feed that stopped without a word), the kernel's negative entry ends
/// with the trust, one freshness window after the last cursor's snapshot, not a whole
/// `negative_ttl` after the lookup.
#[tokio::test]
async fn a_feed_trusted_absence_is_cached_by_the_kernel_only_while_the_trust_lasts() {
    /// The default `metadata_freshness`.
    const FRESHNESS: Duration = Duration::from_secs(1);
    /// When the only cursor comes, after the lookup that recorded the absence.
    const CURSOR_AFTER: Duration = Duration::from_millis(700);
    /// The cursor's way from the fake server to the mount.
    /// Generous for a loaded box: the code before the fix missed by about half a second.
    const SLACK: Duration = Duration::from_millis(300);
    let h = Harness::new().await;
    h.put("/p/a", "x").await;
    let mut fake = fake::FakeFeed::start(fake::Script::Manual).await;
    let _feed = h.core.start_feed_with(fake.opener());
    let mut connection = fake.next_connection().await;
    connection.send(fake::hello("c1"));
    wait_connected(&h).await;
    let folder = h.ino("/p").await;
    let asked = Instant::now();
    assert!(is_missing(&lookup(&h, folder, "missing").await));
    connection.subscribed_until(&[p("/p")]).await;
    connection.send(ServerMessage::Confirmed {
        folders: vec![p("/"), p("/p")],
        refused: vec![],
    });
    wait_confirmed(&h, "/p").await;
    tokio::time::sleep(CURSOR_AFTER.saturating_sub(asked.elapsed())).await;
    let cursor_sent = Instant::now();
    connection.send(fake::cursor("c2"));
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS.saturating_sub(asked.elapsed())).await;

    let before = h.counts();
    let looked = Instant::now();
    let Lookup::NotFound { cache_for } = lookup(&h, folder, "missing").await else {
        panic!("the name is missing")
    };
    assert_eq!(
        h.counts().since(&before).total(),
        0,
        "kept valid by the feed"
    );
    assert!(
        looked + cache_for <= cursor_sent + FRESHNESS + SLACK,
        "the kernel keeps it {cache_for:?} from {:?} after the cursor",
        looked - cursor_sent
    );
}

#[tokio::test]
async fn a_malformed_server_message_closes_with_1002_and_reconnects() {
    let h = Harness::new().await;
    let mut fake = fake::FakeFeed::start(fake::Script::Manual).await;
    let _feed = h.core.start_feed_with(fake.opener());
    let mut first = fake.next_connection().await;
    first.send(fake::hello("c1"));
    first.send_text("{\"type\":\"no such message\"}");
    assert_eq!(first.closed_with().await, Some(close_code::PROTOCOL));
    let second = fake.next_connection().await;
    assert!(second.opened_at > first.opened_at);
}

#[tokio::test]
async fn a_full_queue_close_reconnects_after_a_random_delay() {
    /// The random delay is at most 1 s; a backoff would wait 1 s, then 2 s, 4 s, ...
    const RANDOM_DELAY_AND_MARGIN: Duration = Duration::from_millis(1_300);
    let unreachable = unreachable_core();
    let mut fake = fake::FakeFeed::start(fake::Script::Manual).await;
    let _feed = unreachable.core.start_feed_with(fake.opener());
    let mut connection = fake.next_connection().await;
    let mut gaps = Vec::new();
    for code in [close_code::TRY_AGAIN_LATER; 3] {
        connection.send(fake::hello("c1"));
        connection.close(code);
        let answered = connection.closed_with().await;
        assert!(answered.is_some(), "the mount answered {code}");
        let ended = tokio::time::Instant::now();
        connection = fake.next_connection().await;
        gaps.push((code, connection.opened_at.duration_since(ended)));
    }
    assert!(
        gaps.iter().all(|(_, gap)| *gap < RANDOM_DELAY_AND_MARGIN),
        "{gaps:?}"
    );
}

/// A 1011 close (the server failed this token's lines three checks in a row) backs off: it
/// waits the current backoff, 1 s the first time, plus the random 0–1 s, and the next 1011
/// waits longer, with no reset in between.
#[tokio::test(start_paused = true)]
async fn a_server_error_close_backs_off() {
    backs_off_after(close_code::INTERNAL, None).await;
}

/// An expired token (`going_away {token}`, then 1008) backs off like a failed attempt: a token
/// the server still takes at the upgrade but finds past its `exp` would otherwise reconnect
/// about once a second.
#[tokio::test(start_paused = true)]
async fn a_token_expiry_close_backs_off() {
    backs_off_after(close_code::POLICY, Some(GoingAwayReason::Token)).await;
}

/// Two connections in a row end with `code` (after `going_away`, when given): the first
/// reconnect waits 1 s plus up to 1 s, the second 2 s plus up to 1 s.
async fn backs_off_after(code: u16, going_away: Option<GoingAwayReason>) {
    let unreachable = unreachable_core();
    let mut fake = fake::FakeFeed::start(fake::Script::Manual).await;
    let _feed = unreachable.core.start_feed_with(fake.opener());
    let mut connection = fake.next_connection().await;
    let mut gaps = Vec::new();
    for _ in 0..2 {
        connection.send(fake::hello("c1"));
        if let Some(reason) = going_away {
            connection.send(ServerMessage::GoingAway { reason });
        }
        connection.close(code);
        assert!(
            connection.closed_with().await.is_some(),
            "the mount answered {code}"
        );
        let ended = tokio::time::Instant::now();
        connection = fake
            .next_connection_within(Duration::from_secs(60))
            .await
            .expect("the mount reconnects");
        gaps.push(connection.opened_at.duration_since(ended));
    }
    let secs = |gap: &Duration| gap.as_secs_f64();
    assert!(
        (1.0..=2.0).contains(&secs(&gaps[0])) && (2.0..=3.0).contains(&secs(&gaps[1])),
        "1 s then 2 s, each plus up to 1 s: {gaps:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_silent_connection_reconnects_after_the_silence_limit() {
    /// The first wait after a silent end: the backoff's first step, plus the random 0–1 s.
    const FIRST_WAIT: Duration = Duration::from_secs(2);
    const SLACK: Duration = Duration::from_millis(500);
    let unreachable = unreachable_core();
    let mut fake = fake::FakeFeed::start(fake::Script::Manual).await;
    let _feed = unreachable.core.start_feed_with(fake.opener());
    let mut first = fake.next_connection().await;
    first.send(fake::hello("c1"));
    let said_hello = tokio::time::Instant::now();
    first.go_silent();
    let second = fake
        .next_connection_within(Duration::from_secs(60))
        .await
        .expect("a silent connection is given up");
    let gap = second.opened_at.duration_since(said_hello);
    assert!(
        gap >= SILENCE_LIMIT && gap <= SILENCE_LIMIT + FIRST_WAIT + SLACK,
        "{gap:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn an_idle_mount_answered_by_pongs_does_not_reconnect() {
    let unreachable = unreachable_core();
    let mut fake = fake::FakeFeed::start(fake::Script::Manual).await;
    let _feed = unreachable.core.start_feed_with(fake.opener());
    let mut first = fake.next_connection().await;
    // No subscription, so no cursor: only the pongs to the mount's pings come back.
    first.send(fake::hello("c1"));
    let reconnected = fake.next_connection_within(Duration::from_secs(60)).await;
    assert!(
        reconnected.is_none(),
        "a connection whose pongs arrive stays open"
    );
}

#[tokio::test]
async fn reconnect_resubscribes_and_loses_nothing() {
    let h = Harness::new().await;
    h.put("/p/f", "one").await;
    let first_instance = h.server.spawn_instance().await;
    let second_instance = h.server.spawn_instance().await;
    let target = Arc::new(Mutex::new(first_instance.client()));
    let open: OpenFeed = Arc::new({
        let target = Arc::clone(&target);
        move || {
            let client = target.lock().unwrap().clone();
            Box::pin(async move { client.open_feed().await })
        }
    });
    let _feed = h.core.start_feed_with(open);
    wait_connected(&h).await;
    let file = h.ino("/p/f").await;
    wait_confirmed(&h, "/p").await;
    let confirmed_on = |connection: u64| {
        h.core.feed_folder(&p("/p")).map(|folder| folder.status)
            == Some(FolderStatus::Confirmed { connection })
    };
    assert!(confirmed_on(1));

    *target.lock().unwrap() = second_instance.client();
    first_instance.shut_down();
    let lines = h.core.feed_lines_received();
    h.put("/p/f", "second").await;
    wait_for("the folder on the new connection", FEED_LIMIT, async || {
        confirmed_on(2)
    })
    .await;
    wait_line(&h, lines).await;

    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    let before = h.counts();
    assert_eq!(size_of(&h, file).await, 6);
    assert_eq!(h.counts().since(&before).total(), 0, "the line arrived");
}

#[tokio::test]
async fn requested_folders_resubscribe_from_their_own_trust_cursor() {
    let h = Harness::new().await;
    h.put("/a/f", "x").await;
    h.put("/b/f", "x").await;
    let mut fake = fake::FakeFeed::start(fake::Script::Manual).await;
    let _feed = h.core.start_feed_with(fake.opener());
    // Cursors named so the first to arrive is not the smallest string: a mount that took
    // the smallest cursor instead of the oldest would fail.
    let mut first = fake.next_connection().await;
    first.send(fake::hello("z1"));
    wait_connected(&h).await;

    h.ino("/a/f").await;
    let subscribed = first.subscribed_until(&[p("/"), p("/a")]).await;
    assert!(subscribed.iter().all(|(cursor, _)| cursor == "z1"));
    first.send(ServerMessage::Confirmed {
        folders: vec![p("/")],
        refused: vec![],
    });
    first.send(fake::cursor("m2"));
    wait_confirmed(&h, "/").await;
    h.ino("/b/f").await;
    let subscribed = first.subscribed_until(&[p("/b")]).await;
    assert_eq!(subscribed, vec![("m2".to_owned(), vec![p("/b")])]);

    first.drop_connection();
    let mut second = fake.next_connection().await;
    second.send(fake::hello("a9"));
    let mut resubscribed = second.subscribed_until(&[p("/"), p("/a"), p("/b")]).await;
    resubscribed.sort();
    assert_eq!(
        resubscribed,
        vec![
            ("m2".to_owned(), vec![p("/")]),
            ("z1".to_owned(), vec![p("/a"), p("/b")]),
        ],
        "confirmed folders from the last cursor, the others from their oldest trust cursor"
    );
}

/// `start_over` drops the mount's trust but sends no listing by itself: no List request until a
/// use, then one, and the folders are subscribed again within 1.3 s. It does not show that the
/// resubscribe waits a random 0–1 s first (an immediate one would pass too); the reconnect
/// tests cover that spread.
#[tokio::test]
async fn start_over_lists_nothing_by_itself_and_resubscribes_within_a_second() {
    /// The random delay is at most 1 s.
    const SPREAD_AND_MARGIN: Duration = Duration::from_millis(1_300);
    let h = Harness::new().await;
    h.put("/p/a", "x").await;
    let mut fake = fake::FakeFeed::start(fake::Script::Manual).await;
    let _feed = h.core.start_feed_with(fake.opener());
    let mut connection = fake.next_connection().await;
    connection.send(fake::hello("c1"));
    wait_connected(&h).await;
    let folder = h.ino("/p").await;
    let listed = h.names_in(folder).await;
    connection.subscribed_until(&[p("/"), p("/p")]).await;
    connection.send(ServerMessage::Confirmed {
        folders: vec![p("/"), p("/p")],
        refused: vec![],
    });
    connection.send(fake::cursor("c2"));
    wait_confirmed(&h, "/p").await;

    let before = h.counts();
    connection.send(ServerMessage::StartOver {
        cursor: "c3".to_owned(),
    });
    let sent_at = Instant::now();
    let mut resubscribed = connection.subscribed_until(&[p("/"), p("/p")]).await;
    let gap = sent_at.elapsed();
    resubscribed.sort();
    assert_eq!(resubscribed, vec![("c3".to_owned(), vec![p("/"), p("/p")])]);
    assert!(gap < SPREAD_AND_MARGIN, "resubscribed after {gap:?}");
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    assert_eq!(
        h.counts().since(&before)[RequestKind::List],
        0,
        "no listing until a use"
    );

    assert_eq!(h.names_in(folder).await, listed);
    assert_eq!(
        h.counts().since(&before)[RequestKind::List],
        1,
        "the use lists the folder: its listing is no longer trusted"
    );
}

/// Spec "What the client caches" (NFS): after a `start_over`, changes since the old cursor
/// reach the mount as no line. A client idle through the gap holds the folder's old time, so
/// once the feed vouches for the folder again it must answer a new one, or the client keeps a
/// missed name's "not found" for good.
#[tokio::test]
async fn nfs_folder_time_moves_after_a_start_over_and_the_missed_name_shows() {
    use mindmount_mount::DEFAULT_NFS_SAVE_IDLE;
    use mindmount_mount::nfs::server::nfs::nfsstat3;
    use mindmount_mount::nfs::server::vfs::NFSFileSystem;

    let h = Harness::nfs().await;
    h.put("/p/a", "x").await;
    let mut fake = fake::FakeFeed::start(fake::Script::Auto).await;
    let _feed = h.core.start_feed_with(fake.opener());
    let mut connection = fake.next_connection().await;
    let mount = h.nfs_mount(DEFAULT_NFS_SAVE_IDLE);
    let folder = h.ino("/p").await;
    let missed = b"made-in-the-gap.txt".as_slice().into();
    assert_eq!(
        mount.lookup(folder.0, &missed).await,
        Err(nfsstat3::NFS3ERR_NOENT)
    );
    wait_for("the feed to vouch for /p", FEED_LIMIT, async || {
        h.core.feed_vouch_for_folder(folder).is_some()
    })
    .await;
    let before = mount.getattr(folder.0).await.unwrap().mtime;

    connection.send(ServerMessage::StartOver {
        cursor: "after-the-gap".to_owned(),
    });
    // Made during the gap: the fake feed sends no line for it.
    h.put("/p/made-in-the-gap.txt", "y").await;
    wait_for("the feed to stop vouching", FEED_LIMIT, async || {
        h.core.feed_vouch_for_folder(folder).is_none()
    })
    .await;
    wait_for("the feed to vouch for /p again", FEED_LIMIT, async || {
        h.core.feed_vouch_for_folder(folder).is_some()
    })
    .await;

    let after = mount.getattr(folder.0).await.unwrap().mtime;
    assert_ne!(
        (after.seconds, after.nseconds),
        (before.seconds, before.nseconds),
        "the client must look at the folder again"
    );
    assert!(mount.lookup(folder.0, &missed).await.is_ok());
}

#[tokio::test]
async fn going_away_age_reconnects_at_once_and_drain_after_a_random_delay() {
    /// Reconnecting "at once" still takes a connection: generous for a loaded box.
    const AT_ONCE: Duration = Duration::from_millis(300);
    const DRAINS: usize = 6;
    let h = Harness::new().await;
    let mut fake = fake::FakeFeed::start(fake::Script::Manual).await;
    let _feed = h.core.start_feed_with(fake.opener());
    let mut connection = fake.next_connection().await;

    let mut gap_after = async |reason: GoingAwayReason| {
        connection.send(fake::hello("c1"));
        wait_connected(&h).await;
        connection.send(ServerMessage::GoingAway { reason });
        connection.close(close_code::GOING_AWAY);
        let closed = connection.closed_with().await;
        assert!(closed.is_some(), "the mount answered the close");
        let ended = tokio::time::Instant::now();
        connection = fake.next_connection().await;
        connection.opened_at.duration_since(ended)
    };
    for _ in 0..2 {
        let gap = gap_after(GoingAwayReason::Age).await;
        assert!(gap < AT_ONCE, "age limit: {gap:?}");
    }
    let mut drain_gaps = Vec::new();
    for _ in 0..DRAINS {
        drain_gaps.push(gap_after(GoingAwayReason::Drain).await);
    }
    assert!(
        drain_gaps
            .iter()
            .all(|gap| *gap < Duration::from_millis(1_500)),
        "{drain_gaps:?}"
    );
    assert!(
        drain_gaps.iter().any(|gap| *gap >= AT_ONCE),
        "a random delay up to 1 s: {drain_gaps:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn reconnect_backoff_grows_from_1s_to_30s() {
    let unreachable = unreachable_core();
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let open: OpenFeed = Arc::new({
        let attempts = Arc::clone(&attempts);
        move || {
            attempts.lock().unwrap().push(tokio::time::Instant::now());
            Box::pin(async { Err(ClientError::Timeout) })
        }
    });
    let _feed = unreachable.core.start_feed_with(open);
    tokio::time::sleep(Duration::from_secs(100)).await;

    let attempts = attempts.lock().unwrap();
    let gaps: Vec<u64> = attempts
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).as_secs())
        .collect();
    assert_eq!(gaps[..7], [1, 2, 4, 8, 16, 30, 30]);
}

#[tokio::test]
async fn a_refused_feed_keeps_the_1s_rule() {
    let server = TestServer::spawn_with(|config| config.feed.max_connections = 0).await;
    let client = server.client();
    let h = Harness::over(server, client, |_| {});
    let _feed = h.core.start_feed();
    wait_for("the refusal", FEED_LIMIT, async || {
        h.status_text().await.contains("feed: refused\n")
    })
    .await;
    h.put("/p/f", "x").await;
    let file = h.ino("/p/f").await;
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    let before = h.counts();
    size_of(&h, file).await;
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 1);
}

#[tokio::test]
async fn status_shows_the_feed_lines() {
    let (h, _feed) = feed_mount().await;
    h.put("/p/f", "x").await;
    h.ino("/p/f").await;
    wait_confirmed(&h, "/p").await;
    let text = h.status_text().await;
    let line = |key: &str| -> String {
        text.lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap_or_else(|| panic!("no `{key}` line in:\n{text}"))
            .to_owned()
    };
    assert_eq!(line("feed: "), "connected");
    assert!(line("feed folders: ").parse::<usize>().unwrap() >= 2);
    let age = line("feed cursor age: ");
    assert!(
        age.strip_suffix(" ms").unwrap().parse::<u64>().is_ok(),
        "{age}"
    );
    line("answers trusted by feed: ").parse::<u64>().unwrap();
    line("repeat requests in subscribed folders: ")
        .parse::<u64>()
        .unwrap();
}

/// A feed server that sends what a test tells it, through a real websocket.
mod fake {
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use futures::{SinkExt, StreamExt};
    use mindmount_client::{Auth, Client};
    use mindmount_mount::feed::OpenFeed;
    use mindmount_proto::feed::{MountMessage, ServerMessage};
    use mindmount_proto::path::FsPath;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::{mpsc, oneshot};
    use tokio::time::Instant;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;

    /// How long a test waits for the mount to connect or send.
    const LIMIT: Duration = Duration::from_secs(10);
    /// How often an `Auto` connection sends a cursor: faster than the server's 250 ms.
    const HEARTBEAT: Duration = Duration::from_millis(100);

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum Script {
        /// The test sends everything, `hello` included.
        Manual,
        /// `hello` first, then a cursor every `HEARTBEAT`, and every subscribe confirmed.
        Auto,
    }

    pub fn hello(cursor: &str) -> ServerMessage {
        ServerMessage::Hello {
            cursor: cursor.to_owned(),
            max_folders: 2_000,
            idle_secs: 20,
        }
    }

    pub fn cursor(cursor: &str) -> ServerMessage {
        ServerMessage::Cursor {
            cursor: cursor.to_owned(),
            age_ms: 0,
        }
    }

    pub struct FakeFeed {
        url: String,
        connections: mpsc::UnboundedReceiver<FakeConnection>,
        refuse: Arc<AtomicBool>,
    }

    impl FakeFeed {
        pub async fn start(script: Script) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let (sender, connections) = mpsc::unbounded_channel();
            let refuse = Arc::new(AtomicBool::new(false));
            let refusing = Arc::clone(&refuse);
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    if refusing.load(Ordering::Relaxed) {
                        continue;
                    }
                    let opened_at = Instant::now();
                    let Ok(socket) = tokio_tungstenite::accept_async(stream).await else {
                        continue;
                    };
                    let _ = sender.send(FakeConnection::serve(socket, script, opened_at));
                }
            });
            Self {
                url,
                connections,
                refuse,
            }
        }

        pub fn opener(&self) -> OpenFeed {
            let client = Client::new(self.url.clone(), Auth::open("fake")).unwrap();
            Arc::new(move || {
                let client = client.clone();
                Box::pin(async move { client.open_feed().await })
            })
        }

        pub async fn next_connection(&mut self) -> FakeConnection {
            self.next_connection_within(LIMIT)
                .await
                .expect("the mount connects")
        }

        /// The mount's next connection, if it comes within `within`.
        pub async fn next_connection_within(&mut self, within: Duration) -> Option<FakeConnection> {
            tokio::time::timeout(within, self.connections.recv())
                .await
                .ok()
                .map(|connection| connection.expect("the fake feed runs"))
        }

        /// Every later connection is dropped as it arrives.
        pub fn refuse_new(&self) {
            self.refuse.store(true, Ordering::Relaxed);
        }
    }

    enum Out {
        Message(ServerMessage),
        Text(String),
        Close(u16),
        Drop,
        /// Stop reading the socket, so no ping is answered, and keep it open (a half-open
        /// connection).
        GoSilent,
    }

    pub struct FakeConnection {
        pub opened_at: Instant,
        out: mpsc::UnboundedSender<Out>,
        received: mpsc::UnboundedReceiver<MountMessage>,
        closed: Option<oneshot::Receiver<Option<u16>>>,
    }

    impl FakeConnection {
        fn serve(
            socket: WebSocketStream<TcpStream>,
            script: Script,
            opened_at: Instant,
        ) -> FakeConnection {
            let (out, mut outgoing) = mpsc::unbounded_channel();
            let (received_sender, received) = mpsc::unbounded_channel();
            let (closed_sender, closed) = oneshot::channel();
            tokio::spawn(async move {
                let mut socket = socket;
                let auto = script == Script::Auto;
                let mut heartbeat = tokio::time::interval(HEARTBEAT);
                let mut cursors = 0_u64;
                let mut closed_sender = Some(closed_sender);
                let mut silent = false;
                if auto {
                    let _ = socket.send(text(&hello("c0"))).await;
                }
                loop {
                    tokio::select! {
                        frame = socket.next(), if !silent => match frame {
                            Some(Ok(Message::Text(frame))) => {
                                let message: MountMessage =
                                    serde_json::from_str(frame.as_str()).unwrap();
                                if let (true, MountMessage::Subscribe { folders, .. }) =
                                    (auto, &message)
                                {
                                    let confirmed = ServerMessage::Confirmed {
                                        folders: folders.clone(),
                                        refused: vec![],
                                    };
                                    let _ = socket.send(text(&confirmed)).await;
                                }
                                let _ = received_sender.send(message);
                            }
                            Some(Ok(Message::Close(frame))) => {
                                let code = frame.map(|frame| u16::from(frame.code));
                                if let Some(sender) = closed_sender.take() {
                                    let _ = sender.send(code);
                                }
                            }
                            Some(Ok(_)) => {}
                            Some(Err(_)) | None => break,
                        },
                        out = outgoing.recv() => match out {
                            Some(Out::Message(message)) => {
                                let _ = socket.send(text(&message)).await;
                            }
                            Some(Out::Text(raw)) => {
                                let _ = socket.send(Message::text(raw)).await;
                            }
                            Some(Out::Close(code)) => {
                                // Sent as a frame, so the read below sees the mount's reply.
                                let frame = CloseFrame { code: code.into(), reason: "".into() };
                                let _ = socket.send(Message::Close(Some(frame))).await;
                            }
                            Some(Out::GoSilent) => silent = true,
                            Some(Out::Drop) | None => break,
                        },
                        _ = heartbeat.tick(), if auto => {
                            cursors += 1;
                            let _ = socket.send(text(&cursor(&format!("c{cursors}")))).await;
                        }
                    }
                }
            });
            FakeConnection {
                opened_at,
                out,
                received,
                closed: Some(closed),
            }
        }

        pub fn send(&mut self, message: ServerMessage) {
            let _ = self.out.send(Out::Message(message));
        }

        pub fn send_text(&mut self, raw: &str) {
            let _ = self.out.send(Out::Text(raw.to_owned()));
        }

        pub fn close(&mut self, code: u16) {
            let _ = self.out.send(Out::Close(code));
        }

        pub fn go_silent(&mut self) {
            let _ = self.out.send(Out::GoSilent);
        }

        /// The socket goes with no close frame (a lost connection).
        pub fn drop_connection(&mut self) {
            let _ = self.out.send(Out::Drop);
        }

        /// The close code the mount sent, once it closes.
        pub async fn closed_with(&mut self) -> Option<u16> {
            let closed = self.closed.take().expect("asked once");
            tokio::time::timeout(LIMIT, closed)
                .await
                .expect("the mount closes the feed")
                .unwrap_or(None)
        }

        /// The `subscribe` messages the mount sends until they name every folder of `folders`.
        pub async fn subscribed_until(&mut self, folders: &[FsPath]) -> Vec<(String, Vec<FsPath>)> {
            let mut wanted: BTreeSet<&FsPath> = folders.iter().collect();
            let mut subscribes = Vec::new();
            while !wanted.is_empty() {
                let message = tokio::time::timeout(LIMIT, self.received.recv())
                    .await
                    .expect("the mount subscribes")
                    .expect("the connection is open");
                if let MountMessage::Subscribe { folders, cursor } = message {
                    for folder in &folders {
                        wanted.remove(folder);
                    }
                    subscribes.push((cursor, folders));
                }
            }
            subscribes
        }
    }

    fn text(message: &ServerMessage) -> Message {
        Message::text(serde_json::to_string(message).unwrap())
    }
}

/// Moving a file with its own ACL over another one with its own ACL gives it the replaced
/// file's. A caller who could read only the moved file still learns that its old name is gone.
#[tokio::test]
async fn a_file_moved_over_one_the_caller_cannot_read_leaves_its_old_folder() {
    let h = Harness::as_user("bob").await;
    h.put("/p/draft", "new").await;
    h.put("/q/report", "old").await;
    h.server.restrict("/p/draft", "bob").await;
    h.server.restrict("/q/report", "alice").await;
    let _feed = h.core.start_feed();
    wait_connected(&h).await;
    let folder = h.ino("/p").await;
    assert!(is_found(&lookup(&h, folder, "draft").await));
    wait_confirmed(&h, "/p").await;

    h.server
        .client()
        .move_path(&p("/p/draft"), &p("/q/report"), true)
        .await
        .unwrap();
    wait_for("the old name to go", FEED_LIMIT, async || {
        is_missing(&lookup(&h, folder, "draft").await)
    })
    .await;
}

/// The entries of a file with its own ACL go with the file, so no line about it reaches the
/// callers who could read it: they learn of the delete by listing the folder again.
#[tokio::test]
async fn a_deleted_file_with_its_own_acl_leaves_its_folder() {
    let h = Harness::as_user("bob").await;
    h.put("/p/draft", "x").await;
    h.put("/p/other", "x").await;
    h.server.restrict("/p/draft", "bob").await;
    let _feed = h.core.start_feed();
    wait_connected(&h).await;
    let folder = h.ino("/p").await;
    assert!(is_found(&lookup(&h, folder, "draft").await));
    wait_confirmed(&h, "/p").await;

    h.server.client().delete(&p("/p/draft")).await.unwrap();
    wait_for("the deleted file to go", FEED_LIMIT, async || {
        is_missing(&lookup(&h, folder, "draft").await)
    })
    .await;

    // Renamed over a file in another folder, where nothing tells this folder of it.
    h.put("/p/draft", "x").await;
    h.put("/q/f", "x").await;
    h.server.restrict("/p/draft", "bob").await;
    h.server.restrict("/q/f", "bob").await;
    wait_for("the new file to show", FEED_LIMIT, async || {
        is_found(&lookup(&h, folder, "draft").await)
    })
    .await;
    wait_confirmed(&h, "/p").await;
    let client = h.server.client();
    client
        .move_path(&p("/p/draft"), &p("/q/f"), true)
        .await
        .unwrap();
    wait_for("the renamed file to go", FEED_LIMIT, async || {
        is_missing(&lookup(&h, folder, "draft").await)
    })
    .await;
}

/// How often the kernel was told to drop the name `name` in `folder`.
fn name_drops(h: &Harness, folder: Ino, name: &str) -> usize {
    let entries = h.notifier.invalidated_entries();
    entries
        .iter()
        .filter(|(parent, dropped)| *parent == folder && dropped.to_str() == Some(name))
        .count()
}

/// Waits until the feed task refreshed the attributes of `ino` more than `before` times: the
/// last kernel call of a line about it.
async fn wait_refreshed(h: &Harness, ino: Ino, before: usize) {
    wait_for("the folder's line", FEED_LIMIT, async || {
        refreshes(h, ino) > before
    })
    .await;
}

fn refreshes(h: &Harness, ino: Ino) -> usize {
    let inodes = h.notifier.invalidated_inodes();
    inodes.iter().filter(|refreshed| **refreshed == ino).count()
}

/// A program stands in a folder this mount made. Its first file puts the folder on the server
/// and its last file's delete takes it off again; the mount shows the folder all along. Linux
/// reports a folder whose name was dropped as deleted to whoever stands in it, so the lines
/// about it drop no name.
#[tokio::test]
async fn the_kernel_keeps_the_name_of_a_folder_made_filled_and_emptied_here() {
    let (h, _feed) = feed_mount().await;
    h.put("/p/seed", "x").await;
    let parent = h.ino("/p").await;
    h.names_in(parent).await;
    wait_confirmed(&h, "/p").await;
    let made = h.core.mkdir(parent, "made").await.unwrap().attr.ino;

    h.write_file("/p/made/a", b"x").await.unwrap();
    h.settle().await;
    wait_refreshed(&h, made, 0).await;
    assert_eq!(name_drops(&h, parent, "made"), 0, "after the first file");

    let before = refreshes(&h, made);
    h.core.unlink(made, "a").await.unwrap();
    h.settle().await;
    wait_refreshed(&h, made, before).await;
    assert_eq!(name_drops(&h, parent, "made"), 0, "after the last file");
    assert_eq!(h.ino("/p/made").await, made);
}

/// A folder deleted elsewhere goes, and one made again shows although the kernel remembers
/// that the name was not found.
#[tokio::test]
async fn the_kernel_drops_the_name_of_a_folder_deleted_or_made_again_elsewhere() {
    let (h, _feed) = feed_mount().await;
    h.put("/p/seed", "x").await;
    h.put("/p/d/f", "x").await;
    let parent = h.ino("/p").await;
    h.names_in(parent).await;
    h.ino("/p/d").await;
    wait_confirmed(&h, "/p").await;

    h.server.client().delete(&p("/p/d/f")).await.unwrap();
    wait_for("the deleted folder's name to go", FEED_LIMIT, async || {
        name_drops(&h, parent, "d") == 1
    })
    .await;
    assert!(is_missing(&lookup(&h, parent, "d").await));

    h.put("/p/d/f", "x").await;
    wait_for("the \"not found\" to go", FEED_LIMIT, async || {
        name_drops(&h, parent, "d") == 2
    })
    .await;
    assert!(is_found(&lookup(&h, parent, "d").await));
}
