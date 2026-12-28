//! The change log, and file history: the policy, versions and folder rows, each checked
//! against the content invariant (`invariant::check`) after every step.

mod access;
mod at;
mod expiry;
mod folders;
pub(crate) mod invariant;
mod moves;
pub(crate) mod policy;
mod purge;
mod random;
pub(crate) mod restore;
mod restore_acl;
pub(crate) mod write;

use crate::common;

use common::{ADMIN_SCOPES, Actor, TestApp, p};
use mindmount_proto::api::{
    AclEntry, ChangesResponse, CreateLinkRequest, EditRequest, MoveRequest, PrincipalType,
    SetAclRequest,
};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::types::ChangeOp;
use mindmount_server::store::access::OUTSIDE_PATHS;
use reqwest::Method;

/// A non-admin who may read files and their history.
const HISTORY_READER: &str = "fs:read fs:history";

fn historian<'a>(app: &'a TestApp, principal: &str) -> Actor<'a> {
    app.user(principal).scope(HISTORY_READER)
}

async fn changes(actor: Actor<'_>, path: &str, recursive: bool) -> ChangesResponse {
    let query = [
        ("path", path.to_owned()),
        ("recursive", recursive.to_string()),
    ];
    let response = actor
        .request(Method::GET, "/v1/changes")
        .query(&query)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

fn ops(log: &ChangesResponse) -> Vec<&str> {
    log.changes.iter().map(|c| c.op.as_str()).collect()
}

async fn move_as_root(app: &TestApp, from: &str, to: &str) {
    let body = MoveRequest {
        from: p(from),
        to: p(to),
        overwrite: false,
        target_if_match: None,
        executable: None,
    };
    assert_eq!(app.root().move_path(&body).await.status(), 200);
}

#[tokio::test]
async fn file_and_folder_logs_newest_first_including_moves() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/f/a.md", "one").await;
    app.root().seed_text("/f/a.md", "two").await;
    let edit = EditRequest {
        path: p("/f/a.md"),
        old: "two".into(),
        new: "three".into(),
        replace_all: false,
        if_version: None,
    };
    let edited = app
        .root()
        .request(Method::POST, "/v1/edit")
        .json(&edit)
        .send()
        .await
        .unwrap();
    assert_eq!(edited.status(), 200);
    assert_eq!(
        ops(&changes(app.root(), "/f/a.md", false).await),
        vec!["edit", "write", "create"]
    );

    move_as_root(&app, "/f/a.md", "/g/a.md").await;
    let folder = changes(app.root(), "/f", true).await;
    assert_eq!(folder.changes[0].op, ChangeOp::Move);
    assert_eq!(
        folder.changes[0].old_path.as_ref().unwrap().as_str(),
        "/f/a.md"
    );
    assert_eq!(folder.changes[0].path.as_ref().unwrap().as_str(), "/g/a.md");
    assert!(!folder.changes[0].redacted);
}

/// The change log, as the root, for `/q` and below with these extra filters.
async fn q_changes_filtered(app: &TestApp, filters: &[(&str, &str)]) -> ChangesResponse {
    let mut query = vec![("path", "/q"), ("recursive", "true")];
    query.extend_from_slice(filters);
    let response = app
        .root()
        .request(Method::GET, "/v1/changes")
        .query(&query)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

#[tokio::test]
async fn changes_filter_by_principal_and_actor() {
    let app = TestApp::spawn().await;
    app.user("alice").seed_text("/q/a.md", "a").await;
    app.user("alice")
        .act("claude-code")
        .seed_text("/q/b.md", "b")
        .await;
    app.user("bob").seed_text("/q/c.md", "c").await;

    let by_principal = q_changes_filtered(&app, &[("principal", "alice")]).await;
    assert_eq!(by_principal.changes.len(), 2);
    let by_actor = q_changes_filtered(&app, &[("actor", "claude-code")]).await;
    assert_eq!(by_actor.changes.len(), 1);
    let both = q_changes_filtered(&app, &[("principal", "alice"), ("actor", "alice")]).await;
    assert_eq!(both.changes.len(), 1);
    assert_eq!(both.changes[0].path.as_ref().unwrap().as_str(), "/q/a.md");

    let all = q_changes_filtered(&app, &[]).await;
    assert_eq!(all.changes.len(), 3);
    for change in &all.changes {
        assert!(!change.principal.is_empty() && !change.actor.is_empty());
    }
    let agent = by_actor.changes[0].clone();
    assert_eq!(
        (agent.principal.as_str(), agent.actor.as_str()),
        ("alice", "claude-code")
    );
}

async fn changes_with_op_filter(app: &TestApp, op: &str) -> reqwest::Response {
    app.root()
        .request(Method::GET, "/v1/changes")
        .query(&[("path", "/f"), ("recursive", "true"), ("op", op)])
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn the_op_filter_returns_only_that_operation() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/f/a.md", "one").await;
    app.root().seed_text("/f/a.md", "two").await;
    move_as_root(&app, "/f/a.md", "/f/b.md").await;

    let response = changes_with_op_filter(&app, "move").await;
    assert_eq!(response.status(), 200);
    let log: ChangesResponse = response.json().await.unwrap();
    assert_eq!(ops(&log), vec!["move"]);
}

#[tokio::test]
async fn an_unknown_op_filter_is_rejected_as_a_bad_request() {
    let app = TestApp::spawn().await;
    let response = changes_with_op_filter(&app, "teleport").await;
    assert_eq!(response.status(), 400);
}

#[tokio::test]
async fn revoking_access_hides_history_even_through_a_new_carrier() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/team/x.md", "x").await;
    assert_eq!(
        changes(historian(&app, "alice"), "/team", true)
            .await
            .changes
            .len(),
        1
    );
    app.restrict("/team", "bob").await;
    assert!(
        changes(historian(&app, "alice"), "/team", true)
            .await
            .changes
            .is_empty()
    );
    assert_eq!(
        changes(historian(&app, "bob"), "/team", true)
            .await
            .changes
            .len(),
        1,
        "acl row hidden from non-admins"
    );
}

#[tokio::test]
async fn rows_whose_recorded_carrier_is_gone_are_admin_only() {
    let app = TestApp::spawn().await;
    app.restrict("/team", "alice").await;
    app.root().seed_text("/team/x.md", "x").await;
    assert_eq!(
        ops(&changes(historian(&app, "alice"), "/team", true).await),
        vec!["create"]
    );

    let removed = app
        .root()
        .request(Method::DELETE, "/v1/acl")
        .query(&[("path", "/team")])
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), 204);
    assert!(
        changes(historian(&app, "alice"), "/team", true)
            .await
            .changes
            .is_empty()
    );
    assert!(ops(&changes(app.root(), "/team", true).await).contains(&"create"));
}

#[tokio::test]
async fn moves_out_of_a_restricted_folder_are_redacted() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/team/x.md", "x").await;
    app.restrict("/team", "bob").await;
    move_as_root(&app, "/team/x.md", "/pub/x.md").await;
    let log = changes(historian(&app, "alice"), "/pub", true).await;
    let moved = log.changes.iter().find(|c| c.op == ChangeOp::Move).unwrap();
    assert!(moved.redacted);
    assert!(moved.old_path.is_none());
    assert_eq!(moved.path.as_ref().unwrap().as_str(), "/pub/x.md");
}

#[tokio::test]
async fn moves_into_a_restricted_folder_show_the_departure_only() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/pub/y.md", "y").await;
    app.restrict("/team", "bob").await;
    move_as_root(&app, "/pub/y.md", "/team/y.md").await;
    let log = changes(historian(&app, "alice"), "/pub", true).await;
    let moved = log
        .changes
        .iter()
        .find(|c| c.op == ChangeOp::Move)
        .expect("the departure stays visible");
    assert!(moved.redacted);
    assert!(moved.path.is_none());
    assert_eq!(moved.old_path.as_ref().unwrap().as_str(), "/pub/y.md");
    assert!(
        !ops(&log).contains(&"create"),
        "the file's earlier rows follow its current carrier"
    );
}

fn moves(log: &ChangesResponse) -> usize {
    log.changes
        .iter()
        .filter(|c| c.op == ChangeOp::Move)
        .count()
}

#[tokio::test]
async fn a_hidden_destination_does_not_select_the_move() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/pub/y.md", "y").await;
    app.restrict("/team", "bob").await;
    let body = MoveRequest {
        from: p("/pub/y.md"),
        to: p("/team/y.md"),
        overwrite: false,
        target_if_match: None,
        executable: None,
    };
    let moved = app
        .root()
        .request(Method::POST, "/v1/move")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(moved.status(), 200);

    let alice = || historian(&app, "alice");
    assert_eq!(moves(&changes(alice(), "/team/y.md", false).await), 0);
    assert_eq!(moves(&changes(alice(), "/team", true).await), 0);
    let departure = changes(alice(), "/pub", true).await;
    let row = departure
        .changes
        .iter()
        .find(|c| c.op == ChangeOp::Move)
        .unwrap();
    assert!(row.redacted);
}

#[tokio::test]
async fn a_hidden_origin_does_not_select_the_move() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/team/x.md", "x").await;
    app.restrict("/team", "bob").await;
    move_as_root(&app, "/team/x.md", "/pub/x.md").await;
    assert_eq!(
        moves(&changes(historian(&app, "alice"), "/team", true).await),
        0
    );
    assert_eq!(
        moves(&changes(historian(&app, "alice"), "/team/x.md", false).await),
        0
    );
    assert_eq!(
        moves(&changes(historian(&app, "alice"), "/pub", true).await),
        1
    );
}

#[tokio::test]
async fn acl_rows_are_admin_only_and_pages_chain() {
    let app = TestApp::spawn().await;
    for i in 0..5 {
        app.root().seed_text(&format!("/d/f{i}.md"), "x").await;
    }
    app.restrict("/d", "alice").await;
    assert!(!ops(&changes(historian(&app, "alice"), "/d", true).await).contains(&"acl"));
    assert!(ops(&changes(app.root(), "/d", true).await).contains(&"acl"));

    let first: ChangesResponse = app
        .root()
        .request(Method::GET, "/v1/changes")
        .query(&[("path", "/d"), ("recursive", "true"), ("limit", "2")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(first.changes.len(), 2);
    let cursor = first.next_cursor.unwrap();
    let second: ChangesResponse = app
        .root()
        .request(Method::GET, "/v1/changes")
        .query(&[
            ("path", "/d".to_owned()),
            ("recursive", "true".to_owned()),
            ("limit", "2".to_owned()),
            ("cursor", cursor.to_string()),
        ])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!second.changes.is_empty());
    assert!(second.changes.iter().all(|c| c.id < cursor));
}

#[tokio::test]
async fn a_hidden_link_does_not_reveal_its_targets_history() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/shared/doc.md", "x").await;
    app.restrict("/kb/sec", "bob").await;
    app.link("/kb/sec/alias", "/shared", true).await;

    let hidden = historian(&app, "alice")
        .request(Method::GET, "/v1/changes")
        .query(&[("path", "/kb/sec/alias"), ("recursive", "true")])
        .send()
        .await
        .unwrap();
    common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
    let through_link = changes(historian(&app, "bob"), "/kb/sec/alias", true).await;
    assert_eq!(
        through_link.changes[0].path.as_ref().unwrap().as_str(),
        "/shared/doc.md",
        "history is stored at the physical path"
    );
}

#[tokio::test]
async fn link_rows_hide_targets_the_caller_cannot_read() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/secret/plan.md", "x").await;
    app.restrict("/secret", "bob").await;
    app.link("/me/s", "/secret", false).await;

    let alice_log = changes(historian(&app, "alice"), "/me", true).await;
    assert_eq!(ops(&alice_log), vec!["link"]);
    let text = serde_json::to_string(&alice_log).unwrap();
    assert!(!text.contains("/secret"), "{text}");

    let root_log = changes(app.root(), "/me", true).await;
    assert_eq!(
        root_log.changes[0].context.as_ref().unwrap()["target"],
        "/secret"
    );
}

async fn put_as(app: &TestApp, token: &str, path: &str) {
    app.with_token(token).seed_text(path, "x").await;
}

async fn changes_as(app: &TestApp, token: &str, query: &[(&str, &str)]) -> reqwest::Response {
    app.bearer(token, Method::GET, "/v1/changes")
        .query(query)
        .send()
        .await
        .unwrap()
}

/// A JWT app with an unrestricted admin token for setting things up.
async fn jwt_app() -> (TestApp, String) {
    let app = TestApp::spawn().await;
    let admin = app.issuer().admin_token(&app.tenant);
    (app, admin)
}

#[tokio::test]
async fn the_token_paths_fence_the_requested_and_the_physical_path() {
    let (app, admin) = jwt_app().await;
    let jwt = app.issuer();
    put_as(&app, &admin, "/private/plan.md").await;
    put_as(&app, &admin, "/work/notes.md").await;
    let body = CreateLinkRequest {
        path: p("/work/alias"),
        target: p("/private"),
        traverse: true,
    };
    let created = app
        .bearer(&admin, Method::POST, "/v1/links")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);

    let fenced = jwt.token(&app.tenant, "agent", ADMIN_SCOPES, Some(&["/work"]));
    let outside = changes_as(&app, &fenced, &[("path", "/private")]).await;
    let refused = common::assert_refused(outside, 403, ErrorCode::Forbidden).await;
    assert_eq!(refused.message, OUTSIDE_PATHS);
    let through_link = changes_as(&app, &fenced, &[("path", "/work/alias")]).await;
    let refused = common::assert_refused(through_link, 403, ErrorCode::Forbidden).await;
    assert_eq!(refused.message, OUTSIDE_PATHS);

    let log: ChangesResponse =
        changes_as(&app, &fenced, &[("path", "/work"), ("recursive", "true")])
            .await
            .json()
            .await
            .unwrap();
    assert_eq!(ops(&log), vec!["link", "create"]);
    let text = serde_json::to_string(&log).unwrap();
    assert!(
        !text.contains("/private"),
        "the link row names its target: {text}"
    );
}

#[tokio::test]
async fn moves_from_outside_the_token_paths_redact_or_hide_the_outside_side() {
    let (app, admin) = jwt_app().await;
    let jwt = app.issuer();
    put_as(&app, &admin, "/out/a.md").await;
    let body = MoveRequest {
        from: p("/out/a.md"),
        to: p("/work/a.md"),
        overwrite: false,
        target_if_match: None,
        executable: None,
    };
    let moved = app
        .bearer(&admin, Method::POST, "/v1/move")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(moved.status(), 200);

    let fenced = jwt.token(&app.tenant, "agent", HISTORY_READER, Some(&["/work"]));
    let log: ChangesResponse =
        changes_as(&app, &fenced, &[("path", "/work"), ("recursive", "true")])
            .await
            .json()
            .await
            .unwrap();
    assert_eq!(ops(&log), vec!["move"]);
    assert!(log.changes[0].redacted);
    assert!(log.changes[0].old_path.is_none());
    assert_eq!(log.changes[0].path.as_ref().unwrap().as_str(), "/work/a.md");
}

#[tokio::test]
async fn a_page_filtered_entirely_still_carries_a_cursor() {
    let (app, admin) = jwt_app().await;
    let jwt = app.issuer();
    put_as(&app, &admin, "/work/keep.md").await;
    for i in 0..3 {
        let from = format!("/out/f{i}.md");
        put_as(&app, &admin, &from).await;
        let body = MoveRequest {
            from: p(&from),
            to: p(&format!("/work/sub/f{i}.md")),
            overwrite: false,
            target_if_match: None,
            executable: None,
        };
        let moved = app
            .bearer(&admin, Method::POST, "/v1/move")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(moved.status(), 200);
    }
    let acl = SetAclRequest {
        path: p("/work/sub"),
        entries: vec![AclEntry {
            principal_type: PrincipalType::User,
            principal_id: "bob".into(),
            can_read: true,
            can_write: true,
        }],
    };
    let restricted = app
        .bearer(&admin, Method::PUT, "/v1/acl")
        .json(&acl)
        .send()
        .await
        .unwrap();
    assert_eq!(restricted.status(), 200);

    // The moves' new sides now sit under a carrier Alice cannot read, and their old sides
    // lie outside her paths: each move row reaches Rust and is dropped there.
    let alice = jwt.token(&app.tenant, "alice", HISTORY_READER, Some(&["/work"]));
    let query = [("path", "/work"), ("recursive", "true"), ("limit", "2")];
    let first: ChangesResponse = changes_as(&app, &alice, &query).await.json().await.unwrap();
    assert!(first.changes.is_empty());
    let cursor = first.next_cursor.expect("more rows follow").to_string();
    let mut next_query = query.to_vec();
    next_query.push(("cursor", &cursor));
    let second: ChangesResponse = changes_as(&app, &alice, &next_query)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(ops(&second), vec!["create"]);
    assert_eq!(
        second.changes[0].path.as_ref().unwrap().as_str(),
        "/work/keep.md"
    );
    assert_eq!(second.next_cursor, None);
}

const LARGE_LOG_ROWS: i64 = 300_000;

/// A recursive query over a huge log is bounded by the search time budget: when it runs
/// out, the answer is 503 with Retry-After, not a request that runs for as long as it takes.
#[tokio::test]
async fn the_change_log_query_is_bounded_by_the_time_budget() {
    let app = TestApp::spawn_with(|config| {
        config.limits.search.search_time_budget = std::time::Duration::from_millis(1)
    })
    .await;
    app.root().seed_text("/big/seed.md", "x").await;
    app.owner_sql(&format!(
        "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id,
                              principal, actor)
         SELECT $1, gen_random_uuid(), gen_random_uuid(), 'write', '/big/f' || i,
                (SELECT id FROM nodes WHERE tenant_id = $1 AND path = '/'), 'seed', 'seed'
         FROM generate_series(1, {LARGE_LOG_ROWS}) i"
    ))
    .await;
    let response = app
        .root()
        .request(Method::GET, "/v1/changes")
        .query(&[("path", "/big"), ("recursive", "true"), ("actor", "nobody")])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    assert!(response.headers().contains_key("retry-after"));
    let error: serde_json::Value = response.json().await.unwrap();
    assert!(
        error["message"].as_str().unwrap().contains("time budget"),
        "{error}"
    );
}
