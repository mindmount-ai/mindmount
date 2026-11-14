use crate::common;

use std::time::{Duration, Instant};

use common::{Harness, PAST_DEFAULT_FRESHNESS, PAST_FRESHNESS, p, unreachable_core, write_mode};
use mindmount_mount::attr::{ERRORS_FILE_INO, Kind, ROOT_INO, STATUS_DIR_INO};
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;
use mindmount_mount::{Lookup, OpenMode};
use mindmount_proto::api::PrincipalType;

#[tokio::test]
async fn statfs_reports_free_space_without_asking_the_server() {
    let h = Harness::new().await;
    let before = h.counts();
    let stats = h.core.statfs();
    assert!(stats.free_blocks > 0 && stats.free_blocks <= stats.blocks);
    assert!(stats.free_files > 0);
    assert_eq!((stats.block_size, stats.name_max), (4096, 255));
    assert_eq!(h.counts().since(&before).total(), 0);
}

#[tokio::test]
async fn finds_files_folders_and_links() {
    let h = Harness::new().await;
    h.put("/docs/a.md", "hello").await;
    h.server.link("/l", "/docs", false).await;

    let docs = h.core.getattr(h.ino("/docs").await).await.unwrap();
    assert_eq!(docs.attr.kind, Kind::Dir);
    let file = h.core.getattr(h.ino("/docs/a.md").await).await.unwrap();
    assert_eq!(
        (file.attr.kind, file.attr.size, file.attr.uid),
        (Kind::File, 5, 1000)
    );
    assert_eq!(file.ttl, Duration::from_secs(1));
    let link = h.ino("/l").await;
    assert_eq!(h.core.getattr(link).await.unwrap().attr.kind, Kind::Symlink);
    assert_eq!(h.core.readlink(link).await.unwrap(), "docs");
}

#[tokio::test]
async fn metadata_records_are_fresh_for_one_second() {
    let h = Harness::new().await;
    h.put("/a.md", "x").await;
    let ino = h.ino("/a.md").await;
    let before = h.counts();
    h.core.getattr(ino).await.unwrap();
    h.core.lookup(ROOT_INO, "a.md").await.unwrap();
    assert_eq!(
        h.counts().since(&before).total(),
        0,
        "answered from the record"
    );
    tokio::time::sleep(Duration::from_millis(1100)).await;
    h.core.getattr(ino).await.unwrap();
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 1);
}

#[tokio::test]
async fn a_record_read_often_still_expires() {
    let h = Harness::new().await;
    h.put("/a.md", "x").await;
    let ino = h.ino("/a.md").await;
    let before = h.counts();
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(400)).await;
        h.core.getattr(ino).await.unwrap();
    }
    assert!(
        h.counts().since(&before)[RequestKind::Stat] >= 1,
        "reading a record must not refresh its age"
    );
}

#[tokio::test]
async fn only_a_real_404_reports_absence() {
    let h = Harness::new().await;
    assert_eq!(
        h.core.lookup(ROOT_INO, "missing").await.unwrap(),
        Lookup::NotFound {
            cache_for: Duration::from_secs(1)
        }
    );
    let unreachable = unreachable_core();
    assert!(matches!(
        unreachable.core.lookup(ROOT_INO, "a").await,
        Err(Errno::EIO | Errno::ETIMEDOUT)
    ));
}

#[tokio::test]
async fn unwritable_entries_show_read_only_modes() {
    let h = Harness::as_user("alice").await;
    h.server
        .set_acl("/ro", &[(PrincipalType::User, "alice", true, false)])
        .await;
    h.put("/ro/x.md", "x").await;
    assert_eq!(
        h.core.getattr(h.ino("/ro").await).await.unwrap().attr.perm,
        0o555
    );
    assert_eq!(
        h.core
            .getattr(h.ino("/ro/x.md").await)
            .await
            .unwrap()
            .attr
            .perm,
        0o444
    );
}

#[tokio::test]
async fn the_root_option_shows_a_server_subtree() {
    let h = Harness::with_config(|c| c.root = p("/proj")).await;
    h.put("/proj/a.md", "x").await;
    h.put("/outside.md", "x").await;
    assert!(matches!(
        h.core.lookup(ROOT_INO, "a.md").await.unwrap(),
        Lookup::Found(_)
    ));
    assert!(matches!(
        h.core.lookup(ROOT_INO, "outside.md").await.unwrap(),
        Lookup::NotFound { .. }
    ));
}

#[tokio::test]
async fn the_status_folder_hides_a_server_entry_with_its_name() {
    let h = Harness::new().await;
    h.put("/.mindmount/real.txt", "x").await;
    let Lookup::Found(dir) = h.core.lookup(ROOT_INO, ".mindmount").await.unwrap() else {
        panic!()
    };
    assert_eq!(dir.attr.ino, STATUS_DIR_INO);
    let Lookup::Found(errors) = h.core.lookup(STATUS_DIR_INO, "errors").await.unwrap() else {
        panic!()
    };
    assert_eq!(errors.attr.ino, ERRORS_FILE_INO);
    assert!(matches!(
        h.core.lookup(STATUS_DIR_INO, "real.txt").await.unwrap(),
        Lookup::NotFound { .. }
    ));
}

#[tokio::test]
async fn a_file_replaced_by_a_folder_gets_a_new_inode_and_its_handle_keeps_reading() {
    let h = Harness::with_short_freshness().await;
    h.put("/a", "file").await;
    let old_ino = h.ino("/a").await;
    let opened = h.core.open(old_ino, OpenMode::read_only()).await.unwrap();
    assert_eq!(&h.core.read(opened.fh, 0, 16).await.unwrap()[..], b"file");
    h.api().delete(&p("/a")).await.unwrap();
    h.put("/a/inner", "x").await;
    tokio::time::sleep(PAST_FRESHNESS).await;

    let Lookup::Found(entry) = h.core.lookup(ROOT_INO, "a").await.unwrap() else {
        panic!("/a not found");
    };
    assert_eq!(entry.attr.kind, Kind::Dir);
    assert_ne!(entry.attr.ino, old_ino);
    assert_eq!(&h.core.read(opened.fh, 0, 16).await.unwrap()[..], b"file");
    assert_eq!(h.core.getattr(old_ino).await.unwrap().attr.kind, Kind::File);
    h.core.release(opened.fh).await;
}

const SHORT_NEGATIVE_TTL: Duration = Duration::from_millis(300);
/// Far longer than the lookups take, even on a slow box: the note never ends mid-test.
const LONG_NEGATIVE_TTL: Duration = Duration::from_secs(60);

#[tokio::test]
async fn lookups_in_a_new_folder_send_no_stat() {
    let h = Harness::with_config(|c| c.negative_ttl = LONG_NEGATIVE_TTL).await;
    let dir = h.core.mkdir(ROOT_INO, "d").await.unwrap().attr.ino;
    let made = Instant::now();
    let before = h.counts();
    for i in 0..50 {
        let since_mkdir = made.elapsed();
        let answer = h.core.lookup(dir, &format!("new-{i}")).await.unwrap();
        let Lookup::NotFound { cache_for } = answer else {
            panic!("a name nobody has must be not found");
        };
        assert!(!cache_for.is_zero());
        assert!(cache_for <= LONG_NEGATIVE_TTL.saturating_sub(since_mkdir));
    }
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 0);
}

#[tokio::test]
async fn the_note_ends_after_negative_ttl() {
    let h = Harness::with_config(|c| c.negative_ttl = SHORT_NEGATIVE_TTL).await;
    let dir = h.core.mkdir(ROOT_INO, "d").await.unwrap().attr.ino;
    tokio::time::sleep(SHORT_NEGATIVE_TTL + Duration::from_millis(50)).await;
    let before = h.counts();
    assert!(matches!(
        h.core.lookup(dir, "x").await.unwrap(),
        Lookup::NotFound { .. }
    ));
    let sent = h.counts().since(&before);
    assert_eq!(
        (sent[RequestKind::Stat], sent[RequestKind::List]),
        (0, 1),
        "the server is asked: a miss in a folder this mount made lists it"
    );
}

#[tokio::test]
async fn a_listing_ends_the_note() {
    let h = Harness::new().await;
    let dir = h.core.mkdir(ROOT_INO, "d").await.unwrap().attr.ino;
    let fh = h.core.opendir(dir).await.unwrap();
    h.core.releasedir(fh);
    let before = h.counts();
    h.core.lookup(dir, "x").await.unwrap();
    let sent = h.counts().since(&before);
    assert_eq!(
        (sent[RequestKind::Stat], sent[RequestKind::List]),
        (0, 1),
        "the server is asked: a miss in a folder this mount made lists it"
    );
}

#[tokio::test]
async fn a_file_saved_here_is_found() {
    let h = Harness::with_config(|c| c.negative_ttl = SHORT_NEGATIVE_TTL).await;
    let dir = h.core.mkdir(ROOT_INO, "d").await.unwrap().attr.ino;
    h.write_file("/d/a.md", b"hi").await.unwrap();
    assert!(matches!(
        h.core.lookup(dir, "a.md").await.unwrap(),
        Lookup::Found(_)
    ));
    h.settle().await;
    assert!(matches!(
        h.core.lookup(dir, "a.md").await.unwrap(),
        Lookup::Found(_)
    ));
    tokio::time::sleep(SHORT_NEGATIVE_TTL + Duration::from_millis(50)).await;
    assert!(matches!(
        h.core.lookup(dir, "a.md").await.unwrap(),
        Lookup::Found(_)
    ));
}

#[tokio::test]
async fn a_file_moved_in_is_found() {
    let h = Harness::new().await;
    h.put("/src.md", "x").await;
    h.ino("/src.md").await;
    let dir = h.core.mkdir(ROOT_INO, "d").await.unwrap().attr.ino;
    h.core
        .rename(ROOT_INO, "src.md", dir, "moved.md", false)
        .await
        .unwrap();
    let answer = h.core.lookup(dir, "moved.md").await.unwrap();
    assert!(matches!(answer, Lookup::Found(_)), "{answer:?}");
}

#[tokio::test]
async fn the_note_moves_with_the_folder() {
    let h = Harness::new().await;
    let dir = h.core.mkdir(ROOT_INO, "d").await.unwrap().attr.ino;
    h.core
        .rename(ROOT_INO, "d", ROOT_INO, "e", false)
        .await
        .unwrap();
    let before = h.counts();
    for i in 0..10 {
        let answer = h.core.lookup(dir, &format!("n{i}")).await.unwrap();
        assert!(matches!(answer, Lookup::NotFound { .. }));
    }
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 0);
}

#[tokio::test]
async fn mkdir_inside_a_new_folder_sends_no_stat() {
    let h = Harness::new().await;
    let dir = h.core.mkdir(ROOT_INO, "d").await.unwrap().attr.ino;
    let before = h.counts();
    let inner = h.core.mkdir(dir, "e").await.unwrap().attr.ino;
    h.core.mkdir(inner, "f").await.unwrap();
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 0);
}

// Spec "A not found answer is kept for 1 s".

fn is_missing(answer: &Lookup) -> bool {
    matches!(answer, Lookup::NotFound { .. })
}

#[tokio::test]
async fn mkdir_right_after_a_lookup_that_missed_sends_no_second_stat() {
    let h = Harness::new().await;
    let before = h.counts();
    assert!(is_missing(&h.core.lookup(ROOT_INO, "x").await.unwrap()));
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 1);
    let after_lookup = h.counts();
    h.core.mkdir(ROOT_INO, "x").await.unwrap();
    assert_eq!(
        h.counts().since(&after_lookup).total(),
        0,
        "the free-name check uses the kept 404"
    );
}

#[tokio::test]
async fn rename_onto_a_name_just_looked_up_sends_no_stat_for_the_target() {
    let h = Harness::new().await;
    h.put("/src/a", "x").await;
    let src = h.ino("/src").await;
    // Past the listing window, so the lookups below stat instead of listing the folder.
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    assert!(matches!(
        h.core.lookup(src, "a").await.unwrap(),
        Lookup::Found(_)
    ));
    assert!(is_missing(&h.core.lookup(ROOT_INO, "b").await.unwrap()));
    let before = h.counts();
    h.core.rename(src, "a", ROOT_INO, "b", false).await.unwrap();
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], 0);
}

#[tokio::test]
async fn a_name_created_here_after_a_404_is_found() {
    let h = Harness::new().await;
    assert!(is_missing(&h.core.lookup(ROOT_INO, "x").await.unwrap()));
    let (_, opened) = h.core.create(ROOT_INO, "x", write_mode()).await.unwrap();
    h.core
        .write(opened.fh, 0, bytes::Bytes::from_static(b"new"))
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    h.settle().await;
    let answer = h.core.lookup(ROOT_INO, "x").await.unwrap();
    assert!(matches!(answer, Lookup::Found(_)), "{answer:?}");
}

#[tokio::test]
async fn an_absence_ends_after_the_window() {
    let h = Harness::with_short_freshness().await;
    assert!(is_missing(&h.core.lookup(ROOT_INO, "x").await.unwrap()));
    let within = h.counts();
    assert!(is_missing(&h.core.lookup(ROOT_INO, "x").await.unwrap()));
    assert_eq!(
        h.counts().since(&within).total(),
        0,
        "kept within the window"
    );
    tokio::time::sleep(PAST_FRESHNESS).await;
    let after = h.counts();
    assert!(is_missing(&h.core.lookup(ROOT_INO, "x").await.unwrap()));
    assert!(
        h.counts().since(&after).total() > 0,
        "asked again after the window"
    );
}

#[tokio::test]
async fn a_kept_absence_is_cached_by_the_kernel_only_for_the_time_it_has_left() {
    let h = Harness::new().await;
    let negative_ttl = Duration::from_secs(1);
    assert_eq!(
        h.core.lookup(ROOT_INO, "x").await.unwrap(),
        Lookup::NotFound {
            cache_for: negative_ttl
        },
        "a 404 answered just now keeps the whole negative_ttl"
    );
    let aged = Duration::from_millis(300);
    tokio::time::sleep(aged).await;
    let before = h.counts();
    let Lookup::NotFound { cache_for } = h.core.lookup(ROOT_INO, "x").await.unwrap() else {
        panic!("the kept absence must answer not found");
    };
    assert_eq!(
        h.counts().since(&before).total(),
        0,
        "answered from the kept 404"
    );
    assert!(!cache_for.is_zero());
    assert!(
        cache_for <= negative_ttl.saturating_sub(aged),
        "{cache_for:?} must not outlive the kept absence"
    );
}
