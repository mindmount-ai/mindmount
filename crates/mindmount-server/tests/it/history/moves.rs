//! Versions on moves and folder deletes (spec 5): a move version per moved file with its own
//! copy of the content, decided per file by the policy at the source and the destination;
//! a move out ends at its start and stays the newest; a replaced file and a deleted folder's
//! files get delete versions.
//!
//! "spec" names `docs/specs/2026-11-13-file-history.md`; "spec N" is its design section N.

use std::collections::BTreeSet;

use mindmount_proto::api::MoveRequest;

use super::invariant::{self, Model};
use super::policy::{history_off, history_on};
use super::write::{contents, delete, kinds, large, pointer, seed, touch_metadata, versions_at};
use crate::blobs::{chunk_ids, queued};

use crate::common::{self, TestApp, p};
use crate::folders::delete_folder;

/// Moves `from` to `to` as root (replacing a file there when `overwrite`), then checks the
/// invariant.
async fn move_to(app: &TestApp, from: &str, to: &str, overwrite: bool) {
    let request = MoveRequest {
        from: p(from),
        to: p(to),
        overwrite,
        target_if_match: None,
        executable: None,
    };
    let response = app.root().move_path(&request).await;
    let status = response.status();
    assert!(
        status.is_success(),
        "{status} {}",
        response.text().await.unwrap()
    );
    invariant::check(app, None).await;
}

#[tokio::test]
async fn a_read_after_a_rename_resolves_to_the_content_then() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "good").await;
    move_to(&app, "/docs/a.md", "/docs/b.md", false).await;
    seed(&app, "/docs/b.md", "bad").await;

    let before = versions_at(&app, "/docs/a.md").await;
    assert_eq!(kinds(&before), ["create"]);
    let after = versions_at(&app, "/docs/b.md").await;
    assert_eq!(
        kinds(&after),
        ["move", "save"],
        "a save never merges into a move"
    );
    assert_eq!(
        contents(&after),
        [Some(&b"good"[..]), Some(&b"bad"[..])],
        "the move version holds the content at the rename"
    );
    assert_eq!(before[0].superseded_by, Some(after[0].change_id));
    assert_eq!(after[0].superseded_by, Some(after[1].change_id));
}

#[tokio::test]
async fn moving_out_ends_history_and_the_next_save_clears_the_pointer() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 9).await;
    seed(&app, "/docs/a.md", "one").await;
    move_to(&app, "/docs/a.md", "/plain/a.md", false).await;

    let moved = versions_at(&app, "/plain/a.md").await;
    assert_eq!(kinds(&moved), ["move"]);
    let out = &moved[0];
    assert_eq!(
        out.superseded_by,
        Some(out.change_id),
        "ended by its own change"
    );
    assert_eq!(out.window_days, 9, "the source's policy");
    assert_eq!(contents(&moved), [Some(&b"one"[..])]);
    assert_eq!(
        pointer(&app, "/plain/a.md").await,
        Some(out.change_id),
        "it stays the newest, for a resume"
    );

    seed(&app, "/plain/a.md", "two").await;
    assert_eq!(pointer(&app, "/plain/a.md").await, None);
    let after = versions_at(&app, "/plain/a.md").await;
    assert_eq!(after.len(), 1, "no version outside history");
    assert_eq!(after[0].superseded_by, Some(out.change_id));
}

/// The tenant's newest change: the moment right after the last step.
async fn latest(app: &TestApp) -> i64 {
    let tenant = app.tenant_id().await;
    sqlx::query_scalar("SELECT max(id) FROM changes WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(app.owner_pool().await)
        .await
        .unwrap()
}

/// History turned off leaves a file's newest version current (spec 4); a move inside
/// unversioned folders then ends it, file or folder move, so the old path answers nothing
/// for a moment after the move (spec 8: a version answers only while its state held).
#[tokio::test]
async fn a_move_after_history_is_turned_off_ends_the_newest_version() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    seed(&app, "/docs/sub/c.md", "three").await;
    let before = latest(&app).await;
    history_off(&app, "/docs").await;

    move_to(&app, "/docs/a.md", "/docs/b.md", false).await;
    let renamed = latest(&app).await;
    let ended = versions_at(&app, "/docs/a.md").await;
    assert_eq!(ended[0].superseded_by, Some(renamed));
    assert_eq!(pointer(&app, "/docs/b.md").await, None);

    move_to(&app, "/docs/sub", "/docs/other", false).await;
    let moved = latest(&app).await;
    assert_eq!(pointer(&app, "/docs/other/c.md").await, None);

    let mut model = Model::default();
    model.holds("/docs/a.md", before, "one");
    model.ended("/docs/a.md", renamed);
    model.holds("/docs/sub/c.md", renamed, "three");
    model.ended("/docs/sub/c.md", moved);
    invariant::check(&app, Some(&model)).await;
}

#[tokio::test]
async fn moving_in_writes_a_move_version_with_its_own_content() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/plain/a.md", "one").await;
    large(&app, "/plain/big.bin", 1).await;
    move_to(&app, "/plain/a.md", "/docs/a.md", false).await;
    move_to(&app, "/plain/big.bin", "/docs/big.bin", false).await;

    let inline = versions_at(&app, "/docs/a.md").await;
    assert_eq!(kinds(&inline), ["move"]);
    assert_eq!(contents(&inline), [Some(&b"one"[..])]);
    assert_eq!(inline[0].superseded_by, None);
    assert_eq!(pointer(&app, "/docs/a.md").await, Some(inline[0].change_id));

    let ids = chunk_ids(&app, "/docs/big.bin").await;
    let stored = versions_at(&app, "/docs/big.bin").await;
    assert_eq!(kinds(&stored), ["move"]);
    assert_eq!(stored[0].chunk_set(), Some(ids.clone()), "the same chunks");

    delete(&app, "/docs/big.bin").await;
    assert_eq!(
        queued(&app).await,
        ids,
        "queued by the delete, though the move version keeps them"
    );
    common::clock::age(&app, crate::object_queue::PAST_THE_GRACE_MINUTES).await;
    crate::object_queue::delete_pass(&app).await;
    common::bucket::assert_every_chunk_accounted_for(&app).await;
}

#[tokio::test]
async fn a_moved_out_file_whose_folder_turns_on_is_resumed() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    move_to(&app, "/docs/a.md", "/plain/a.md", false).await;
    history_on(&app, "/plain", 30).await;

    let versions = versions_at(&app, "/plain/a.md").await;
    assert_eq!(kinds(&versions), ["move"]);
    assert_eq!(
        versions[0].superseded_by, None,
        "resumed: nothing changed since"
    );
    assert_eq!(
        pointer(&app, "/plain/a.md").await,
        Some(versions[0].change_id)
    );
}

#[tokio::test]
async fn a_moved_out_file_with_a_metadata_change_since_gets_a_baseline() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    move_to(&app, "/docs/a.md", "/plain/a.md", false).await;
    touch_metadata(&app, "/plain/a.md").await;
    history_on(&app, "/plain", 30).await;

    let versions = versions_at(&app, "/plain/a.md").await;
    assert_eq!(kinds(&versions), ["move", "baseline"]);
    assert_eq!(
        versions[0].superseded_by,
        Some(versions[0].change_id),
        "the move out stays ended"
    );
    assert_eq!(contents(&versions)[1], Some(&b"one"[..]));
}

#[tokio::test]
async fn a_folder_move_writes_one_version_per_file_with_its_destination_policy() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/proj/a.md", "a").await;
    history_on(&app, "/proj/keep", 7).await;
    seed(&app, "/proj/keep/b.md", "b").await;
    history_off(&app, "/proj/off").await;
    seed(&app, "/proj/off/c.md", "c").await;
    move_to(&app, "/proj", "/docs/proj", false).await;

    let moved_in = versions_at(&app, "/docs/proj/a.md").await;
    assert_eq!(kinds(&moved_in), ["move"]);
    assert_eq!(moved_in[0].window_days, 30, "the destination's policy");
    let nested = versions_at(&app, "/docs/proj/keep/b.md").await;
    assert_eq!(kinds(&nested), ["move"]);
    assert_eq!(
        nested[0].window_days, 7,
        "the nested anchor moved with the subtree"
    );
    assert!(
        versions_at(&app, "/docs/proj/off/c.md").await.is_empty(),
        "an off anchor keeps its files unversioned"
    );
    assert_eq!(
        kinds(&versions_at(&app, "/proj/keep/b.md").await),
        ["create"]
    );
}

#[tokio::test]
async fn moving_over_a_file_in_a_versioned_folder_is_a_save_of_it() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "a").await;
    large(&app, "/docs/b.bin", 1).await;
    let replaced = chunk_ids(&app, "/docs/b.bin").await;
    large(&app, "/docs/c.bin", 2).await;
    let moved = chunk_ids(&app, "/docs/c.bin").await;

    move_to(&app, "/docs/c.bin", "/docs/b.bin", true).await;
    let versions = versions_at(&app, "/docs/b.bin").await;
    assert_eq!(kinds(&versions), ["create", "save"]);
    assert_eq!(versions[0].chunk_set(), Some(replaced.clone()));
    assert_eq!(versions[1].chunk_set(), Some(moved.clone()));
    assert_eq!(versions[1].superseded_by, None);
    assert_eq!(
        kinds(&versions_at(&app, "/docs/c.bin").await),
        ["create", "delete"]
    );
    assert_eq!(
        queued(&app).await,
        replaced.union(&moved).copied().collect(),
        "the worker keeps them: versions still hold them"
    );

    super::restore::next_minute(&app).await;
    move_to(&app, "/docs/a.md", "/docs/b.bin", true).await;
    let again = versions_at(&app, "/docs/b.bin").await;
    assert_eq!(kinds(&again), ["create", "save", "save"]);
    assert_eq!(contents(&again)[2], Some(&b"a"[..]));
}

/// Two saves by rename of one person in one minute are one version, and one with the same
/// content makes none, as with any save.
#[tokio::test]
async fn saves_by_rename_merge_like_other_saves() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/f", "one").await;
    super::restore::next_minute(&app).await;
    super::write::same_minute(&app).await;
    for body in ["two", "three", "three"] {
        seed(&app, "/plain/tmp", body).await;
        move_to(&app, "/plain/tmp", "/docs/f", true).await;
    }
    let versions = versions_at(&app, "/docs/f").await;
    assert_eq!(kinds(&versions), ["create", "save"]);
    assert_eq!(contents(&versions)[1], Some(&b"three"[..]));
}

/// Each file follows its own folder's policy.
#[tokio::test]
async fn a_save_by_rename_out_of_a_versioned_folder_keeps_history_there_only() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/draft", "new").await;
    seed(&app, "/plain/f", "old").await;
    move_to(&app, "/docs/draft", "/plain/f", true).await;
    assert_eq!(
        kinds(&versions_at(&app, "/docs/draft").await),
        ["create", "delete"]
    );
    assert!(versions_at(&app, "/plain/f").await.is_empty());
}

#[tokio::test]
async fn a_folder_delete_writes_delete_versions_and_ends_its_folders() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/f/a.md", "a").await;
    large(&app, "/docs/f/g/b.bin", 1).await;
    let ids = chunk_ids(&app, "/docs/f/g/b.bin").await;
    seed(&app, "/plain/t.md", "t").await;
    app.link("/docs/f/g/l", "/plain/t.md", false).await;
    invariant::check(&app, None).await;

    let response = delete_folder(app.root(), "/docs/f").await;
    assert_eq!(response.status(), 200);
    invariant::check(&app, None).await;

    assert_eq!(
        kinds(&versions_at(&app, "/docs/f/a.md").await),
        ["create", "delete"]
    );
    let large_versions = versions_at(&app, "/docs/f/g/b.bin").await;
    assert_eq!(kinds(&large_versions), ["create", "delete"]);
    assert_eq!(large_versions[0].chunk_set(), Some(ids.clone()));
    assert_eq!(
        queued(&app).await,
        ids,
        "queued, though the version holds them"
    );
    for folder in ["/docs/f", "/docs/f/g"] {
        let rows = super::policy::folder_rows(&app, folder).await;
        assert_eq!(
            rows.iter().map(|(_, ended)| *ended).collect::<Vec<_>>(),
            [true]
        );
    }
}

#[tokio::test]
async fn a_folder_delete_ends_the_newest_version_of_a_file_no_longer_versioned() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/f/off/x.md", "x").await;
    history_off(&app, "/docs/f/off").await;
    let response = delete_folder(app.root(), "/docs/f").await;
    assert_eq!(response.status(), 200);
    invariant::check(&app, None).await;

    let tenant = app.tenant_id().await;
    let deleted: i64 = sqlx::query_scalar(
        "SELECT id FROM changes WHERE tenant_id = $1 AND path = '/docs/f/off/x.md' AND op = 'delete'",
    )
    .bind(tenant)
    .fetch_one(app.owner_pool().await)
    .await
    .unwrap();
    let versions = versions_at(&app, "/docs/f/off/x.md").await;
    assert_eq!(
        kinds(&versions),
        ["create"],
        "no delete version outside history"
    );
    assert_eq!(
        versions[0].superseded_by,
        Some(deleted),
        "ended by the delete"
    );
}

/// A queued chunk does not stop a row from holding it: a move into history copies the
/// chunks even while they are queued (by an earlier drop), and the worker keeps them.
#[tokio::test]
async fn a_move_copies_queued_chunks_and_the_worker_keeps_them() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    large(&app, "/plain/big.bin", 1).await;
    let ids = chunk_ids(&app, "/plain/big.bin").await;
    let tenant = app.tenant_id().await;
    let queued_ids: Vec<uuid::Uuid> = ids.iter().copied().collect();
    sqlx::query(
        "INSERT INTO object_deletes (tenant_id, chunk_id, next_attempt_at)
         SELECT $1, id, now() - interval '1 minute' FROM unnest($2::uuid[]) AS id",
    )
    .bind(tenant)
    .bind(&queued_ids)
    .execute(app.owner_pool().await)
    .await
    .unwrap();

    move_to(&app, "/plain/big.bin", "/docs/big.bin", false).await;
    assert_eq!(chunk_ids(&app, "/docs/big.bin").await, ids);
    let versions = versions_at(&app, "/docs/big.bin").await;
    assert_eq!(versions[0].chunk_set(), Some(ids.clone()));
    let pass = crate::object_queue::delete_pass(&app).await;
    assert_eq!((pass.deleted, pass.held), (0, ids.len()), "{pass:?}");
    assert_eq!(queued(&app).await, BTreeSet::new());
    common::bucket::assert_every_chunk_accounted_for(&app).await;
}
