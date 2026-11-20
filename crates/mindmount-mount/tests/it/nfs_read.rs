//! Spec "The adapter" (macOS mount): the NFS backend's reading side, driven through the
//! `NFSFileSystem` trait as the vendored server's handlers call it.
use crate::common;

use std::collections::HashSet;
use std::time::Duration;

use common::{Harness, PAST_DEFAULT_FRESHNESS, PAST_FRESHNESS, p, short_freshness};
use mindmount_mount::attr::{Ino, ROOT_INO, STATUS_FILE_INO};
use mindmount_mount::feed::FeedTask;
use mindmount_mount::nfs::NfsMount;
use mindmount_mount::nfs::attrs::fattr_of;
use mindmount_mount::nfs::server::nfs::{cookieverf3, fileid3, ftype3, nfsstat3};
use mindmount_mount::nfs::server::vfs::{CreateHow, NFSFileSystem, VFSCapabilities};
use mindmount_mount::{DEFAULT_NFS_SAVE_IDLE, Lookup, MountConfig};

const MIB: usize = 1024 * 1024;
/// Files in the folder the paging tests list: many pages of `PAGE`.
const BIG_FOLDER_FILES: usize = 2_500;
const PAGE: usize = 100;
/// What a cut reply keeps of each page in `nfs_listing_survives_short_replies`.
const KEPT_OF_A_CUT_REPLY: usize = 7;
/// The idle time of the tests that wait for a listing snapshot to expire.
const SHORT_IDLE: Duration = Duration::from_millis(100);
const PAST_SHORT_IDLE: Duration = Duration::from_millis(400);

fn nfs_mount(h: &Harness) -> NfsMount {
    NfsMount::new(h.core.clone(), DEFAULT_NFS_SAVE_IDLE)
}

async fn lookup_path(mount: &NfsMount, path: &str) -> fileid3 {
    let mut id = mount.root_dir();
    for name in p(path).segments() {
        id = mount.lookup(id, &name.as_bytes().into()).await.unwrap();
    }
    id
}

fn file_names(count: usize) -> Vec<String> {
    (0..count).map(|index| format!("f{index:05}.txt")).collect()
}

async fn seed_big_folder(h: &Harness) -> Vec<String> {
    let names = file_names(BIG_FOLDER_FILES);
    let files = names
        .iter()
        .map(|name| (p(&format!("/big/{name}")), "x".to_owned()))
        .collect();
    h.put_many(files).await;
    names
}

/// One page as the client keeps it: names, the last cookie and the verifier to send back.
struct Page {
    names: Vec<String>,
    last_cookie: u64,
    verifier: cookieverf3,
    end: bool,
}

async fn page(mount: &NfsMount, dir: fileid3, cookie: u64, verifier: cookieverf3) -> Page {
    let result = mount.readdir(dir, cookie, verifier, PAGE).await.unwrap();
    Page {
        names: result
            .entries
            .iter()
            .map(|entry| String::from_utf8(entry.name.0.clone()).unwrap())
            .collect(),
        last_cookie: result.entries.last().map_or(cookie, |entry| entry.cookie),
        verifier: result.verifier,
        end: result.end,
    }
}

/// Pages the whole listing from `cookie` on, each call resuming at the last cookie.
async fn list_from(
    mount: &NfsMount,
    dir: fileid3,
    mut cookie: u64,
    mut verifier: cookieverf3,
) -> Vec<String> {
    let mut names = Vec::new();
    loop {
        let page = page(mount, dir, cookie, verifier).await;
        names.extend(page.names);
        if page.end {
            return names;
        }
        cookie = page.last_cookie;
        verifier = page.verifier;
    }
}

fn assert_each_once(listed: &[String], expected: &[String]) {
    let unique: HashSet<&String> = listed.iter().collect();
    assert_eq!(unique.len(), listed.len(), "no name is listed twice");
    let mut sorted = listed.to_vec();
    sorted.sort();
    let mut wanted = expected.to_vec();
    wanted.sort();
    assert_eq!(sorted, wanted);
}

fn with_dots(names: &[String]) -> Vec<String> {
    let mut all = vec![".".to_owned(), "..".to_owned()];
    all.extend(names.iter().cloned());
    all
}

async fn read_all(mount: &NfsMount, id: fileid3, chunk: u32) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let mut reads = 0;
    loop {
        let (bytes, eof) = mount.read(id, out.len() as u64, chunk).await.unwrap();
        reads += 1;
        out.extend_from_slice(&bytes);
        if eof {
            return (out, reads);
        }
    }
}

#[tokio::test]
async fn nfs_lookup_and_getattr_match_the_core() {
    let h = Harness::nfs().await;
    h.put("/docs/a.md", "hello").await;
    let mount = nfs_mount(&h);
    assert_eq!(mount.root_dir(), ROOT_INO.0);

    let id = lookup_path(&mount, "/docs/a.md").await;
    let ino = h.ino("/docs/a.md").await;
    assert_eq!(id, ino.0, "the file id is the core's inode number");
    let attr = mount.getattr(id).await.unwrap();
    let core_attr = h.core.getattr(ino).await.unwrap().attr;
    let expected = fattr_of(&core_attr);
    assert_eq!(attr.fileid, id);
    assert_eq!(attr.size, 5);
    assert_eq!(attr.mode, expected.mode);
    assert_eq!(attr.nlink, 1);
    assert_eq!((attr.uid, attr.gid), (expected.uid, expected.gid));
    assert_eq!(attr.mtime.seconds, expected.mtime.seconds);
    assert!(matches!(attr.ftype, ftype3::NF3REG));

    let docs = lookup_path(&mount, "/docs").await;
    let folder = mount.getattr(docs).await.unwrap();
    assert!(matches!(folder.ftype, ftype3::NF3DIR));
    assert_eq!(folder.nlink, 2);
    assert_eq!(mount.lookup(docs, &b".".as_slice().into()).await, Ok(docs));
    assert_eq!(
        mount.lookup(docs, &b"..".as_slice().into()).await,
        Ok(ROOT_INO.0)
    );
    assert_eq!(
        mount.lookup(docs, &b"missing".as_slice().into()).await,
        Err(nfsstat3::NFS3ERR_NOENT)
    );
    assert_eq!(
        mount.lookup(id, &b"x".as_slice().into()).await,
        Err(nfsstat3::NFS3ERR_NOTDIR)
    );
}

#[tokio::test]
async fn nfs_listing_larger_than_a_page_is_complete() {
    let h = Harness::nfs().await;
    let names = seed_big_folder(&h).await;
    let mount = nfs_mount(&h);
    let big = lookup_path(&mount, "/big").await;

    let first = page(&mount, big, 0, cookieverf3::default()).await;
    assert_ne!(
        first.verifier,
        cookieverf3::default(),
        "a listing gets a verifier"
    );
    assert_eq!(&first.names[..2], [".", ".."]);
    let listed = list_from(&mount, big, 0, cookieverf3::default()).await;
    assert_each_once(&listed, &with_dots(&names));
}

#[tokio::test]
async fn nfs_listing_survives_short_replies() {
    let h = Harness::nfs().await;
    let names = seed_big_folder(&h).await;
    let mount = nfs_mount(&h);
    let big = lookup_path(&mount, "/big").await;

    let mut listed = Vec::new();
    let (mut cookie, mut verifier) = (0, cookieverf3::default());
    loop {
        let result = mount.readdir(big, cookie, verifier, PAGE).await.unwrap();
        let kept = result.entries.len().min(KEPT_OF_A_CUT_REPLY);
        let cut = kept < result.entries.len();
        for entry in &result.entries[..kept] {
            listed.push(String::from_utf8(entry.name.0.clone()).unwrap());
        }
        if result.end && !cut {
            break;
        }
        cookie = result.entries[kept - 1].cookie;
        verifier = result.verifier;
    }
    assert_each_once(&listed, &with_dots(&names));
}

#[tokio::test]
async fn nfs_two_listings_of_one_folder_do_not_mix() {
    let h = Harness::nfs().await;
    let names = file_names(250);
    h.put_many(
        names
            .iter()
            .map(|name| (p(&format!("/two/{name}")), "x".to_owned()))
            .collect(),
    )
    .await;
    let mount = nfs_mount(&h);
    let two = lookup_path(&mount, "/two").await;

    let first_a = page(&mount, two, 0, cookieverf3::default()).await;
    h.write_file("/two/a-new.txt", b"new").await.unwrap();
    let first_b = page(&mount, two, 0, cookieverf3::default()).await;
    assert_ne!(first_a.verifier, first_b.verifier);

    let mut listing_a = first_a.names;
    listing_a.extend(list_from(&mount, two, first_a.last_cookie, first_a.verifier).await);
    let mut listing_b = first_b.names;
    listing_b.extend(list_from(&mount, two, first_b.last_cookie, first_b.verifier).await);

    assert_each_once(&listing_a, &with_dots(&names));
    let mut with_new = names.clone();
    with_new.push("a-new.txt".to_owned());
    assert_each_once(&listing_b, &with_dots(&with_new));
}

/// The handler cuts a page by bytes, so the page that reached the end may arrive cut and the
/// client resumes inside it: that resume uses the same snapshot, even after a change.
#[tokio::test]
async fn nfs_listing_keeps_its_snapshot_through_a_cut_last_page() {
    let h = Harness::nfs().await;
    let names = seed_big_folder(&h).await;
    let mount = nfs_mount(&h);
    let big = lookup_path(&mount, "/big").await;

    let mut listed = Vec::new();
    let (mut cookie, mut verifier) = (0, cookieverf3::default());
    let mut changed = false;
    loop {
        let result = mount.readdir(big, cookie, verifier, PAGE).await.unwrap();
        let kept = result.entries.len().min(KEPT_OF_A_CUT_REPLY);
        let cut = kept < result.entries.len();
        for entry in &result.entries[..kept] {
            listed.push(String::from_utf8(entry.name.0.clone()).unwrap());
        }
        if result.end && !cut {
            break;
        }
        if result.end && !changed {
            // Sorts first: a fresh snapshot would shift every offset by one.
            h.write_file("/big/a-new.txt", b"new").await.unwrap();
            changed = true;
        }
        cookie = result.entries[kept - 1].cookie;
        verifier = result.verifier;
    }
    assert!(changed, "a page that reached the end arrived cut");
    assert_each_once(&listed, &with_dots(&names));
}

#[tokio::test]
async fn nfs_listing_resumes_after_its_snapshot_expired() {
    let h = Harness::nfs().await;
    let names = seed_big_folder(&h).await;
    let mount = NfsMount::new(h.core.clone(), SHORT_IDLE);
    let big = lookup_path(&mount, "/big").await;

    let first = page(&mount, big, 0, cookieverf3::default()).await;
    tokio::time::sleep(PAST_SHORT_IDLE).await;
    let second = page(&mount, big, first.last_cookie, first.verifier).await;
    assert_ne!(
        second.verifier, first.verifier,
        "a fresh snapshot, a new verifier"
    );
    let mut listed = first.names;
    listed.extend(second.names);
    listed.extend(list_from(&mount, big, second.last_cookie, second.verifier).await);
    assert_each_once(&listed, &with_dots(&names));
}

#[tokio::test]
async fn nfs_listing_resumes_after_its_cookie_entry_was_deleted() {
    let h = Harness::nfs().await;
    let names = seed_big_folder(&h).await;
    let mount = nfs_mount(&h);
    let big = lookup_path(&mount, "/big").await;

    let first = page(&mount, big, 0, cookieverf3::default()).await;
    let last_name = first.names.last().unwrap().clone();
    h.core
        .unlink(h.ino("/big").await, &last_name)
        .await
        .unwrap();
    let mut listed = first.names;
    listed.extend(list_from(&mount, big, first.last_cookie, first.verifier).await);
    assert_each_once(&listed, &with_dots(&names));
}

#[tokio::test]
async fn nfs_read_session_returns_new_bytes_after_a_change_elsewhere() {
    let h = Harness::nfs_with(short_freshness).await;
    h.put("/notes.txt", "first").await;
    let mount = nfs_mount(&h);
    let id = lookup_path(&mount, "/notes.txt").await;
    assert_eq!(
        mount.read(id, 0, 4096).await.unwrap(),
        (b"first".to_vec(), true)
    );

    h.put("/notes.txt", "second version").await;
    tokio::time::sleep(PAST_FRESHNESS).await;
    assert_eq!(
        mount.read(id, 0, 4096).await.unwrap(),
        (b"second version".to_vec(), true)
    );
    assert_eq!(
        mount.sessions().read_count(),
        2,
        "reopened once, on the change"
    );
}

#[tokio::test]
async fn nfs_sequential_read_of_a_large_file_keeps_one_session() {
    let large = |config: &mut MountConfig| config.whole_file_max_bytes = MIB as u64;
    let h = Harness::nfs_with(large).await;
    let data = crate::read_large::pattern(4 * MIB, 0);
    h.put("/big.bin", data.clone()).await;
    let mount = nfs_mount(&h);
    let id = lookup_path(&mount, "/big.bin").await;

    let (read, reads) = read_all(&mount, id, 128 * 1024).await;
    assert_eq!(read, data);
    assert!(reads > 30, "many READs: {reads}");
    assert_eq!(mount.sessions().read_count(), 1);
}

#[tokio::test]
async fn nfs_status_file_size_matches_its_bytes() {
    let h = Harness::nfs().await;
    let mount = nfs_mount(&h);
    let size = mount.getattr(STATUS_FILE_INO.0).await.unwrap().size;
    // A request changes the status file's request counts between GETATTR and READ.
    assert!(matches!(
        h.core.lookup(ROOT_INO, "missing").await.unwrap(),
        Lookup::NotFound { .. }
    ));
    let (bytes, eof) = mount.read(STATUS_FILE_INO.0, 0, 1 << 20).await.unwrap();
    assert!(eof);
    assert_eq!(bytes.len() as u64, size);
    assert!(String::from_utf8(bytes).unwrap().starts_with("server: "));
}

/// The server asks for attributes before every `READ`: a file read in several `READ`s is one
/// rendering, whatever changes meanwhile, and the next pass renders anew.
#[tokio::test]
async fn nfs_virtual_file_read_in_parts_is_one_rendering() {
    const PART: u32 = 64;
    let h = Harness::nfs().await;
    let mount = nfs_mount(&h);
    let size = mount.getattr(STATUS_FILE_INO.0).await.unwrap().size;
    let mut text = Vec::new();
    loop {
        // As the vendored READ handler does: attributes, then the bytes.
        let attr = mount.getattr(STATUS_FILE_INO.0).await.unwrap();
        assert_eq!(attr.size, size, "one rendering through the pass");
        let (bytes, eof) = mount
            .read(STATUS_FILE_INO.0, text.len() as u64, PART)
            .await
            .unwrap();
        text.extend_from_slice(&bytes);
        // A request between READs changes the status file's request counts.
        let _ = h.core.lookup(ROOT_INO, "missing").await.unwrap();
        if eof {
            break;
        }
    }
    assert_eq!(text.len() as u64, size);
    let next_pass = mount.getattr(STATUS_FILE_INO.0).await.unwrap().size;
    let (fresh, _) = mount.read(STATUS_FILE_INO.0, 0, 1 << 20).await.unwrap();
    assert_eq!(fresh.len() as u64, next_pass);
    assert_ne!(fresh, text, "a finished pass renders anew");
}

#[tokio::test]
async fn nfs_unknown_file_id_is_stale() {
    let h = Harness::nfs().await;
    let mount = nfs_mount(&h);
    let unknown: fileid3 = 999_999;
    let stale = Err(nfsstat3::NFS3ERR_STALE);
    assert_eq!(mount.getattr(unknown).await.map(|_| ()), stale);
    assert_eq!(mount.read(unknown, 0, 10).await.map(|_| ()), stale);
    assert_eq!(
        mount.lookup(unknown, &b"x".as_slice().into()).await,
        Err(nfsstat3::NFS3ERR_STALE)
    );
    assert_eq!(
        mount
            .readdir(unknown, 0, cookieverf3::default(), PAGE)
            .await
            .map(|_| ()),
        stale
    );
}

#[tokio::test]
async fn nfs_removed_file_id_is_stale() {
    let h = Harness::nfs_with(short_freshness).await;
    h.put("/gone.txt", "bye").await;
    h.put("/elsewhere.txt", "bye").await;
    let mount = nfs_mount(&h);
    let gone = lookup_path(&mount, "/gone.txt").await;
    let elsewhere = lookup_path(&mount, "/elsewhere.txt").await;
    assert_eq!(
        mount.read(gone, 0, 10).await.unwrap(),
        (b"bye".to_vec(), true)
    );

    h.core.unlink(ROOT_INO, "gone.txt").await.unwrap();
    let stale = Err(nfsstat3::NFS3ERR_STALE);
    assert_eq!(mount.getattr(gone).await.map(|_| ()), stale);
    assert_eq!(mount.read(gone, 0, 10).await.map(|_| ()), stale);

    assert_eq!(
        mount.read(elsewhere, 0, 10).await.unwrap(),
        (b"bye".to_vec(), true)
    );
    h.api().delete(&p("/elsewhere.txt")).await.unwrap();
    tokio::time::sleep(PAST_FRESHNESS).await;
    assert_eq!(mount.read(elsewhere, 0, 10).await.map(|_| ()), stale);
    assert_eq!(mount.getattr(elsewhere).await.map(|_| ()), stale);
    assert!(
        !mount.sessions().has_slot(Ino(elsewhere)),
        "a failed session leaves no slot"
    );
}

#[tokio::test]
async fn nfs_read_only_mount_reports_read_only_capabilities() {
    let read_only = Harness::nfs_with(|config| config.read_only = true).await;
    assert!(matches!(
        nfs_mount(&read_only).capabilities(),
        VFSCapabilities::ReadOnly
    ));
    let writable = Harness::nfs().await;
    assert!(matches!(
        nfs_mount(&writable).capabilities(),
        VFSCapabilities::ReadWrite
    ));
}

/// Past one whole-second tick of a folder's time.
const PAST_A_FOLDER_TICK: Duration = Duration::from_millis(1_100);
/// How long a test waits for the feed to do what it must before it fails.
const FEED_LIMIT: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(20);

async fn wait_for(what: &str, mut ready: impl AsyncFnMut() -> bool) {
    let deadline = std::time::Instant::now() + FEED_LIMIT;
    while !ready().await {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(POLL).await;
    }
}

/// An NFS mount whose feed vouches for `/p` (which holds `/p/a`), and `/p`'s file id.
async fn vouched_folder() -> (Harness, FeedTask, NfsMount, fileid3) {
    let h = Harness::nfs().await;
    h.put("/p/a", "x").await;
    let feed = h.core.start_feed();
    let mount = nfs_mount(&h);
    let folder = lookup_path(&mount, "/p").await;
    lookup_path(&mount, "/p/a").await;
    wait_for("the feed to vouch for /p", async || {
        h.core.feed_vouch_for_folder(Ino(folder)).is_some()
    })
    .await;
    (h, feed, mount, folder)
}

async fn folder_time(mount: &NfsMount, folder: fileid3) -> (u32, u32) {
    let time = mount.getattr(folder).await.unwrap().mtime;
    (time.seconds, time.nseconds)
}

/// Spec "What the client caches": the NFS client drops a folder's names, its "not found"
/// answers and its listing only when the folder's modification time changes. While the feed
/// does not vouch for a folder (here it never starts), the folder's time moves every second,
/// so the client asks again; a file's stays its own.
#[tokio::test]
async fn nfs_folder_time_moves_every_second_while_the_feed_does_not_vouch() {
    let h = Harness::nfs().await;
    h.put("/docs/a.md", "hello").await;
    let mount = nfs_mount(&h);
    let docs = lookup_path(&mount, "/docs").await;
    let file = lookup_path(&mount, "/docs/a.md").await;

    let folder_before = mount.getattr(docs).await.unwrap().mtime;
    let root_before = mount.getattr(ROOT_INO.0).await.unwrap().mtime;
    let file_before = mount.getattr(file).await.unwrap().mtime;
    tokio::time::sleep(PAST_A_FOLDER_TICK).await;
    let folder_after = mount.getattr(docs).await.unwrap().mtime;
    let root_after = mount.getattr(ROOT_INO.0).await.unwrap().mtime;
    let file_after = mount.getattr(file).await.unwrap().mtime;

    assert!(
        folder_after.seconds > folder_before.seconds,
        "the folder's time moved"
    );
    assert!(
        root_after.seconds > root_before.seconds,
        "the root's time moved"
    );
    assert_eq!(
        (file_after.seconds, file_after.nseconds),
        (file_before.seconds, file_before.nseconds),
        "a file keeps its own time"
    );
}

/// A folder the feed vouches for keeps its time while nothing changes, so `tar`, `make`,
/// `find -newer` and polling watchers see no change that did not happen.
#[tokio::test]
async fn nfs_folder_time_stays_put_while_nothing_changes() {
    let (h, _feed, mount, folder) = vouched_folder().await;
    let before = folder_time(&mount, folder).await;
    tokio::time::sleep(PAST_A_FOLDER_TICK).await;
    assert!(h.core.feed_vouch_for_folder(Ino(folder)).is_some());
    assert_eq!(folder_time(&mount, folder).await, before);
}

/// This mount's own create in a vouched folder moves its time.
#[tokio::test]
async fn nfs_folder_time_moves_on_a_local_create() {
    let (_h, _feed, mount, folder) = vouched_folder().await;
    let before = folder_time(&mount, folder).await;
    mount
        .create(
            folder,
            &b"new.txt".as_slice().into(),
            CreateHow::Unchecked(Default::default()),
        )
        .await
        .unwrap();
    assert_ne!(folder_time(&mount, folder).await, before);
}

/// The Linux e2e found a name looked up once before it was made through the API never
/// showing: the client kept its "not found" while the folder's time stayed put. A feed line
/// for the new name moves the folder's time, and the name then answers.
#[tokio::test]
async fn nfs_folder_time_moves_on_a_feed_event_and_the_missed_name_shows() {
    let (h, _feed, mount, folder) = vouched_folder().await;
    let missed = b"made-elsewhere.txt".as_slice().into();
    assert_eq!(
        mount.lookup(folder, &missed).await,
        Err(nfsstat3::NFS3ERR_NOENT)
    );
    let before = folder_time(&mount, folder).await;

    h.put("/p/made-elsewhere.txt", "hi").await;
    wait_for("the folder's time to move", async || {
        folder_time(&mount, folder).await != before
    })
    .await;
    assert!(mount.lookup(folder, &missed).await.is_ok());
}

/// A fresh listing whose names differ from what the mount had moves the folder's change
/// time; one that lists the same names does not.
#[tokio::test]
async fn nfs_folder_time_moves_when_a_fresh_listing_differs() {
    let h = Harness::nfs().await;
    h.put("/p/a", "x").await;
    let mount = nfs_mount(&h);
    let folder = lookup_path(&mount, "/p").await;
    list_from(&mount, folder, 0, cookieverf3::default()).await;
    let listed = h.core.names_changed_at(Ino(folder));

    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    list_from(&mount, folder, 0, cookieverf3::default()).await;
    assert_eq!(
        h.core.names_changed_at(Ino(folder)),
        listed,
        "the same names"
    );

    h.put("/p/b", "y").await;
    tokio::time::sleep(PAST_DEFAULT_FRESHNESS).await;
    list_from(&mount, folder, 0, cookieverf3::default()).await;
    let changed = h.core.names_changed_at(Ino(folder));
    assert!(changed > listed, "a new name: {changed:?} after {listed:?}");
}

/// A folder renamed here keeps answering a time no earlier than before: its noted changes
/// stay with the old path, and its time is kept by file id.
#[tokio::test]
async fn nfs_folder_time_never_goes_back_after_a_rename() {
    let (h, _feed, mount, folder) = vouched_folder().await;
    h.put("/p/sub/f", "x").await;
    let sub = lookup_path(&mount, "/p/sub").await;
    list_from(&mount, sub, 0, cookieverf3::default()).await;
    wait_for("the feed to vouch for /p/sub", async || {
        h.core.feed_vouch_for_folder(Ino(sub)).is_some()
    })
    .await;
    let before = folder_time(&mount, sub).await;

    mount
        .rename(
            folder,
            &b"sub".as_slice().into(),
            folder,
            &b"moved".as_slice().into(),
        )
        .await
        .unwrap();
    assert!(
        folder_time(&mount, sub).await >= before,
        "right after the rename"
    );
    lookup_path(&mount, "/p/moved/f").await;
    wait_for("the feed to vouch for /p/moved", async || {
        h.core.feed_vouch_for_folder(Ino(sub)).is_some()
    })
    .await;
    assert!(
        folder_time(&mount, sub).await >= before,
        "once vouched at its new path"
    );
}
