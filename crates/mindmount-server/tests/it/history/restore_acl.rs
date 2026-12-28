//! A restore gives a deleted file back to nobody its last ACL kept out
//! (`docs/specs/2026-12-27-restore-keeps-acl-and-file-removal.md`, rule 1).

use mindmount_proto::api::{AclResponse, MoveRequest, RestoreRequest};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::wire::routes::{RESTORE, VERSIONS};
use reqwest::Method;
use serde_json::json;

use super::invariant;
use super::policy::{history_off, history_on};
use super::restore::{latest, next_minute, request, restore};
use super::write::{delete, seed};
use crate::common::{Actor, TestApp, assert_carrier_invariant, assert_refused, p};
use crate::folders::delete_folder;

const RESTORER: &str = "fs:read fs:write fs:versions";

/// `/w`, open to everyone, with history on.
async fn open_folder() -> TestApp {
    let app = TestApp::spawn().await;
    history_on(&app, "/w", 30).await;
    app
}

/// `/w/priv`, which only Alice reads, with the files `f` and `g`. Returns the moment they exist.
async fn private_folder(app: &TestApp) -> i64 {
    set_acl(app, "/w/priv", &["alice"]).await;
    seed(app, "/w/priv/f", "f").await;
    seed(app, "/w/priv/g", "g").await;
    latest(app).await
}

/// Gives `path` an ACL of its own through the API, which records it in the change log: each of
/// `users` may read and write.
async fn set_acl(app: &TestApp, path: &str, users: &[&str]) {
    let entries: Vec<_> = users
        .iter()
        .map(|user| {
            json!({"principal_type": "user", "principal_id": user,
                   "can_read": true, "can_write": true})
        })
        .collect();
    let response = app
        .root()
        .request(Method::PUT, "/v1/acl")
        .json(&json!({"path": path, "entries": entries}))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{path}");
}

async fn remove_acl(app: &TestApp, path: &str) {
    let response = app
        .root()
        .request(Method::DELETE, "/v1/acl")
        .query(&[("path", path)])
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{path}");
}

async fn acl(app: &TestApp, path: &str) -> AclResponse {
    let query = app.root().request(Method::GET, "/v1/acl");
    let response = query.query(&[("path", path)]).send().await.unwrap();
    assert_eq!(response.status(), 200, "{path}");
    response.json().await.unwrap()
}

async fn remove_folder(app: &TestApp, path: &str) {
    let response = delete_folder(app.root(), path).await;
    assert!(response.status().is_success(), "{path}");
}

async fn mv(app: &TestApp, from: &str, to: &str) {
    let request = MoveRequest {
        from: p(from),
        to: p(to),
        overwrite: false,
        target_if_match: None,
        executable: None,
    };
    assert_eq!(app.root().move_path(&request).await.status(), 200, "{from}");
}

async fn post(actor: &Actor<'_>, body: &RestoreRequest) -> reqwest::Response {
    let request = actor.request(Method::POST, RESTORE).json(body);
    request.send().await.unwrap()
}

async fn restore_at(app: &TestApp, path: &str, at: i64) {
    restore(app, &request(path, at)).await;
    assert_carrier_invariant(app).await;
}

/// Who of Alice and Bob reads the file at `path`, which is there. The version list must agree.
async fn readers(app: &TestApp, path: &str) -> Vec<&'static str> {
    assert_eq!(app.root().get_file(path).await.status(), 200, "{path}");
    let mut readers = Vec::new();
    for user in ["alice", "bob"] {
        let actor = app.user(user).scope("fs:read fs:history");
        let reads = actor.get_file(path).await.status() == 200;
        let versions = actor
            .request(Method::GET, VERSIONS)
            .query(&[("path", path)])
            .send()
            .await
            .unwrap();
        assert_eq!(
            versions.status() == 200,
            reads,
            "{user}: versions of {path}"
        );
        if reads {
            readers.push(user);
        }
    }
    readers
}

/// Who would read a file created at `path` now.
async fn readers_of_new(app: &TestApp, path: &str) -> Vec<&'static str> {
    seed(app, path, "new").await;
    readers(app, path).await
}

const ONLY_ALICE: [&str; 1] = ["alice"];
const EVERYONE: [&str; 2] = ["alice", "bob"];
const ADMINS_ONLY: [&str; 0] = [];

#[tokio::test]
async fn a_file_comes_back_with_its_own_acl_also_at_another_path() {
    let app = open_folder().await;
    seed(&app, "/w/f", "f").await;
    set_acl(&app, "/w/f", &["alice"]).await;
    let then = latest(&app).await;

    delete(&app, "/w/f").await;
    restore_at(&app, "/w/f", then).await;
    assert_eq!(readers(&app, "/w/f").await, ONLY_ALICE);

    delete(&app, "/w/f").await;
    restore_at(&app, "/w", then).await;
    assert_eq!(readers(&app, "/w/f").await, ONLY_ALICE);

    delete(&app, "/w/f").await;
    let mut elsewhere = request("/w/f", then);
    elsewhere.to = Some(p("/w/other"));
    restore(&app, &elsewhere).await;
    assert_eq!(readers(&app, "/w/other").await, ONLY_ALICE);
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn the_acl_at_the_delete_comes_back_not_the_one_at_the_restored_moment() {
    let app = open_folder().await;
    seed(&app, "/w/f", "f").await;
    set_acl(&app, "/w/f", &["alice", "bob"]).await;
    let then = latest(&app).await;
    set_acl(&app, "/w/f", &["alice"]).await;
    delete(&app, "/w/f").await;

    restore_at(&app, "/w/f", then).await;
    assert_eq!(readers(&app, "/w/f").await, ONLY_ALICE);
}

/// `db_make_carrier` writes no `acl` row, as a carrier the log knows nothing about.
#[tokio::test]
async fn an_acl_the_log_does_not_have_leaves_the_file_to_admins() {
    let app = open_folder().await;
    seed(&app, "/w/f", "f").await;
    app.db_make_carrier("/w/f", &[("user", "alice", true, true)])
        .await;
    let then = latest(&app).await;
    delete(&app, "/w/f").await;
    restore_at(&app, "/w/f", then).await;
    assert_eq!(readers(&app, "/w/f").await, ADMINS_ONLY);
}

#[tokio::test]
async fn one_file_of_a_deleted_private_folder_comes_back_with_a_copy_of_its_acl() {
    let app = open_folder().await;
    let then = private_folder(&app).await;
    remove_folder(&app, "/w/priv").await;

    restore_at(&app, "/w/priv/f", then).await;
    assert_eq!(readers(&app, "/w/priv/f").await, ONLY_ALICE);
    let copied = acl(&app, "/w/priv/f").await;
    assert_eq!(copied.entries.len(), 1);
    assert_eq!(readers_of_new(&app, "/w/priv/new").await, EVERYONE);

    // Again, from the copy.
    delete(&app, "/w/priv/f").await;
    restore_at(&app, "/w/priv/f", then).await;
    assert_eq!(readers(&app, "/w/priv/f").await, ONLY_ALICE);
}

#[tokio::test]
async fn a_file_that_inherited_takes_the_acl_of_another_place_the_caller_names() {
    let app = open_folder().await;
    let then = private_folder(&app).await;
    delete(&app, "/w/priv/f").await;
    let mut elsewhere = request("/w/priv/f", then);
    elsewhere.to = Some(p("/w/open"));
    restore(&app, &elsewhere).await;
    assert_eq!(readers(&app, "/w/open").await, EVERYONE);
}

#[tokio::test]
async fn a_file_inherits_again_from_the_same_folder_or_a_tighter_one() {
    let app = open_folder().await;
    let then = private_folder(&app).await;
    delete(&app, "/w/priv/f").await;
    set_acl(&app, "/w/priv", &["alice", "bob"]).await;
    restore_at(&app, "/w/priv/f", then).await;
    assert_eq!(readers(&app, "/w/priv/f").await, EVERYONE);
    let folder = acl(&app, "/w/priv").await;
    assert_eq!(acl(&app, "/w/priv/f").await.entries, folder.entries);

    remove_folder(&app, "/w/priv").await;
    set_acl(&app, "/w/priv", &["bob"]).await;
    restore_at(&app, "/w/priv/f", then).await;
    assert_eq!(
        readers(&app, "/w/priv/f").await,
        ["bob"],
        "closed to Alice since"
    );
}

#[tokio::test]
async fn a_folder_made_again_moved_or_opened_does_not_open_the_file() {
    for by_folder in [false, true] {
        for change in ["made again", "moved", "acl removed"] {
            let app = open_folder().await;
            let then = private_folder(&app).await;
            delete(&app, "/w/priv/f").await;
            match change {
                "made again" => {
                    remove_folder(&app, "/w/priv").await;
                    set_acl(&app, "/w/priv", &["alice", "bob"]).await;
                }
                "moved" => mv(&app, "/w/priv", "/elsewhere").await,
                _ => remove_acl(&app, "/w/priv").await,
            }
            let path = if by_folder { "/w" } else { "/w/priv/f" };
            restore_at(&app, path, then).await;
            let read = readers(&app, "/w/priv/f").await;
            assert_eq!(read, ONLY_ALICE, "{change}, by folder: {by_folder}");
        }
    }
}

/// Its last ACL decides, not that of the folder it was in at the restored moment.
#[tokio::test]
async fn a_file_that_was_made_private_by_a_move_stays_private_at_its_old_path() {
    for path in ["/w/pub/f", "/w/pub", "/w"] {
        let app = open_folder().await;
        seed(&app, "/w/pub/f", "f").await;
        set_acl(&app, "/w/pub", &["alice", "bob"]).await;
        let then = latest(&app).await;
        set_acl(&app, "/w/priv", &["alice"]).await;
        mv(&app, "/w/pub/f", "/w/priv/f").await;
        remove_folder(&app, "/w/priv").await;
        restore_at(&app, path, then).await;
        assert_eq!(readers(&app, "/w/pub/f").await, ONLY_ALICE, "{path}");
    }
}

/// The restore itself takes the file out of the private folder.
#[tokio::test]
async fn a_file_moved_within_the_restored_folder_keeps_its_readers() {
    let app = open_folder().await;
    seed(&app, "/w/f", "f").await;
    seed(&app, "/w/priv/keep", "keep").await;
    let then = latest(&app).await;
    set_acl(&app, "/w/priv", &["alice"]).await;
    mv(&app, "/w/f", "/w/priv/f").await;
    restore_at(&app, "/w", then).await;
    assert_eq!(readers(&app, "/w/f").await, ONLY_ALICE);
}

#[tokio::test]
async fn a_restored_folder_gets_its_acl_and_its_id_back() {
    for path in ["/w/priv", "/w"] {
        let app = open_folder().await;
        let then = private_folder(&app).await;
        seed(&app, "/w/priv/late", "late").await;
        let with_late = latest(&app).await;
        let had = acl(&app, "/w/priv").await;
        remove_folder(&app, "/w/priv").await;

        let before = latest(&app).await;
        restore_at(&app, path, then).await;
        assert_eq!(readers(&app, "/w/priv/f").await, ONLY_ALICE);
        let back = acl(&app, "/w/priv").await;
        assert_eq!(back.entries, had.entries);
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM changes
             WHERE tenant_id = $2 AND op = 'acl' AND id > $1 AND path = '/w/priv'",
        )
        .bind(before)
        .bind(app.tenant_id().await)
        .fetch_one(app.owner_pool().await)
        .await
        .unwrap();
        assert_eq!(rows, 1, "the feed tells mounts about the ACL");
        assert_eq!(readers_of_new(&app, "/w/priv/new").await, ONLY_ALICE);

        // The folder has its old id: a file deleted with it is known to its readers again.
        let alice = app.user("alice").scope(RESTORER);
        assert_eq!(
            post(&alice, &request("/w/priv/late", with_late))
                .await
                .status(),
            200
        );
        assert_eq!(readers(&app, "/w/priv/late").await, ONLY_ALICE);
    }
}

#[tokio::test]
async fn private_folders_in_private_folders_all_come_back() {
    let app = open_folder().await;
    private_folder(&app).await;
    set_acl(&app, "/w/priv/deep", &["bob"]).await;
    seed(&app, "/w/priv/deep/d", "d").await;
    let then = latest(&app).await;
    remove_folder(&app, "/w/priv").await;
    restore_at(&app, "/w", then).await;
    assert_eq!(readers(&app, "/w/priv/f").await, ONLY_ALICE);
    assert_eq!(readers(&app, "/w/priv/deep/d").await, ["bob"]);
    assert_eq!(readers_of_new(&app, "/w/priv/deep/new").await, ["bob"]);
}

/// A folder that returns stands above other files too: it must not open one that was elsewhere.
#[tokio::test]
async fn a_folder_that_returns_opens_no_file_of_another_folder() {
    let app = open_folder().await;
    set_acl(&app, "/w", &["alice"]).await;
    set_acl(&app, "/w/open", &["alice", "bob"]).await;
    seed(&app, "/w/open/e", "e").await;
    seed(&app, "/w/open/f", "f").await;
    let then = latest(&app).await;
    mv(&app, "/w/open/f", "/w/x").await;
    remove_folder(&app, "/w/open").await;
    delete(&app, "/w/x").await;
    restore_at(&app, "/w", then).await;
    assert_eq!(readers(&app, "/w/open/e").await, EVERYONE);
    assert_eq!(readers(&app, "/w/open/f").await, ONLY_ALICE);
}

#[tokio::test]
async fn a_folder_an_admin_closed_does_not_open_again() {
    let app = open_folder().await;
    set_acl(&app, "/w", &["alice"]).await;
    set_acl(&app, "/w/open", &["alice", "bob"]).await;
    seed(&app, "/w/open/e", "e").await;
    let then = latest(&app).await;
    delete(&app, "/w/open/e").await;
    remove_acl(&app, "/w/open").await;
    restore_at(&app, "/w", then).await;
    assert_eq!(readers_of_new(&app, "/w/open/new").await, ONLY_ALICE);
}

/// The history policy keeps the folder when its ACL goes, so it is deleted without one.
#[tokio::test]
async fn a_folder_closed_before_its_delete_does_not_open_again() {
    let app = open_folder().await;
    set_acl(&app, "/w", &["alice"]).await;
    set_acl(&app, "/w/open", &["alice", "bob"]).await;
    history_on(&app, "/w/open", 30).await;
    seed(&app, "/w/open/e", "e").await;
    seed(&app, "/w/open/h", "h").await;
    let then = latest(&app).await;
    delete(&app, "/w/open/e").await;
    remove_acl(&app, "/w/open").await;
    remove_folder(&app, "/w/open").await;
    restore_at(&app, "/w", then).await;
    assert_eq!(readers(&app, "/w/open/e").await, ONLY_ALICE);
    assert_eq!(readers(&app, "/w/open/h").await, ONLY_ALICE);
    assert_eq!(readers_of_new(&app, "/w/open/new").await, ONLY_ALICE);
}

/// With history on, the restore deletes the file that was not there then, so the path is free.
#[tokio::test]
async fn a_folder_comes_back_where_the_restore_clears_its_path() {
    let app = open_folder().await;
    let then = private_folder(&app).await;
    remove_folder(&app, "/w/priv").await;
    seed(&app, "/w/priv/notes", "bob's").await;
    restore_at(&app, "/w/priv", then).await;
    assert_eq!(app.root().get_file("/w/priv/notes").await.status(), 404);
    assert_eq!(readers_of_new(&app, "/w/priv/new").await, ONLY_ALICE);
}

/// Bob's file stays where history is off, and he must still read it.
#[tokio::test]
async fn a_folder_path_in_use_gives_the_files_their_own_copies() {
    let app = open_folder().await;
    let then = private_folder(&app).await;
    remove_folder(&app, "/w/priv").await;
    seed(&app, "/w/priv/notes", "bob's").await;
    history_off(&app, "/w").await;
    restore_at(&app, "/w/priv", then).await;
    assert_eq!(readers(&app, "/w/priv/f").await, ONLY_ALICE);
    assert_eq!(readers(&app, "/w/priv/g").await, ONLY_ALICE);
    assert_eq!(readers(&app, "/w/priv/notes").await, EVERYONE);
}

/// An anchor without an ACL holds the path, though no file does.
#[tokio::test]
async fn a_folder_with_a_history_policy_at_the_path_is_in_use() {
    let app = open_folder().await;
    let then = private_folder(&app).await;
    remove_folder(&app, "/w/priv").await;
    history_on(&app, "/w/priv", 30).await;
    restore_at(&app, "/w/priv", then).await;
    assert_eq!(readers(&app, "/w/priv/f").await, ONLY_ALICE);
    assert_eq!(readers_of_new(&app, "/w/priv/new").await, EVERYONE);
}

#[tokio::test]
async fn a_folder_comes_back_after_one_of_its_files_did() {
    let app = open_folder().await;
    let then = private_folder(&app).await;
    remove_folder(&app, "/w/priv").await;
    restore_at(&app, "/w/priv/f", then).await;
    restore_at(&app, "/w/priv", then).await;
    assert_eq!(readers(&app, "/w/priv/f").await, ONLY_ALICE);
    assert_eq!(readers(&app, "/w/priv/g").await, ONLY_ALICE);
    assert_eq!(readers_of_new(&app, "/w/priv/new").await, ONLY_ALICE);
}

/// `/w/x` was a file at the restored moment, and a private folder later.
#[tokio::test]
async fn a_folder_does_not_return_where_a_file_was() {
    let app = open_folder().await;
    seed(&app, "/w/x", "x").await;
    seed(&app, "/w/f", "f").await;
    let then = latest(&app).await;
    delete(&app, "/w/x").await;
    set_acl(&app, "/w/x", &["alice"]).await;
    mv(&app, "/w/f", "/w/x/f").await;
    remove_folder(&app, "/w/x").await;
    restore_at(&app, "/w", then).await;
    assert_eq!(readers(&app, "/w/x").await, EVERYONE);
    assert_eq!(readers(&app, "/w/f").await, ONLY_ALICE);
}

#[tokio::test]
async fn a_folder_restore_does_not_write_a_private_file_into_an_open_one() {
    let app = open_folder().await;
    let then = private_folder(&app).await;
    remove_folder(&app, "/w/priv").await;
    next_minute(&app).await;
    seed(&app, "/w/priv/f", "bob's").await;

    let refused = post(&app.root(), &request("/w/priv", then)).await;
    assert_refused(refused, 409, ErrorCode::AlreadyExists).await;
    let kept = app.root().get_file("/w/priv/f").await.text().await.unwrap();
    assert_eq!(kept, "bob's");
    assert_eq!(app.root().get_file("/w/priv/g").await.status(), 404);

    set_acl(&app, "/w/priv/f", &["alice"]).await;
    restore_at(&app, "/w/priv", then).await;
    assert_eq!(readers(&app, "/w/priv/f").await, ONLY_ALICE);
    assert_eq!(readers(&app, "/w/priv/g").await, ONLY_ALICE);
}

/// The private file still exists, at another path: its old text must not land in the open file
/// that took its place.
#[tokio::test]
async fn a_folder_restore_does_not_write_a_moved_private_file_into_an_open_one() {
    for swapped in [true, false] {
        let app = open_folder().await;
        seed(&app, "/w/a", "private").await;
        set_acl(&app, "/w/a", &["alice"]).await;
        seed(&app, "/w/b", "open").await;
        let then = latest(&app).await;
        mv(&app, "/w/a", "/elsewhere").await;
        mv(&app, "/w/b", "/w/a").await;
        if swapped {
            mv(&app, "/elsewhere", "/w/b").await;
        }
        let refused = post(&app.root(), &request("/w", then)).await;
        assert_refused(refused, 409, ErrorCode::AlreadyExists).await;
        let bob = app.user("bob").get_file("/w/a").await;
        assert_eq!(bob.text().await.unwrap(), "open", "swapped: {swapped}");
    }
}

/// The folder moved away, so its files' history is still Alice's to see.
#[tokio::test]
async fn a_restore_by_a_user_opens_nothing_either() {
    let app = open_folder().await;
    let then = private_folder(&app).await;
    delete(&app, "/w/priv/f").await;
    mv(&app, "/w/priv", "/elsewhere").await;
    let alice = app.user("alice").scope(RESTORER);
    let answer = post(&alice, &request("/w/priv/f", then)).await;
    assert_eq!(answer.status(), 200, "{}", answer.text().await.unwrap());
    assert_eq!(readers(&app, "/w/priv/f").await, ONLY_ALICE);
    invariant::check(&app, None).await;
}
