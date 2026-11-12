use crate::common;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{ADMIN_SCOPES, Actor, JwtIssuer, TestApp, count, p};
use mindmount_proto::api::{
    AclEntry, ChangesResponse, CreateLinkRequest, EditRequest, MoveRequest, PrincipalType,
    PutAnchorRequest, RestoreRequest, SetAclRequest, TenantSettings, VersionsResponse,
};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{ChangeId, NodeId, Version};
use mindmount_proto::types::{ChangeOp, EntryMeta};
use mindmount_proto::wire::CONTEXT_HEADER;
use mindmount_server::store::access::OUTSIDE_PATHS;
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
        target_if_match: None,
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
        changes(app.user("alice"), "/team", true)
            .await
            .changes
            .len(),
        1
    );
    app.restrict("/team", "bob").await;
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
    app.restrict("/team", "alice").await;
    app.root().seed_text("/team/x.md", "x").await;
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
    app.root().seed_text("/team/x.md", "x").await;
    app.restrict("/team", "bob").await;
    move_as_root(&app, "/team/x.md", "/pub/x.md").await;
    let log = changes(app.user("alice"), "/pub", true).await;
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
    let log = changes(app.user("alice"), "/pub", true).await;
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
    };
    let moved = app
        .root()
        .request(Method::POST, "/v1/move")
        .header(
            CONTEXT_HEADER,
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
    let row = departure
        .changes
        .iter()
        .find(|c| c.op == ChangeOp::Move)
        .unwrap();
    assert!(row.redacted);
    assert!(
        row.context.is_none(),
        "a writer's context may name the hidden side"
    );
    let root_log = changes(app.root(), "/pub", true).await;
    assert_eq!(
        root_log.changes[0].context,
        Some(serde_json::json!({"note": "to /team/y.md"})),
        "root sees the writer's context"
    );
}

#[tokio::test]
async fn a_hidden_origin_does_not_select_the_move() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/team/x.md", "x").await;
    app.restrict("/team", "bob").await;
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
        app.root().seed_text(&format!("/d/f{i}.md"), "x").await;
    }
    app.restrict("/d", "alice").await;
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
    app.root().seed_text("/shared/doc.md", "x").await;
    app.restrict("/kb/sec", "bob").await;
    app.link("/kb/sec/alias", "/shared", true).await;

    let hidden = app
        .user("alice")
        .request(Method::GET, "/v1/changes")
        .query(&[("path", "/kb/sec/alias"), ("recursive", "true")])
        .send()
        .await
        .unwrap();
    common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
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
    app.root().seed_text("/secret/plan.md", "x").await;
    app.restrict("/secret", "bob").await;
    app.link("/me/s", "/secret", false).await;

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
async fn jwt_app() -> (TestApp, JwtIssuer, String) {
    let (app, jwt) = TestApp::spawn_jwt().await;
    let admin = jwt.admin_token(&app.tenant);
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
    let (app, jwt, admin) = jwt_app().await;
    put_as(&app, &admin, "/out/a.md").await;
    let body = MoveRequest {
        from: p("/out/a.md"),
        to: p("/work/a.md"),
        overwrite: false,
        target_if_match: None,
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
            target_if_match: None,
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
        "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id, actor)
         SELECT $1, gen_random_uuid(), gen_random_uuid(), 'write', '/big/f' || i,
                (SELECT id FROM nodes WHERE tenant_id = $1 AND path = '/'), 'seed'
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

async fn versions(actor: Actor<'_>, query: &[(&str, String)]) -> reqwest::Response {
    actor
        .request(Method::GET, "/v1/versions")
        .query(query)
        .send()
        .await
        .unwrap()
}

async fn versions_at(actor: Actor<'_>, path: &str) -> VersionsResponse {
    let response = versions(actor, &[("path", path.to_owned())]).await;
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

async fn restore(actor: Actor<'_>, body: &RestoreRequest) -> reqwest::Response {
    actor
        .request(Method::POST, "/v1/restore")
        .json(body)
        .send()
        .await
        .unwrap()
}

fn snapshot_url(path: &str, change_id: ChangeId) -> String {
    format!("{}?at_change={change_id}", Actor::file_url(path))
}

#[tokio::test]
async fn lists_versions_and_reads_a_snapshot() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    app.root().seed_text("/kept/a.md", "v1").await;
    app.root().seed_text("/kept/a.md", "v2").await;
    let listed = versions_at(app.root(), "/kept/a.md").await;
    assert_eq!(listed.versions.len(), 2);
    let first = listed.versions.last().unwrap().change_id;
    let old = app
        .root()
        .request(Method::GET, &snapshot_url("/kept/a.md", first))
        .send()
        .await
        .unwrap();
    assert_eq!(old.status(), 200);
    assert_eq!(old.text().await.unwrap(), "v1");

    let head = app
        .root()
        .request(Method::HEAD, &snapshot_url("/kept/a.md", first))
        .send()
        .await
        .unwrap();
    let node_id = listed.node_id;
    assert_eq!(
        head.headers()["etag"].to_str().unwrap(),
        format!("\"{node_id}:c{first}\"")
    );
    assert_eq!(head.headers()["content-length"].to_str().unwrap(), "2");
}

#[tokio::test]
async fn snapshots_of_a_previous_file_at_the_same_path_are_not_served() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    app.root().seed_text("/kept/a.md", "old file").await;
    let old_change = versions_at(app.root(), "/kept/a.md").await.versions[0].change_id;
    app.root().delete_file("/kept/a.md").await;
    app.root().seed_text("/kept/a.md", "new file").await;
    let response = app
        .root()
        .request(Method::GET, &snapshot_url("/kept/a.md", old_change))
        .send()
        .await
        .unwrap();
    common::assert_refused(response, 404, ErrorCode::NotFound).await;
}

#[tokio::test]
async fn deleted_files_are_found_by_node_id_and_restored() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    let created: EntryMeta = app
        .root()
        .put_text("/kept/gone.md", "precious")
        .await
        .json()
        .await
        .unwrap();
    app.root().delete_file("/kept/gone.md").await;
    let listed: VersionsResponse = versions(
        app.root(),
        &[("node_id", created.node_id.unwrap().to_string())],
    )
    .await
    .json()
    .await
    .unwrap();
    let change_id = listed.versions[0].change_id;

    let no_path = restore(
        app.root(),
        &RestoreRequest {
            change_id,
            path: None,
            if_version: None,
        },
    )
    .await;
    common::assert_refused(no_path, 400, ErrorCode::InvalidRequest).await;
    let restored = restore(
        app.root(),
        &RestoreRequest {
            change_id,
            path: Some(p("/kept/back.md")),
            if_version: None,
        },
    )
    .await;
    assert_eq!(restored.status(), 200);
    let back = app.root().get_file("/kept/back.md").await;
    assert_eq!(
        back.headers()["content-type"].to_str().unwrap(),
        "text/markdown"
    );
    assert_eq!(back.text().await.unwrap(), "precious");
    let stored = common::stored_content(&app, "/kept/back.md").await;
    assert_eq!(
        (
            stored.text.as_deref(),
            stored.bytes,
            stored.in_object_storage
        ),
        (Some("precious"), None, false),
        "the restore re-derives text from the bytes"
    );
    assert!(ops(&changes(app.root(), "/kept/back.md", false).await).contains(&"restore"));
}

#[tokio::test]
async fn restore_checks_versions_and_snapshot_visibility() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    app.root().seed_text("/kept/a.md", "v1").await;
    app.root().seed_text("/kept/a.md", "v2").await;
    let first = versions_at(app.root(), "/kept/a.md")
        .await
        .versions
        .last()
        .unwrap()
        .change_id;
    let restore_first = |path: Option<&str>, if_version: Option<i64>| RestoreRequest {
        change_id: first,
        path: path.map(p),
        if_version: if_version.map(Version::new),
    };

    let stale = restore(app.root(), &restore_first(None, Some(1))).await;
    common::assert_refused(stale, 412, ErrorCode::VersionConflict).await;

    app.restrict("/kept", "bob").await;
    let hidden = restore(app.user("alice"), &restore_first(Some("/mine.md"), None)).await;
    common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
    let ok = restore(app.root(), &restore_first(None, Some(2))).await;
    assert_eq!(ok.status(), 200);
    assert_eq!(
        app.root()
            .get_file("/kept/a.md")
            .await
            .text()
            .await
            .unwrap(),
        "v1"
    );
}

#[tokio::test]
async fn snapshot_reads_honour_if_none_match_and_ranges() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    app.root().seed_text("/kept/a.md", "v1").await;
    app.root().seed_text("/kept/a.md", "v2").await;
    let first = versions_at(app.root(), "/kept/a.md")
        .await
        .versions
        .last()
        .unwrap()
        .change_id;
    let url = snapshot_url("/kept/a.md", first);
    let fresh = app.root().request(Method::GET, &url).send().await.unwrap();
    let etag = fresh.headers()["etag"].to_str().unwrap().to_owned();
    let cached = app
        .root()
        .request(Method::GET, &url)
        .header("if-none-match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(cached.status(), 304);
    let ranged = app
        .root()
        .request(Method::GET, &url)
        .header("range", "bytes=1-")
        .send()
        .await
        .unwrap();
    assert_eq!(ranged.status(), 206);
    assert_eq!(ranged.text().await.unwrap(), "1");
}

#[tokio::test]
async fn versions_of_a_folder_answer_is_a_directory() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    app.root().seed_text("/kept/a.md", "v1").await;
    let folder = versions(app.root(), &[("path", "/kept".to_owned())]).await;
    common::assert_refused(folder, 409, ErrorCode::IsADirectory).await;
}

#[tokio::test]
async fn a_hidden_link_does_not_reach_versions_snapshots_or_restore() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    app.root().seed_text("/kept/a.md", "v1").await;
    let change_id = versions_at(app.root(), "/kept/a.md").await.versions[0].change_id;
    app.restrict("/kb/sec", "bob").await;
    app.link("/kb/sec/alias", "/kept", true).await;

    let alice = || app.user("alice");
    let listed = versions(alice(), &[("path", "/kb/sec/alias/a.md".to_owned())]).await;
    common::assert_refused(listed, 404, ErrorCode::NotFound).await;
    let snapshot = alice()
        .request(Method::GET, &snapshot_url("/kb/sec/alias/a.md", change_id))
        .send()
        .await
        .unwrap();
    common::assert_refused(snapshot, 404, ErrorCode::NotFound).await;
    let body = RestoreRequest {
        change_id,
        path: Some(p("/kb/sec/alias/copy.md")),
        if_version: None,
    };
    common::assert_refused(restore(alice(), &body).await, 404, ErrorCode::NotFound).await;

    let through_link = versions_at(app.user("bob"), "/kb/sec/alias/a.md").await;
    assert_eq!(through_link.versions.len(), 1);
}

/// A snapshots anchor at `/kept` with `/kept/outside/live.md` and the deleted
/// `/kept/outside/gone.md`, both written by an unrestricted admin, and `/kept/allowed/own.md`
/// written with `fenced`, an admin token restricted to `/kept/allowed`.
struct FencedSnapshots {
    app: TestApp,
    fenced: String,
    /// `(node id, first change id)` of the live and of the gone file.
    outside: [(NodeId, ChangeId); 2],
}

async fn fenced_snapshots() -> FencedSnapshots {
    let (app, jwt, full) = jwt_app().await;
    let fenced = jwt.token(&app.tenant, "agent", ADMIN_SCOPES, Some(&["/kept/allowed"]));
    kept_anchor_as(&app, &full).await;
    let admin = app.with_token(&full);
    let live = admin
        .seed_text("/kept/outside/live.md", "live secret")
        .await;
    let gone = admin
        .seed_text("/kept/outside/gone.md", "gone secret")
        .await;
    app.with_token(&fenced)
        .seed_text("/kept/allowed/own.md", "mine")
        .await;
    let mut outside = [(NodeId::new(uuid::Uuid::nil()), ChangeId::new(0)); 2];
    for (slot, entry) in outside.iter_mut().zip([&live, &gone]) {
        let node_id = entry.node_id.unwrap();
        let first: VersionsResponse =
            versions(app.with_token(&full), &[("node_id", node_id.to_string())])
                .await
                .json()
                .await
                .unwrap();
        *slot = (node_id, first.versions[0].change_id);
    }
    assert_eq!(
        admin.delete_file("/kept/outside/gone.md").await.status(),
        204
    );
    FencedSnapshots {
        app,
        fenced,
        outside,
    }
}

#[tokio::test]
async fn snapshots_outside_the_token_paths_are_unreachable_even_for_admin() {
    let FencedSnapshots {
        app,
        fenced,
        outside,
    } = fenced_snapshots().await;
    let agent = || app.with_token(&fenced);
    for (node_id, change_id) in outside {
        let listed = versions(agent(), &[("node_id", node_id.to_string())]).await;
        common::assert_refused(listed, 404, ErrorCode::NotFound).await;
        let body = RestoreRequest {
            change_id,
            path: Some(p("/kept/allowed/copy.md")),
            if_version: None,
        };
        common::assert_refused(restore(agent(), &body).await, 404, ErrorCode::NotFound).await;
    }
    let (_, live_change) = outside[0];
    let read = agent()
        .request(
            Method::GET,
            &snapshot_url("/kept/outside/live.md", live_change),
        )
        .send()
        .await
        .unwrap();
    let refused = common::assert_refused(read, 403, ErrorCode::Forbidden).await;
    assert_eq!(refused.message, OUTSIDE_PATHS);
}

#[tokio::test]
async fn a_fenced_admin_restores_its_own_snapshots() {
    let FencedSnapshots { app, fenced, .. } = fenced_snapshots().await;
    let agent = || app.with_token(&fenced);
    let own = versions_at(agent(), "/kept/allowed/own.md").await;
    let body = RestoreRequest {
        change_id: own.versions[0].change_id,
        path: Some(p("/kept/allowed/copy.md")),
        if_version: None,
    };
    assert_eq!(restore(agent(), &body).await.status(), 200);
}

/// A snapshots anchor at `/kept`, set up with `token`.
async fn kept_anchor_as(app: &TestApp, token: &str) {
    let anchor = PutAnchorRequest {
        path: p("/kept"),
        snapshots: Some(true),
    };
    let response = app
        .with_token(token)
        .request(Method::PUT, "/v1/anchors")
        .json(&anchor)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
}

async fn first_version_by_path(app: &TestApp, token: &str, path: &str) -> VersionsResponse {
    let response = app
        .bearer(token, Method::GET, "/v1/versions")
        .query(&[("path", path)])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{path}");
    response.json().await.unwrap()
}

/// Restoring in place needs the file's current path. A token fenced to `paths` must not
/// learn whether a file it snapshotted was deleted or moved outside its paths: both get the
/// deleted-file answer.
#[tokio::test]
async fn restore_in_place_answers_moved_outside_paths_like_deleted() {
    let (app, jwt, full) = jwt_app().await;
    let fenced = jwt.token(&app.tenant, "agent", ADMIN_SCOPES, Some(&["/kept/allowed"]));
    kept_anchor_as(&app, &full).await;
    put_as(&app, &fenced, "/kept/allowed/moved.md").await;
    put_as(&app, &fenced, "/kept/allowed/deleted.md").await;
    let moved = first_version_by_path(&app, &fenced, "/kept/allowed/moved.md").await;
    let deleted = first_version_by_path(&app, &fenced, "/kept/allowed/deleted.md").await;

    let body = MoveRequest {
        from: p("/kept/allowed/moved.md"),
        to: p("/kept/outside/moved.md"),
        overwrite: false,
        target_if_match: None,
    };
    let response = app
        .bearer(&full, Method::POST, "/v1/move")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let response = app
        .bearer(
            &full,
            Method::DELETE,
            &Actor::file_url("/kept/allowed/deleted.md"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);

    let mut answers = Vec::new();
    for listed in [&moved, &deleted] {
        let body = RestoreRequest {
            change_id: listed.versions[0].change_id,
            path: None,
            if_version: None,
        };
        let response = app
            .bearer(&fenced, Method::POST, "/v1/restore")
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let error: serde_json::Value = response.json().await.unwrap();
        answers.push((status, error["code"].clone(), error["message"].clone()));
    }
    assert_eq!(answers[0], answers[1]);
    assert_eq!(answers[0].0, 400);
    assert_eq!(answers[0].1, "invalid_request");

    // The snapshot taken inside the token's paths stays reachable by node id after the
    // file moved outside them.
    let by_node = app
        .bearer(&fenced, Method::GET, "/v1/versions")
        .query(&[("node_id", moved.node_id.to_string())])
        .send()
        .await
        .unwrap();
    assert_eq!(by_node.status(), 200);
    let by_node: VersionsResponse = by_node.json().await.unwrap();
    assert_eq!(
        by_node
            .versions
            .iter()
            .map(|v| v.change_id)
            .collect::<Vec<_>>(),
        vec![moved.versions[0].change_id]
    );
}

async fn versions_by_node(actor: Actor<'_>, node_id: NodeId) -> reqwest::Response {
    versions(actor, &[("node_id", node_id.to_string())]).await
}

async fn node_id_of(app: &TestApp, path: &str, body: &str) -> NodeId {
    let created: EntryMeta = app.root().put_text(path, body).await.json().await.unwrap();
    created.node_id.unwrap()
}

/// `versions?node_id=` must not let a reader enumerate node ids: a live file they cannot
/// read and a deleted file whose recorded carrier they cannot read both answer 404, as an
/// unknown id does. (Snapshots a deleted file got while the caller could read it stay
/// visible: history follows the recorded carrier.)
#[tokio::test]
async fn versions_by_node_id_hide_files_the_caller_cannot_read() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    // Snapshotted while readable, then moved under a carrier the reader cannot read.
    let moved_in = node_id_of(&app, "/kept/open.md", "open").await;
    app.restrict("/kept/vault", "bob").await;
    move_as_root(&app, "/kept/open.md", "/kept/vault/open.md").await;
    let live = node_id_of(&app, "/kept/vault/live.md", "live").await;
    let deleted = node_id_of(&app, "/kept/vault/deleted.md", "deleted").await;
    assert_eq!(
        app.root()
            .delete_file("/kept/vault/deleted.md")
            .await
            .status(),
        204
    );

    for node in [moved_in, live, deleted, NodeId::new_v4()] {
        common::assert_refused(
            versions_by_node(app.user("alice"), node).await,
            404,
            ErrorCode::NotFound,
        )
        .await;
    }
    assert_eq!(versions_by_node(app.user("bob"), live).await.status(), 200);
    assert_eq!(
        versions_by_node(app.user("bob"), deleted).await.status(),
        200
    );
}

/// A snapshot whose recorded carrier no longer exists is visible to `fs:admin` only.
#[tokio::test]
async fn versions_whose_recorded_carrier_is_gone_are_admin_only() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    app.restrict("/kept/team", "alice").await;
    let node = node_id_of(&app, "/kept/team/x.md", "x").await;
    assert_eq!(
        app.root().delete_file("/kept/team/x.md").await.status(),
        204
    );
    assert_eq!(
        versions_by_node(app.user("alice"), node).await.status(),
        200
    );

    let removed = app
        .root()
        .request(Method::DELETE, "/v1/acl")
        .query(&[("path", "/kept/team")])
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), 204);
    common::assert_refused(
        versions_by_node(app.user("alice"), node).await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    assert_eq!(versions_by_node(app.root(), node).await.status(), 200);
}

#[tokio::test]
async fn blob_snapshots_are_served_and_restored_from_their_blob() {
    let app = TestApp::spawn().await;
    let settings = TenantSettings {
        inline_max_bytes: Some(8),
        ..Default::default()
    };
    let saved = app
        .root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&settings)
        .send()
        .await
        .unwrap();
    assert!(saved.status().is_success());
    app.anchor("/kept", Some(true)).await;
    app.root()
        .seed_text("/kept/long.md", "the first long version")
        .await;
    app.root()
        .seed_text("/kept/long.md", "the second long version")
        .await;
    let first = versions_at(app.root(), "/kept/long.md")
        .await
        .versions
        .last()
        .unwrap()
        .change_id;

    let ranged = app
        .root()
        .request(Method::GET, &snapshot_url("/kept/long.md", first))
        .header("range", "bytes=4-8")
        .send()
        .await
        .unwrap();
    assert_eq!(ranged.status(), 206);
    assert_eq!(ranged.text().await.unwrap(), "first");

    let body = RestoreRequest {
        change_id: first,
        path: None,
        if_version: None,
    };
    assert_eq!(restore(app.root(), &body).await.status(), 200);
    assert_eq!(
        app.root()
            .get_file("/kept/long.md")
            .await
            .text()
            .await
            .unwrap(),
        "the first long version"
    );
    assert_eq!(count(&app, "SELECT count(*) FROM blobs").await, 2);
}

#[tokio::test]
async fn a_version_of_a_small_binary_file_restores_its_bytes() {
    let app = TestApp::spawn().await;
    let binary = [0x00_u8, 0x01, 0xff];
    app.anchor("/kept", Some(true)).await;
    let created = app
        .root()
        .request(Method::PUT, &Actor::file_url("/kept/b.bin"))
        .body(binary.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let first_write: EntryMeta = created.json().await.unwrap();
    app.root().seed_text("/kept/b.bin", "text").await;
    let first = versions_at(app.root(), "/kept/b.bin")
        .await
        .versions
        .last()
        .unwrap()
        .change_id;

    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let snapshot_bytes: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT content FROM snapshots WHERE change_id = $1")
            .bind(first.get())
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(snapshot_bytes.as_deref(), Some(binary.as_slice()));

    let old = app
        .root()
        .request(Method::GET, &snapshot_url("/kept/b.bin", first))
        .send()
        .await
        .unwrap();
    assert_eq!(old.status(), 200);
    assert_eq!(old.bytes().await.unwrap().as_ref(), binary);

    let body = RestoreRequest {
        change_id: first,
        path: None,
        if_version: None,
    };
    let restored = restore(app.root(), &body).await;
    assert_eq!(restored.status(), 200);
    let restored: EntryMeta = restored.json().await.unwrap();
    assert_eq!(restored.content_sha256, first_write.content_sha256);
    let stored = common::stored_content(&app, "/kept/b.bin").await;
    assert_eq!(stored.bytes.as_deref(), Some(binary.as_slice()));
    assert_eq!(
        stored.text, None,
        "the restore re-derives binary from the bytes"
    );
    assert_eq!(
        app.root()
            .get_file("/kept/b.bin")
            .await
            .bytes()
            .await
            .unwrap()
            .as_ref(),
        binary
    );
}

/// `GET /v1/versions` with `query`, as `actor`, read as JSON with its status.
async fn versions_page(actor: Actor<'_>, query: &[(&str, String)]) -> serde_json::Value {
    let response = versions(actor, query).await;
    assert_eq!(response.status(), 200, "{query:?}");
    response.json().await.unwrap()
}

fn change_ids(page: &serde_json::Value) -> Vec<i64> {
    page["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|version| version["change_id"].as_i64().unwrap())
        .collect()
}

/// The versions query `selector` with `limit`, after `cursor` when set.
fn paged(
    selector: (&'static str, String),
    limit: usize,
    cursor: Option<i64>,
) -> Vec<(&'static str, String)> {
    let mut query = vec![selector, ("limit", limit.to_string())];
    query.extend(cursor.map(|cursor| ("cursor", cursor.to_string())));
    query
}

/// Three snapshots, two per page: the first page has a cursor, the second does not.
#[tokio::test]
async fn versions_are_paged() {
    let app = TestApp::spawn().await;
    app.anchor("/n", Some(true)).await;
    for body in ["v1", "v2", "v3"] {
        app.root().seed_text("/n/p.md", body).await;
    }
    let all = change_ids(&versions_page(app.root(), &[("path", "/n/p.md".to_owned())]).await);
    assert_eq!(all.len(), 3);

    let query = |cursor| paged(("path", "/n/p.md".to_owned()), 2, cursor);
    let first = versions_page(app.root(), &query(None)).await;
    assert_eq!(change_ids(&first), all[..2]);
    assert_eq!(first["next_cursor"].as_i64(), Some(all[1]));
    let second = versions_page(app.root(), &query(Some(all[1]))).await;
    assert_eq!(change_ids(&second), all[2..]);
    assert!(second["next_cursor"].is_null(), "{second}");
}

/// One file written `first.1` times at `first.0`, moved to `then.0` and written `then.1`
/// times there, under a snapshots anchor at `/kept`. Only writes take snapshots, so each
/// snapshot's recorded path is where it was written. Returns the file's node id.
async fn snapshots_across_a_move(
    app: &TestApp,
    full: &str,
    first: (&str, usize),
    then: (&str, usize),
) -> NodeId {
    kept_anchor_as(app, full).await;
    let admin = || app.with_token(full);
    let mut node_id = None;
    for _ in 0..first.1 {
        node_id = admin().seed_text(first.0, "x").await.node_id;
    }
    let body = MoveRequest {
        from: p(first.0),
        to: p(then.0),
        overwrite: false,
        target_if_match: None,
    };
    assert_eq!(admin().move_path(&body).await.status(), 200);
    for _ in 0..then.1 {
        admin().seed_text(then.0, "y").await;
    }
    node_id.unwrap()
}

/// Rows are filtered after the query, and by node id the scan moves on past hidden
/// snapshots: the page after the visible one does not stop at a page of hidden rows with a
/// cursor, but runs to the end and answers one empty last page.
#[tokio::test]
async fn a_versions_page_of_hidden_snapshots_still_moves_on() {
    let (app, jwt, full) = jwt_app().await;
    let node_id =
        snapshots_across_a_move(&app, &full, ("/kept/old/p.md", 2), ("/kept/new/p.md", 1)).await;
    let fenced = jwt.token(&app.tenant, "agent", "fs:read", Some(&["/kept/new"]));
    let page = |cursor| paged(("node_id", node_id.to_string()), 1, cursor);

    let first = versions_page(app.with_token(&fenced), &page(None)).await;
    assert_eq!(change_ids(&first).len(), 1);
    let cursor = first["next_cursor"].as_i64();
    assert!(cursor.is_some(), "{first}");
    let last = versions_page(app.with_token(&fenced), &page(cursor)).await;
    assert!(change_ids(&last).is_empty(), "{last}");
    assert!(last["next_cursor"].is_null(), "{last}");
}

/// A cursor must not reveal a node whose snapshots are all hidden: with one, the hidden
/// node answers exactly like an unknown node id (an empty last page), and without one,
/// both answer 404.
#[tokio::test]
async fn a_hidden_node_with_a_cursor_answers_like_an_unknown_node() {
    let (app, jwt, full) = jwt_app().await;
    let hidden =
        snapshots_across_a_move(&app, &full, ("/kept/old/p.md", 2), ("/kept/new/p.md", 0)).await;
    let fenced = jwt.token(&app.tenant, "agent", "fs:read", Some(&["/kept/new"]));
    let unknown = NodeId::new_v4();
    let answer = async |node_id: NodeId| {
        let mut page = versions_page(
            app.with_token(&fenced),
            &paged(("node_id", node_id.to_string()), 1, Some(i64::MAX)),
        )
        .await;
        page["node_id"].take();
        page
    };

    assert_eq!(answer(hidden).await, answer(unknown).await);
    assert_eq!(
        answer(unknown).await,
        serde_json::json!({"node_id": null, "versions": [], "next_cursor": null})
    );
    for node_id in [hidden, unknown] {
        common::assert_refused(
            versions_by_node(app.with_token(&fenced), node_id).await,
            404,
            ErrorCode::NotFound,
        )
        .await;
    }
}

/// The newest snapshots are hidden from a path-fenced token and an older one is visible:
/// the first page by node id finds the older one instead of answering 404.
#[tokio::test]
async fn a_first_versions_page_skips_past_hidden_newest_snapshots() {
    let (app, jwt, full) = jwt_app().await;
    let node_id =
        snapshots_across_a_move(&app, &full, ("/kept/new/p.md", 1), ("/kept/old/p.md", 2)).await;
    let fenced = jwt.token(&app.tenant, "agent", "fs:read", Some(&["/kept/new"]));
    let query = [("node_id", node_id.to_string()), ("limit", "1".to_owned())];
    let all = change_ids(&versions_page(app.with_token(&full), &query[..1]).await);
    assert_eq!(all.len(), 3);
    let first = versions_page(app.with_token(&fenced), &query).await;
    assert_eq!(change_ids(&first), all[2..]);
}
