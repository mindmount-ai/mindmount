//! Who sees history (spec 7): the version list follows a file through its renames, and all
//! of a file's history shows to whoever can read the file now, wherever each version was
//! written. A deleted file's shows by the carrier recorded on its delete change while that
//! carrier exists, and to admins only once it is gone. The change log keeps its own rule (recorded and current
//! carrier). Token `paths` fence every path shown, for admins too.
//!
//! "spec" names `docs/specs/2026-11-13-file-history.md`; "spec N" is its design section N.

use mindmount_proto::api::{ChangesResponse, MoveRequest, VersionsResponse};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::NodeId;
use mindmount_proto::types::{ChangeOp, VersionKind};
use mindmount_proto::wire::routes::{ANCHORS, CHANGES, VERSIONS};
use mindmount_server::store::access::OUTSIDE_PATHS;
use reqwest::Method;
use serde_json::json;

use super::policy::history_on;
use super::write::{delete, seed};
use super::{historian, invariant};
use crate::common::{ADMIN_SCOPES, Actor, TestApp, assert_refused, p};
use crate::folders::delete_folder;

async fn versions_query(actor: &Actor<'_>, query: &[(&str, String)]) -> reqwest::Response {
    actor
        .request(Method::GET, VERSIONS)
        .query(query)
        .send()
        .await
        .unwrap()
}

/// The version list of `query`, which must answer 200.
async fn versions(actor: &Actor<'_>, query: &[(&str, String)]) -> VersionsResponse {
    let response = versions_query(actor, query).await;
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    serde_json::from_str(&text).unwrap()
}

fn by_path(path: &str) -> Vec<(&'static str, String)> {
    vec![("path", path.to_owned())]
}

fn by_node(node_id: NodeId) -> Vec<(&'static str, String)> {
    vec![("node_id", node_id.to_string())]
}

fn paths(list: &VersionsResponse) -> Vec<&str> {
    list.versions.iter().map(|v| v.path.as_str()).collect()
}

fn kinds(list: &VersionsResponse) -> Vec<VersionKind> {
    list.versions.iter().map(|v| v.kind).collect()
}

async fn changes(actor: &Actor<'_>, path: &str) -> ChangesResponse {
    let response = actor
        .request(Method::GET, CHANGES)
        .query(&[("path", path), ("recursive", "true")])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

async fn move_as(actor: &Actor<'_>, app: &TestApp, from: &str, to: &str) {
    let request = MoveRequest {
        from: p(from),
        to: p(to),
        overwrite: false,
        target_if_match: None,
        executable: None,
    };
    let response = actor.move_path(&request).await;
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    invariant::check(app, None).await;
}

async fn restrict(app: &TestApp, path: &str, user: &str) {
    app.restrict(path, user).await;
    invariant::check(app, None).await;
}

async fn remove_acl(app: &TestApp, path: &str) {
    let response = app
        .root()
        .request(Method::DELETE, "/v1/acl")
        .query(&[("path", path)])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    invariant::check(app, None).await;
}

async fn node_id_of(app: &TestApp, path: &str) -> NodeId {
    let entry = app.root().seed_text(path, "kept").await;
    invariant::check(app, None).await;
    entry.node_id.expect("a file has a node id")
}

#[tokio::test]
async fn versions_follow_renames_newest_first() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    move_as(&app.root(), &app, "/docs/a.md", "/docs/b.md").await;
    seed(&app, "/docs/b.md", "second").await;

    let list = versions(&historian(&app, "alice"), &by_path("/docs/b.md")).await;
    assert_eq!(
        kinds(&list),
        [VersionKind::Save, VersionKind::Move, VersionKind::Create]
    );
    assert_eq!(paths(&list), ["/docs/b.md", "/docs/b.md", "/docs/a.md"]);
    let ops: Vec<ChangeOp> = list.versions.iter().map(|v| v.op).collect();
    assert_eq!(ops, [ChangeOp::Write, ChangeOp::Move, ChangeOp::Create]);
    let sizes: Vec<Option<i64>> = list.versions.iter().map(|v| v.size_bytes).collect();
    assert_eq!(sizes, [Some(6), Some(3), Some(3)]);
    assert!(list.versions.iter().all(|v| v.has_content));
    assert!(list.versions.iter().all(|v| v.actor == "root"));
    assert!(
        list.versions
            .iter()
            .all(|v| v.content_hash.as_ref().is_some_and(|sha| sha.len() == 64))
    );
    assert!(
        list.versions
            .windows(2)
            .all(|pair| pair[0].change_id > pair[1].change_id)
    );
    assert_eq!(list.next_cursor, None);

    let mut first_page = by_path("/docs/b.md");
    first_page.push(("limit", "2".into()));
    let first = versions(&historian(&app, "alice"), &first_page).await;
    assert_eq!(kinds(&first), [VersionKind::Save, VersionKind::Move]);
    let cursor = first.next_cursor.expect("one more version");
    let mut second_page = first_page.clone();
    second_page.push(("cursor", cursor.to_string()));
    let second = versions(&historian(&app, "alice"), &second_page).await;
    assert_eq!(kinds(&second), [VersionKind::Create]);
    assert_eq!(second.next_cursor, None);
    assert_eq!(second.node_id, list.node_id);
}

#[tokio::test]
async fn versions_of_a_deleted_file_by_node_id() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    let node_id = node_id_of(&app, "/docs/a.md").await;
    delete(&app, "/docs/a.md").await;

    let alice = historian(&app, "alice");
    assert_refused(
        versions_query(&alice, &by_path("/docs/a.md")).await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    let list = versions(&alice, &by_node(node_id)).await;
    assert_eq!(list.node_id, node_id);
    assert_eq!(kinds(&list), [VersionKind::Delete, VersionKind::Create]);
    let deleted = &list.versions[0];
    assert_eq!(deleted.op, ChangeOp::Delete);
    assert!(!deleted.has_content);
    assert_eq!(
        (deleted.size_bytes, deleted.content_hash.as_deref()),
        (None, None)
    );
    assert!(list.versions[1].has_content);

    assert_refused(
        versions_query(&alice, &by_node(NodeId::new_v4())).await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    let mut both = by_path("/docs/a.md");
    both.extend(by_node(node_id));
    assert_refused(
        versions_query(&alice, &both).await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    assert_refused(
        versions_query(&alice, &[]).await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
}

#[tokio::test]
async fn a_file_moved_under_a_hidden_folder_hides_all_its_versions() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    let node_id = node_id_of(&app, "/docs/pub/a.md").await;
    move_as(&app.root(), &app, "/docs/pub/a.md", "/docs/team/a.md").await;
    restrict(&app, "/docs/team", "bob").await;

    let alice = historian(&app, "alice");
    for query in [by_path("/docs/team/a.md"), by_node(node_id)] {
        assert_refused(
            versions_query(&alice, &query).await,
            404,
            ErrorCode::NotFound,
        )
        .await;
    }
    let bob = versions(&historian(&app, "bob"), &by_path("/docs/team/a.md")).await;
    assert_eq!(
        paths(&bob),
        ["/docs/team/a.md", "/docs/pub/a.md"],
        "the version written at the open path follows the file"
    );
}

#[tokio::test]
async fn a_version_written_under_a_hidden_carrier_shows_after_the_file_moves_to_a_readable_folder()
{
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    restrict(&app, "/docs/team", "bob").await;
    seed(&app, "/docs/team/a.md", "secret draft").await;
    move_as(&app.root(), &app, "/docs/team/a.md", "/docs/pub/a.md").await;

    let list = versions(&historian(&app, "alice"), &by_path("/docs/pub/a.md")).await;
    assert_eq!(kinds(&list), [VersionKind::Move, VersionKind::Create]);
    assert_eq!(paths(&list), ["/docs/pub/a.md", "/docs/team/a.md"]);
    assert!(list.versions.iter().all(|v| v.has_content));
}

#[tokio::test]
async fn a_deleted_file_follows_the_carrier_recorded_on_its_delete() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    restrict(&app, "/docs/team", "bob").await;
    let hidden_last = node_id_of(&app, "/docs/team/gone.md").await;
    delete(&app, "/docs/team/gone.md").await;
    let open_last = node_id_of(&app, "/docs/team/moved.md").await;
    move_as(
        &app.root(),
        &app,
        "/docs/team/moved.md",
        "/docs/pub/moved.md",
    )
    .await;
    delete(&app, "/docs/pub/moved.md").await;

    let alice = historian(&app, "alice");
    assert_refused(
        versions_query(&alice, &by_node(hidden_last)).await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    let bob = versions(&historian(&app, "bob"), &by_node(hidden_last)).await;
    assert_eq!(kinds(&bob), [VersionKind::Delete, VersionKind::Create]);
    let list = versions(&alice, &by_node(open_last)).await;
    assert_eq!(
        paths(&list),
        [
            "/docs/pub/moved.md",
            "/docs/pub/moved.md",
            "/docs/team/moved.md"
        ],
        "every version shows, the one written in the hidden folder too"
    );
}

#[tokio::test]
async fn a_restricted_folder_deleted_with_its_files_hides_them_from_all_but_admins() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    restrict(&app, "/docs/team", "bob").await;
    let hidden = node_id_of(&app, "/docs/team/plan.md").await;
    let open = node_id_of(&app, "/docs/pub/note.md").await;
    let removed = delete_folder(app.root(), "/docs/team").await;
    assert_eq!(removed.status(), 200, "{}", removed.text().await.unwrap());
    invariant::check(&app, None).await;
    delete(&app, "/docs/pub/note.md").await;

    for reader in ["alice", "bob"] {
        assert_refused(
            versions_query(&historian(&app, reader), &by_node(hidden)).await,
            404,
            ErrorCode::NotFound,
        )
        .await;
        let list = versions(&historian(&app, reader), &by_node(open)).await;
        assert_eq!(kinds(&list), [VersionKind::Delete, VersionKind::Create]);
    }
    let admin = versions(&app.root(), &by_node(hidden)).await;
    assert_eq!(kinds(&admin), [VersionKind::Delete, VersionKind::Create]);
    let admin = versions(&app.root(), &by_node(open)).await;
    assert_eq!(kinds(&admin), [VersionKind::Delete, VersionKind::Create]);
}

#[tokio::test]
async fn changes_keep_the_recorded_and_current_carrier_rule() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    restrict(&app, "/docs/team", "bob").await;
    seed(&app, "/docs/team/a.md", "x").await;
    remove_acl(&app, "/docs/team").await;
    seed(&app, "/docs/later/b.md", "y").await;
    restrict(&app, "/docs/later", "bob").await;

    let alice = historian(&app, "alice");
    let log = changes(&alice, "/docs").await;
    let shown: Vec<&str> = log
        .changes
        .iter()
        .filter_map(|c| c.path.as_ref().map(|path| path.as_str()))
        .collect();
    assert!(
        !shown.contains(&"/docs/team/a.md"),
        "its recorded carrier is hidden: {shown:?}"
    );
    assert!(
        !shown.contains(&"/docs/later/b.md"),
        "its current carrier is hidden: {shown:?}"
    );
    assert_eq!(
        paths(&versions(&alice, &by_path("/docs/team/a.md")).await),
        ["/docs/team/a.md"],
        "the version list checks the current carrier only"
    );
}

#[tokio::test]
async fn token_paths_apply_to_versions_for_admins_too() {
    let app = TestApp::spawn().await;
    let jwt = app.issuer();
    let admin = app.with_token(&jwt.admin_token(&app.tenant));
    let policy = admin
        .request(Method::PUT, ANCHORS)
        .json(&json!({"path": "/docs", "history": "on", "window_days": 30}))
        .send()
        .await
        .unwrap();
    assert_eq!(policy.status(), 200);
    let node_id = admin
        .seed_text("/docs/out/a.md", "x")
        .await
        .node_id
        .unwrap();
    invariant::check(&app, None).await;
    move_as(&admin, &app, "/docs/out/a.md", "/docs/work/a.md").await;

    let fenced =
        app.with_token(&jwt.token(&app.tenant, "agent", ADMIN_SCOPES, Some(&["/docs/work"])));
    let list = versions(&fenced, &by_path("/docs/work/a.md")).await;
    assert_eq!(paths(&list), ["/docs/work/a.md"]);
    let list = versions(&fenced, &by_node(node_id)).await;
    assert_eq!(paths(&list), ["/docs/work/a.md"]);
    let outside = assert_refused(
        versions_query(&fenced, &by_path("/docs/out/a.md")).await,
        403,
        ErrorCode::Forbidden,
    )
    .await;
    assert_eq!(outside.message, OUTSIDE_PATHS);
    let unfenced = versions(&admin, &by_node(node_id)).await;
    assert_eq!(paths(&unfenced), ["/docs/work/a.md", "/docs/out/a.md"]);
}

#[tokio::test]
async fn purge_rows_are_admin_only() {
    let app = TestApp::spawn().await;
    seed(&app, "/docs/a.md", "x").await;
    app.owner_sql(
        "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id,
                              principal, actor)
         SELECT $1, gen_random_uuid(), id, 'purge', '/docs', acl_node_id, 'root', 'root'
         FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .await;
    invariant::check(&app, None).await;

    let ops = |log: &ChangesResponse| log.changes.iter().map(|c| c.op).collect::<Vec<_>>();
    let alice = ops(&changes(&historian(&app, "alice"), "/docs").await);
    assert_eq!(alice, [ChangeOp::Create]);
    let root = ops(&changes(&app.root(), "/docs").await);
    assert_eq!(root, [ChangeOp::Purge, ChangeOp::Create]);
}
