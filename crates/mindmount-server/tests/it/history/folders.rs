//! Folder rows on single-file writes (spec 5, "Folder versions"): a folder whose parent is
//! versioned starts with its first entry and ends with its last, under per-folder locks.
//!
//! "spec" names `docs/specs/2026-11-13-file-history.md`; "spec N" is its design section N.

use std::time::Duration;

use mindmount_proto::ids::{ChangeId, NodeId};
use mindmount_server::store::advisory_locks::{self, LockClass};
use mindmount_server::store::folder_versions::{self, FolderPolicy};
use mindmount_server::store::history_policy::HistoryPolicy;
use reqwest::Method;

use mindmount_proto::api::{AclEntry, MoveRequest, PrincipalType, SetAclRequest};
use mindmount_proto::wire::routes::{ACL, LINKS};

use super::invariant;
use super::policy::{folder_rows, history_off, history_on};
use super::write::{delete, seed};
use crate::batch::{BatchForm, delete_json, items_json, send_batch};
use crate::common::{self, Actor, TestApp, p};
use crate::folders::delete_folder;

/// How long a test waits for a request it expects to finish.
const REQUEST_LIMIT: Duration = Duration::from_secs(20);

/// Whether each row of `path` is ended, oldest first.
async fn ended(app: &TestApp, path: &str) -> Vec<bool> {
    folder_rows(app, path)
        .await
        .into_iter()
        .map(|(_, ended)| ended)
        .collect()
}

#[tokio::test]
async fn the_first_file_starts_a_folder_and_the_last_delete_ends_it() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    history_off(&app, "/docs/off").await;
    seed(&app, "/docs/a/b/c.md", "c").await;
    assert_eq!(ended(&app, "/docs/a").await, [false]);
    assert_eq!(ended(&app, "/docs/a/b").await, [false]);
    assert!(
        ended(&app, "/docs").await.is_empty(),
        "its parent is not versioned"
    );

    delete(&app, "/docs/a/b/c.md").await;
    assert_eq!(ended(&app, "/docs/a").await, [true]);
    assert_eq!(ended(&app, "/docs/a/b").await, [true]);

    seed(&app, "/docs/a/again.md", "again").await;
    assert_eq!(
        ended(&app, "/docs/a").await,
        [true, false],
        "a new row, the old one kept"
    );

    seed(&app, "/docs/off/x/y.md", "y").await;
    assert_eq!(
        ended(&app, "/docs/off").await,
        [false],
        "an off folder under an on one shows in its parent's view"
    );
    assert!(
        ended(&app, "/docs/off/x").await.is_empty(),
        "its parent is off"
    );

    seed(&app, "/docs/l/f.md", "f").await;
    seed(&app, "/target/t.md", "t").await;
    app.link("/docs/l/link", "/target", false).await;
    invariant::check(&app, None).await;
    delete(&app, "/docs/l/f.md").await;
    assert_eq!(
        ended(&app, "/docs/l").await,
        [false],
        "a link alone keeps a folder"
    );
}

/// An owner session that does its half of a race in a folder and holds its locks.
pub(crate) struct Racer {
    pub(crate) owner: sqlx::Transaction<'static, sqlx::Postgres>,
    pub(crate) pid: i32,
}

impl Racer {
    pub(crate) async fn start(app: &TestApp) -> Self {
        let mut owner = app.owner_pool().await.begin().await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *owner)
            .await
            .unwrap();
        Self { owner, pid }
    }

    /// Deletes the node at `path` as of the change `change`, as a delete does: the row, then
    /// the lock of its folder, then the end of its current version.
    pub(crate) async fn delete_and_lock(
        &mut self,
        app: &TestApp,
        path: &str,
        folder: &str,
        change: i64,
    ) {
        let tenant = app.tenant_id().await;
        let node: NodeId =
            sqlx::query_scalar("DELETE FROM nodes WHERE tenant_id = $1 AND path = $2 RETURNING id")
                .bind(tenant)
                .bind(path)
                .fetch_one(&mut *self.owner)
                .await
                .unwrap();
        let folder = p(folder);
        advisory_locks::lock_class(
            &mut self.owner,
            LockClass::Folder,
            tenant,
            &[folder.as_str()],
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE versions SET superseded_by = $3,
                    expires_at = now() + make_interval(days => window_days)
             WHERE tenant_id = $1 AND node_id = $2 AND superseded_by IS NULL",
        )
        .bind(tenant)
        .bind(node)
        .bind(change)
        .execute(&mut *self.owner)
        .await
        .unwrap();
    }
}

/// The tenant's newest change: the owner session's stand-in for its own delete change.
async fn newest_change(app: &TestApp) -> i64 {
    let tenant = app.tenant_id().await;
    sqlx::query_scalar("SELECT max(id) FROM changes WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(app.owner_pool().await)
        .await
        .unwrap()
}

async fn finished(task: tokio::task::JoinHandle<reqwest::Response>) -> reqwest::Response {
    let response = tokio::time::timeout(REQUEST_LIMIT, task)
        .await
        .expect("the request finishes once the owner session commits")
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
    response
}

fn spawn_request(request: reqwest::RequestBuilder) -> tokio::task::JoinHandle<reqwest::Response> {
    tokio::spawn(async move { request.send().await.unwrap() })
}

#[tokio::test]
async fn two_last_deletes_at_once_end_the_folder() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/f/a.md", "a").await;
    seed(&app, "/docs/f/b.md", "b").await;
    let ending = newest_change(&app).await;

    let mut racer = Racer::start(&app).await;
    racer
        .delete_and_lock(&app, "/docs/f/a.md", "/docs/f", ending)
        .await;
    let delete = spawn_request(
        app.root()
            .request(Method::DELETE, &Actor::file_url("/docs/f/b.md")),
    );
    common::wait_until_blocked_by(&app, racer.pid).await;
    racer.owner.commit().await.unwrap();
    finished(delete).await;
    assert_eq!(
        ended(&app, "/docs/f").await,
        [true],
        "the second probe saw both gone"
    );
    invariant::check(&app, None).await;
}

#[tokio::test]
async fn a_create_racing_the_last_delete_keeps_the_folder_open() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/f/a.md", "a").await;
    let tenant = app.tenant_id().await;
    let (anchor_id, since): (NodeId, chrono::DateTime<chrono::Utc>) = sqlx::query_as(
        "SELECT id, history_since FROM nodes WHERE tenant_id = $1 AND path = '/docs'",
    )
    .bind(tenant)
    .fetch_one(app.owner_pool().await)
    .await
    .unwrap();
    let ending = newest_change(&app).await;

    let mut racer = Racer::start(&app).await;
    racer
        .delete_and_lock(&app, "/docs/f/a.md", "/docs/f", ending)
        .await;
    let folder = FolderPolicy {
        path: p("/docs/f"),
        policy: HistoryPolicy {
            anchor_id,
            window_days: 30,
            since,
        },
    };
    folder_versions::update_folders(
        &mut racer.owner,
        tenant,
        ChangeId::new(ending),
        &[folder],
        folder_versions::FolderEnds::NONE_REMOVED,
    )
    .await
    .unwrap();
    let create = spawn_request(
        app.root()
            .request(Method::PUT, &Actor::file_url("/docs/f/b.md"))
            .header("content-type", "text/markdown")
            .body("b"),
    );
    common::wait_until_blocked_by(&app, racer.pid).await;
    racer.owner.commit().await.unwrap();
    finished(create).await;
    assert_eq!(
        ended(&app, "/docs/f").await,
        [true, false],
        "the create saw the folder ended and started it again"
    );
    invariant::check(&app, None).await;
}

/// The statements `step` runs that name `folder_versions`. The capture ends before the
/// invariant check that follows, whose own queries read the table.
async fn folder_statements(step: impl AsyncFnOnce()) -> Vec<String> {
    let (guard, logs) = common::logs::capture();
    step().await;
    drop(guard);
    logs.text()
        .lines()
        .filter(|line| line.contains("sqlx::query") && line.contains("folder_versions"))
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn an_unversioned_write_touches_no_folder_rows() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    let create = folder_statements(async || {
        app.root().seed_text("/plain/deep/a.md", "one").await;
    })
    .await;
    invariant::check(&app, None).await;
    let save = folder_statements(async || {
        app.root().seed_text("/plain/deep/a.md", "two").await;
    })
    .await;
    invariant::check(&app, None).await;
    let removal = folder_statements(async || {
        let response = app.root().delete_file("/plain/deep/a.md").await;
        assert!(response.status().is_success());
    })
    .await;
    invariant::check(&app, None).await;
    for (step, touching) in [("create", create), ("save", save), ("delete", removal)] {
        assert!(touching.is_empty(), "{step}: {touching:#?}");
    }
    assert!(ended(&app, "/plain").await.is_empty());
    assert!(ended(&app, "/plain/deep").await.is_empty());
}

/// Sends `request` as root, asserts it succeeded, then checks the invariant.
async fn expect_ok(app: &TestApp, request: reqwest::RequestBuilder) {
    let response = request.send().await.unwrap();
    let status = response.status();
    assert!(
        status.is_success(),
        "{status} {}",
        response.text().await.unwrap()
    );
    invariant::check(app, None).await;
}

#[tokio::test]
async fn a_folder_move_ends_the_old_folders_and_starts_the_new_ones() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/x/y/a.md", "a").await;
    let request = MoveRequest {
        from: p("/docs/x"),
        to: p("/docs/z"),
        overwrite: false,
        target_if_match: None,
        executable: None,
    };
    expect_ok(
        &app,
        app.root().request(Method::POST, "/v1/move").json(&request),
    )
    .await;
    assert_eq!(ended(&app, "/docs/x").await, [true]);
    assert_eq!(ended(&app, "/docs/x/y").await, [true]);
    assert_eq!(ended(&app, "/docs/z").await, [false]);
    assert_eq!(ended(&app, "/docs/z/y").await, [false]);
}

#[tokio::test]
async fn a_link_starts_its_folder_and_its_removal_ends_it() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/plain/t.md", "t").await;
    app.link("/docs/l/link", "/plain/t.md", false).await;
    invariant::check(&app, None).await;
    assert_eq!(ended(&app, "/docs/l").await, [false]);

    let removal = app
        .root()
        .request(Method::DELETE, LINKS)
        .query(&[("path", "/docs/l/link")]);
    expect_ok(&app, removal).await;
    assert_eq!(ended(&app, "/docs/l").await, [true]);
}

#[tokio::test]
async fn links_removed_with_their_target_end_their_folders() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    for (link, target) in [
        ("/docs/one/l", "/plain/one.md"),
        ("/docs/batch/l", "/plain/batch.md"),
        ("/docs/folder/l", "/plain/sub/f.md"),
        ("/docs/moved/l", "/plain/mover.md"),
    ] {
        seed(&app, target, "t").await;
        app.link(link, target, false).await;
        invariant::check(&app, None).await;
    }
    seed(&app, "/plain/over.md", "o").await;

    delete(&app, "/plain/one.md").await;
    assert_eq!(ended(&app, "/docs/one").await, [true], "a single delete");

    let form = BatchForm::new(items_json(vec![delete_json("/plain/batch.md")]));
    assert_eq!(send_batch(app.root(), form).await.status(), 200);
    invariant::check(&app, None).await;
    assert_eq!(ended(&app, "/docs/batch").await, [true], "a batch delete");

    assert_eq!(delete_folder(app.root(), "/plain/sub").await.status(), 200);
    invariant::check(&app, None).await;
    assert_eq!(ended(&app, "/docs/folder").await, [true], "a folder delete");

    let request = MoveRequest {
        from: p("/plain/mover.md"),
        to: p("/plain/over.md"),
        overwrite: true,
        target_if_match: None,
        executable: None,
    };
    expect_ok(
        &app,
        app.root().request(Method::POST, "/v1/move").json(&request),
    )
    .await;
    assert_eq!(
        ended(&app, "/docs/moved").await,
        [true],
        "a rename over a file deletes the renamed one"
    );
}

#[tokio::test]
async fn an_acl_anchor_starts_its_folder_and_its_removal_ends_it() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    let request = SetAclRequest {
        path: p("/docs/a/shared"),
        entries: vec![AclEntry {
            principal_type: PrincipalType::User,
            principal_id: "alice".into(),
            can_read: true,
            can_write: false,
        }],
    };
    expect_ok(&app, app.root().request(Method::PUT, ACL).json(&request)).await;
    assert_eq!(
        ended(&app, "/docs/a").await,
        [false],
        "the new anchor is an entry"
    );

    let removal = app
        .root()
        .request(Method::DELETE, ACL)
        .query(&[("path", "/docs/a/shared")]);
    expect_ok(&app, removal).await;
    assert_eq!(
        ended(&app, "/docs/a").await,
        [true],
        "the unused anchor is gone"
    );
}

#[tokio::test]
async fn an_anchor_made_for_a_link_target_keeps_its_folder() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/p/t/f.md", "f").await;
    app.link("/plain/l", "/docs/p/t", false).await;
    invariant::check(&app, None).await;
    delete(&app, "/docs/p/t/f.md").await;
    assert_eq!(
        ended(&app, "/docs/p").await,
        [false],
        "the anchor is still under it"
    );
    assert_eq!(ended(&app, "/docs/p/t").await, [true]);
}

#[tokio::test]
async fn removing_an_acl_keeps_an_anchor_that_sets_history() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    app.restrict("/docs/x/kept", "alice").await;
    invariant::check(&app, None).await;
    history_off(&app, "/docs/x/kept").await;
    let removal = app
        .root()
        .request(Method::DELETE, ACL)
        .query(&[("path", "/docs/x/kept")]);
    expect_ok(&app, removal).await;
    assert_eq!(ended(&app, "/docs/x").await, [false], "the anchor stays");
    let tenant = app.tenant_id().await;
    let history: Option<bool> =
        sqlx::query_scalar("SELECT history FROM nodes WHERE tenant_id = $1 AND path = $2")
            .bind(tenant)
            .bind("/docs/x/kept")
            .fetch_one(app.owner_pool().await)
            .await
            .unwrap();
    assert_eq!(history, Some(false));
}
