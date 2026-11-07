use crate::common;

use agent_fs_proto::api::{CreateLinkRequest, LookupRequest, LookupResponse};
use agent_fs_proto::error::{ApiError, ErrorCode};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, ListResponse, NodeKind};
use common::{Actor, JwtIssuer, TestApp, count};
use reqwest::Method;

const ADMIN_SCOPE: &str = "fs:read fs:write fs:admin";

fn link_body(path: &str, target: &str, traverse: bool) -> CreateLinkRequest {
    CreateLinkRequest {
        path: FsPath::parse(path).unwrap(),
        target: FsPath::parse(target).unwrap(),
        traverse,
    }
}

async fn link(app: &TestApp, path: &str, target: &str, traverse: bool) -> reqwest::Response {
    app.root()
        .request(Method::POST, "/v1/links")
        .json(&link_body(path, target, traverse))
        .send()
        .await
        .unwrap()
}

async fn unlink(actor: &Actor<'_>, path: &str) -> reqwest::Response {
    actor
        .request(Method::DELETE, "/v1/links")
        .query(&[("path", path)])
        .send()
        .await
        .unwrap()
}

async fn stat(actor: &Actor<'_>, path: &str) -> reqwest::Response {
    actor
        .request(Method::GET, "/v1/stat")
        .query(&[("path", path)])
        .send()
        .await
        .unwrap()
}

async fn target_path_of(app: &TestApp, path: &str) -> String {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar(
        "SELECT t.path FROM nodes l JOIN nodes t ON t.id = l.target_id WHERE l.path = $1",
    )
    .bind(path)
    .fetch_one(&mut *tx)
    .await
    .unwrap()
}

#[tokio::test]
async fn folder_link_creates_an_anchor_and_reads_through() {
    let app = TestApp::spawn().await;
    app.root().put_text("/projects/p-1/t.md", "hello").await;
    let created = link(&app, "/team-root/p-1", "/projects/p-1", true).await;
    assert_eq!(created.status(), 201);
    let entry: EntryMeta = created.json().await.unwrap();
    assert_eq!(entry.kind, NodeKind::Link);
    assert_eq!(entry.link_target.unwrap().as_str(), "/projects/p-1");
    assert_eq!(entry.traverse, Some(true));
    assert_eq!(
        app.root()
            .get_file("/team-root/p-1/t.md")
            .await
            .text()
            .await
            .unwrap(),
        "hello"
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path = '/projects/p-1' AND kind = 'dir'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op = 'link' AND path = '/team-root/p-1'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes c JOIN nodes a ON a.id = c.node_id
             WHERE c.op = 'policy' AND c.path = '/projects/p-1' AND a.kind = 'dir'
               AND c.context->>'created_for_link' = 'true'"
        )
        .await,
        1,
        "the materialized anchor is audited"
    );
}

#[tokio::test]
async fn link_to_a_link_is_flattened() {
    let app = TestApp::spawn().await;
    app.root().put_text("/real/f.md", "x").await;
    link(&app, "/a", "/real", false).await;
    assert_eq!(link(&app, "/b", "/a", false).await.status(), 201);
    assert_eq!(target_path_of(&app, "/b").await, "/real");
}

#[tokio::test]
async fn invalid_links_are_rejected() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a/f.md", "x").await;
    assert_eq!(
        link(&app, "/a/sub/l", "/a", false).await.status(),
        400,
        "target is an ancestor"
    );
    assert_eq!(link(&app, "/l", "/missing", false).await.status(), 404);
    app.root().put_text("/taken.md", "x").await;
    assert_eq!(link(&app, "/taken.md", "/a", false).await.status(), 409);
    assert_eq!(
        link(&app, "/a", "/a/f.md", false).await.status(),
        409,
        "path has descendants"
    );

    let forbidden = app
        .user("alice")
        .request(Method::POST, "/v1/links")
        .json(&link_body("/x", "/a", false))
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status(), 403);
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE kind = 'link'").await,
        0
    );
}

#[tokio::test]
async fn concurrent_links_to_one_implicit_folder_share_one_anchor() {
    let app = TestApp::spawn().await;
    app.root().put_text("/shared/doc.md", "x").await;
    let (first, second) = tokio::join!(
        link(&app, "/l1", "/shared", false),
        link(&app, "/l2", "/shared", false)
    );
    assert_eq!(first.status(), 201);
    assert_eq!(second.status(), 201);

    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path = '/shared' AND kind = 'dir'"
        )
        .await,
        1
    );
    assert_eq!(target_path_of(&app, "/l1").await, "/shared");
    assert_eq!(target_path_of(&app, "/l2").await, "/shared");
}

#[tokio::test]
async fn deleting_a_link_keeps_the_target() {
    let app = TestApp::spawn().await;
    app.root().put_text("/real.md", "x").await;
    link(&app, "/alias.md", "/real.md", false).await;
    assert_eq!(unlink(&app.root(), "/alias.md").await.status(), 204);
    assert_eq!(app.root().get_file("/alias.md").await.status(), 404);
    assert_eq!(app.root().get_file("/real.md").await.status(), 200);
    assert_eq!(unlink(&app.root(), "/real.md").await.status(), 400);
    assert_eq!(unlink(&app.root(), "/missing").await.status(), 404);
    assert_eq!(unlink(&app.user("alice"), "/real.md").await.status(), 403);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op = 'unlink' AND path = '/alias.md'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn links_through_a_hidden_link_need_admin_and_land_on_the_target() {
    let app = TestApp::spawn().await;
    app.root().put_text("/team/x.md", "x").await;
    app.db_insert_anchor("/team").await;
    app.make_carrier("/hidden", &[("user", "bob", true, true)])
        .await;
    app.db_insert_link("/hidden/l", "/team", true).await;

    let denied = app
        .user("alice")
        .request(Method::POST, "/v1/links")
        .json(&link_body("/hidden/l/alias.md", "/team/x.md", false))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);
    assert_eq!(unlink(&app.user("alice"), "/hidden/l").await.status(), 403);
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE kind = 'link'").await,
        1,
        "nothing changed"
    );

    let created = link(&app, "/hidden/l/alias.md", "/team/x.md", false).await;
    assert_eq!(created.status(), 201);
    let entry: EntryMeta = created.json().await.unwrap();
    assert_eq!(entry.path.as_str(), "/hidden/l/alias.md");
    assert_eq!(target_path_of(&app, "/team/alias.md").await, "/team/x.md");
    assert_eq!(
        link(&app, "/elsewhere", "/hidden/l", false).await.status(),
        201
    );
    assert_eq!(target_path_of(&app, "/elsewhere").await, "/team");
}

async fn status_with_token(
    app: &TestApp,
    token: &str,
    method: Method,
    path: &str,
    target: &str,
) -> reqwest::StatusCode {
    let builder = app.client.request(method.clone(), app.url("/v1/links"));
    let builder = if method == Method::POST {
        builder.json(&link_body(path, target, false))
    } else {
        builder.query(&[("path", path)])
    };
    builder.bearer_auth(token).send().await.unwrap().status()
}

#[tokio::test]
async fn admin_tokens_keep_their_paths_restriction_on_links() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let unrestricted = issuer.token(&app.tenant, "boss", ADMIN_SCOPE, None);
    let scoped = issuer.token(&app.tenant, "scoped", ADMIN_SCOPE, Some(&["/a"]));
    for file in ["/secret/f.md", "/a/t.md", "/b"] {
        let written = app
            .client
            .put(app.url(&Actor::file_url(file)))
            .bearer_auth(&unrestricted)
            .body("x")
            .send()
            .await
            .unwrap();
        assert!(written.status().is_success(), "{file}");
    }
    app.db_insert_anchor("/secret").await;
    app.db_insert_link("/a/out", "/secret", true).await;
    app.db_insert_link("/secret/l", "/a/t.md", false).await;

    let refused = [
        ("/b-link", "/a/t.md", "link path outside"),
        ("/a/l", "/secret/f.md", "target outside"),
        ("/a/l", "/b/x", "target behind a file outside"),
        (
            "/a/out/l",
            "/a/t.md",
            "link path behind a link out of paths",
        ),
        ("/a/l", "/a/out", "target flattens to a path outside"),
        ("/a/l", "/a/out/f.md", "target through a link out of paths"),
    ];
    for (path, target, case) in refused {
        assert_eq!(
            status_with_token(&app, &scoped, Method::POST, path, target).await,
            403,
            "{case}"
        );
    }
    for path in ["/secret/l", "/a/out/l"] {
        assert_eq!(
            status_with_token(&app, &scoped, Method::DELETE, path, "/").await,
            403,
            "delete {path}"
        );
    }
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE kind = 'link'").await,
        2,
        "nothing outside the paths changed"
    );

    assert_eq!(
        status_with_token(&app, &scoped, Method::POST, "/a/in", "/a/t.md").await,
        201
    );
    assert_eq!(
        status_with_token(&app, &scoped, Method::DELETE, "/a/in", "/").await,
        204
    );
}

#[tokio::test]
async fn stat_reports_the_link_itself_and_follows_links_below_it() {
    let app = TestApp::spawn().await;
    app.root().put_text("/projects/p-1/t.md", "abc").await;
    link(&app, "/team-root/p-1", "/projects/p-1", true).await;
    link(&app, "/alias.md", "/projects/p-1/t.md", false).await;
    let root = app.root();

    let folder_link: EntryMeta = stat(&root, "/team-root/p-1").await.json().await.unwrap();
    assert_eq!(folder_link.kind, NodeKind::Link);
    assert_eq!(folder_link.path.as_str(), "/team-root/p-1");
    assert_eq!(folder_link.link_target.unwrap().as_str(), "/projects/p-1");
    assert_eq!(folder_link.traverse, Some(true));

    let file_link: EntryMeta = stat(&root, "/alias.md").await.json().await.unwrap();
    assert_eq!(file_link.kind, NodeKind::Link);
    assert_eq!(file_link.traverse, Some(false));
    assert_eq!(file_link.size_bytes, None);

    let below: EntryMeta = stat(&root, "/team-root/p-1/t.md")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(below.kind, NodeKind::File);
    assert_eq!(below.size_bytes, Some(3));
}

#[tokio::test]
async fn stat_on_a_link_follows_the_visibility_rules() {
    let app = TestApp::spawn().await;
    app.root().put_text("/open/f.md", "x").await;
    app.root().put_text("/vault/s.md", "x").await;
    app.make_carrier("/vault", &[("user", "bob", true, true)])
        .await;
    app.make_carrier("/hidden", &[("user", "bob", true, true)])
        .await;
    link(&app, "/hidden/l", "/open/f.md", false).await;
    link(&app, "/to-vault", "/vault/s.md", false).await;
    link(&app, "/visible", "/open/f.md", false).await;
    let alice = app.user("alice");

    let hidden = stat(&alice, "/hidden/l").await;
    assert_eq!(hidden.status(), 404, "the link itself is unreadable");
    let body: serde_json::Value = hidden.json().await.unwrap();
    assert_eq!(body["path"], "/hidden/l");
    assert_eq!(
        stat(&alice, "/to-vault").await.status(),
        404,
        "the target is unreadable"
    );
    let visible: EntryMeta = stat(&alice, "/visible").await.json().await.unwrap();
    assert_eq!(visible.kind, NodeKind::Link);
    assert!(visible.can_write);
    assert_eq!(stat(&app.user("bob"), "/to-vault").await.status(), 200);
}

#[tokio::test]
async fn stat_hides_links_whose_target_is_outside_the_token_paths() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let unrestricted = issuer.token(&app.tenant, "boss", ADMIN_SCOPE, None);
    for file in ["/secret/f.md", "/a/t.md"] {
        app.client
            .put(app.url(&Actor::file_url(file)))
            .bearer_auth(&unrestricted)
            .body("x")
            .send()
            .await
            .unwrap();
    }
    app.db_insert_anchor("/secret").await;
    app.db_insert_link("/a/out", "/secret", true).await;
    app.db_insert_link("/a/in", "/a/t.md", false).await;
    let scoped = issuer.token(&app.tenant, "alice", ADMIN_SCOPE, Some(&["/a"]));
    let stat_status = |path: &'static str| {
        app.client
            .get(app.url("/v1/stat"))
            .query(&[("path", path)])
            .bearer_auth(&scoped)
            .send()
    };

    assert_eq!(stat_status("/a/out").await.unwrap().status(), 404);
    assert_eq!(stat_status("/a/out/f.md").await.unwrap().status(), 403);
    let inside: EntryMeta = stat_status("/a/in").await.unwrap().json().await.unwrap();
    assert_eq!(inside.kind, NodeKind::Link);
}

async fn list_paths(actor: &Actor<'_>, path: &str) -> Vec<String> {
    let response = actor
        .request(Method::GET, "/v1/list")
        .query(&[("path", path)])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let listing: ListResponse = response.json().await.unwrap();
    listing
        .entries
        .into_iter()
        .map(|entry| entry.path.as_str().to_owned())
        .collect()
}

async fn lookup_paths(actor: &Actor<'_>, ids: Vec<uuid::Uuid>) -> Vec<String> {
    let response = actor
        .request(Method::POST, "/v1/lookup")
        .json(&LookupRequest {
            node_ids: Some(ids),
            external_keys: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let found: LookupResponse = response.json().await.unwrap();
    found
        .entries
        .into_iter()
        .map(|entry| entry.path.as_str().to_owned())
        .collect()
}

/// `/team` is an anchor alice cannot read, with readable content below it; `/vault` is an
/// anchor she cannot read with nothing readable below it. Both are linked from `/pub`.
async fn links_to_unreadable_anchors(app: &TestApp) -> Vec<uuid::Uuid> {
    app.root().put_text("/team/shared/f.md", "x").await;
    app.root().put_text("/vault/v.md", "x").await;
    app.make_carrier("/team", &[("user", "bob", true, true)])
        .await;
    app.make_carrier("/team/shared", &[("user", "alice", true, false)])
        .await;
    app.make_carrier("/vault", &[("user", "bob", true, true)])
        .await;
    app.make_carrier("/pub", &[("user", "alice", true, true)])
        .await;
    let mut ids = Vec::new();
    for (path, target) in [("/pub/team", "/team"), ("/pub/vault", "/vault")] {
        let created: EntryMeta = link(app, path, target, true).await.json().await.unwrap();
        ids.push(created.node_id.unwrap());
    }
    ids
}

#[tokio::test]
async fn stat_shows_a_link_to_a_folder_visible_only_through_its_content() {
    let app = TestApp::spawn().await;
    links_to_unreadable_anchors(&app).await;
    let alice = app.user("alice");

    let shown: EntryMeta = stat(&alice, "/pub/team").await.json().await.unwrap();
    assert_eq!(shown.kind, NodeKind::Link);
    assert!(
        !shown.can_write,
        "nothing about the target's own node is shown"
    );
    assert_eq!(stat(&alice, "/pub/vault").await.status(), 404);
}

#[tokio::test]
async fn stat_list_and_lookup_agree_on_links_to_unreadable_anchors() {
    let app = TestApp::spawn().await;
    let ids = links_to_unreadable_anchors(&app).await;
    let alice = app.user("alice");

    assert_eq!(stat(&alice, "/pub/team").await.status(), 200);
    assert_eq!(stat(&alice, "/pub/vault").await.status(), 404);
    assert_eq!(list_paths(&alice, "/pub").await, ["/pub/team"]);
    assert_eq!(lookup_paths(&alice, ids.clone()).await, ["/pub/team"]);
    assert_eq!(
        lookup_paths(&app.root(), ids).await,
        ["/pub/team", "/pub/vault"]
    );
}

/// Twenty 200-byte segments: 4,020 bytes, short enough to hold a file, too deep for a
/// 250-byte name below it.
fn deep_folder() -> String {
    format!("/{}", vec!["d".repeat(200); 20].join("/"))
}

#[tokio::test]
async fn a_write_through_a_link_cannot_store_a_path_over_the_limit() {
    let app = TestApp::spawn().await;
    let deep = deep_folder();
    let seeded = app.root().put_text(&format!("{deep}/seed.md"), "x").await;
    assert!(seeded.status().is_success(), "{}", seeded.status());
    assert_eq!(link(&app, "/l", &deep, true).await.status(), 201);

    let written = app
        .root()
        .put_text(&format!("/l/{}", "n".repeat(250)), "x")
        .await;
    assert_eq!(written.status(), 400);
    let error: ApiError = written.json().await.unwrap();
    assert_eq!(error.code, ErrorCode::InvalidPath);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE octet_length(path) > 4096"
        )
        .await,
        0
    );
}
