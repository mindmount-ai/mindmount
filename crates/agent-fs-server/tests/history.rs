mod common;

use agent_fs_proto::api::{
    AclEntry, ChangesResponse, CreateLinkRequest, EditRequest, MoveRequest, PrincipalType,
    SetAclRequest,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{ADMIN_SCOPES, Actor, JwtIssuer, TestApp, link, p, restrict};
use reqwest::Method;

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
    };
    let response = app
        .root()
        .request(Method::POST, "/v1/move")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn file_and_folder_logs_newest_first_including_moves() {
    let app = TestApp::spawn().await;
    app.root().put_text("/f/a.md", "one").await;
    app.root().put_text("/f/a.md", "two").await;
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
    assert_eq!(folder.changes[0].op, "move");
    assert_eq!(
        folder.changes[0].old_path.as_ref().unwrap().as_str(),
        "/f/a.md"
    );
    assert_eq!(folder.changes[0].path.as_ref().unwrap().as_str(), "/g/a.md");
    assert!(!folder.changes[0].redacted);
}

#[tokio::test]
async fn revoking_access_hides_history_even_through_a_new_carrier() {
    let app = TestApp::spawn().await;
    app.root().put_text("/team/x.md", "x").await;
    assert_eq!(
        changes(app.user("alice"), "/team", true)
            .await
            .changes
            .len(),
        1
    );
    restrict(&app, "/team", "bob").await;
    assert!(
        changes(app.user("alice"), "/team", true)
            .await
            .changes
            .is_empty()
    );
    assert_eq!(
        changes(app.user("bob"), "/team", true).await.changes.len(),
        1,
        "acl row hidden from non-admins"
    );
}

#[tokio::test]
async fn rows_whose_recorded_carrier_is_gone_are_admin_only() {
    let app = TestApp::spawn().await;
    restrict(&app, "/team", "alice").await;
    app.root().put_text("/team/x.md", "x").await;
    assert_eq!(
        ops(&changes(app.user("alice"), "/team", true).await),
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
        changes(app.user("alice"), "/team", true)
            .await
            .changes
            .is_empty()
    );
    assert!(ops(&changes(app.root(), "/team", true).await).contains(&"create"));
}

#[tokio::test]
async fn moves_out_of_a_restricted_folder_are_redacted() {
    let app = TestApp::spawn().await;
    app.root().put_text("/team/x.md", "x").await;
    restrict(&app, "/team", "bob").await;
    move_as_root(&app, "/team/x.md", "/pub/x.md").await;
    let log = changes(app.user("alice"), "/pub", true).await;
    let moved = log.changes.iter().find(|c| c.op == "move").unwrap();
    assert!(moved.redacted);
    assert!(moved.old_path.is_none());
    assert_eq!(moved.path.as_ref().unwrap().as_str(), "/pub/x.md");
}

#[tokio::test]
async fn moves_into_a_restricted_folder_show_the_departure_only() {
    let app = TestApp::spawn().await;
    app.root().put_text("/pub/y.md", "y").await;
    restrict(&app, "/team", "bob").await;
    move_as_root(&app, "/pub/y.md", "/team/y.md").await;
    let log = changes(app.user("alice"), "/pub", true).await;
    let moved = log
        .changes
        .iter()
        .find(|c| c.op == "move")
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
    log.changes.iter().filter(|c| c.op == "move").count()
}

#[tokio::test]
async fn a_hidden_destination_does_not_select_the_move() {
    let app = TestApp::spawn().await;
    app.root().put_text("/pub/y.md", "y").await;
    restrict(&app, "/team", "bob").await;
    let body = MoveRequest {
        from: p("/pub/y.md"),
        to: p("/team/y.md"),
        overwrite: false,
    };
    let moved = app
        .root()
        .request(Method::POST, "/v1/move")
        .header(
            "x-agent-fs-context",
            STANDARD.encode(r#"{"note":"to /team/y.md"}"#),
        )
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(moved.status(), 200);

    let alice = || app.user("alice");
    assert_eq!(moves(&changes(alice(), "/team/y.md", false).await), 0);
    assert_eq!(moves(&changes(alice(), "/team", true).await), 0);
    let departure = changes(alice(), "/pub", true).await;
    let row = departure.changes.iter().find(|c| c.op == "move").unwrap();
    assert!(row.redacted);
    assert!(
        row.context.is_none(),
        "a writer's context may name the hidden side"
    );
    let root_log = changes(app.root(), "/pub", true).await;
    assert!(root_log.changes[0].context.is_some());
}

#[tokio::test]
async fn a_hidden_origin_does_not_select_the_move() {
    let app = TestApp::spawn().await;
    app.root().put_text("/team/x.md", "x").await;
    restrict(&app, "/team", "bob").await;
    move_as_root(&app, "/team/x.md", "/pub/x.md").await;
    assert_eq!(moves(&changes(app.user("alice"), "/team", true).await), 0);
    assert_eq!(
        moves(&changes(app.user("alice"), "/team/x.md", false).await),
        0
    );
    assert_eq!(moves(&changes(app.user("alice"), "/pub", true).await), 1);
}

#[tokio::test]
async fn acl_rows_are_admin_only_and_pages_chain() {
    let app = TestApp::spawn().await;
    for i in 0..5 {
        app.root().put_text(&format!("/d/f{i}.md"), "x").await;
    }
    restrict(&app, "/d", "alice").await;
    assert!(!ops(&changes(app.user("alice"), "/d", true).await).contains(&"acl"));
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
    app.root().put_text("/shared/doc.md", "x").await;
    restrict(&app, "/kb/sec", "bob").await;
    link(&app, "/kb/sec/alias", "/shared", true).await;

    let hidden = app
        .user("alice")
        .request(Method::GET, "/v1/changes")
        .query(&[("path", "/kb/sec/alias"), ("recursive", "true")])
        .send()
        .await
        .unwrap();
    assert_eq!(hidden.status(), 404);
    let through_link = changes(app.user("bob"), "/kb/sec/alias", true).await;
    assert_eq!(
        through_link.changes[0].path.as_ref().unwrap().as_str(),
        "/shared/doc.md",
        "history is stored at the physical path"
    );
}

#[tokio::test]
async fn link_rows_hide_targets_the_caller_cannot_read() {
    let app = TestApp::spawn().await;
    app.root().put_text("/secret/plan.md", "x").await;
    restrict(&app, "/secret", "bob").await;
    link(&app, "/me/s", "/secret", false).await;

    let alice_log = changes(app.user("alice"), "/me", true).await;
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
    let response = app
        .bearer(token, Method::PUT, &Actor::file_url(path))
        .header("content-type", "text/markdown")
        .body("x")
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{path}");
}

async fn changes_as(app: &TestApp, token: &str, query: &[(&str, &str)]) -> reqwest::Response {
    app.bearer(token, Method::GET, "/v1/changes")
        .query(query)
        .send()
        .await
        .unwrap()
}

/// A JWT app with an unrestricted admin token for setting things up.
async fn jwt_app() -> (TestApp, JwtIssuer, String) {
    let (app, jwt) = TestApp::spawn_jwt().await;
    let admin = jwt.token(&app.tenant, "setup", ADMIN_SCOPES, None);
    (app, jwt, admin)
}

#[tokio::test]
async fn the_token_paths_fence_the_requested_and_the_physical_path() {
    let (app, jwt, admin) = jwt_app().await;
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
    assert_eq!(outside.status(), 403);
    let through_link = changes_as(&app, &fenced, &[("path", "/work/alias")]).await;
    assert_eq!(through_link.status(), 403);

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
    let (app, jwt, admin) = jwt_app().await;
    put_as(&app, &admin, "/out/a.md").await;
    let body = MoveRequest {
        from: p("/out/a.md"),
        to: p("/work/a.md"),
        overwrite: false,
    };
    let moved = app
        .bearer(&admin, Method::POST, "/v1/move")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(moved.status(), 200);

    let fenced = jwt.token(&app.tenant, "agent", "fs:read", Some(&["/work"]));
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
    let (app, jwt, admin) = jwt_app().await;
    put_as(&app, &admin, "/work/keep.md").await;
    for i in 0..3 {
        let from = format!("/out/f{i}.md");
        put_as(&app, &admin, &from).await;
        let body = MoveRequest {
            from: p(&from),
            to: p(&format!("/work/sub/f{i}.md")),
            overwrite: false,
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
    let alice = jwt.token(&app.tenant, "alice", "fs:read", Some(&["/work"]));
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
