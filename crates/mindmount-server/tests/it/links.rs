use crate::common;

use common::{ADMIN_SCOPES, Actor, JwtIssuer, TestApp, count};
use mindmount_proto::api::{CreateLinkRequest, LookupRequest, LookupResponse, TreeResponse};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::NodeId;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, ListResponse, NodeKind};
use reqwest::Method;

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

async fn target_path_of(app: &TestApp, path: &str) -> String {
    let tenant = app.tenant_id().await;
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
    app.root().seed_text("/projects/p-1/t.md", "hello").await;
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
    app.root().seed_text("/real/f.md", "x").await;
    link(&app, "/a", "/real", false).await;
    assert_eq!(link(&app, "/b", "/a", false).await.status(), 201);
    assert_eq!(target_path_of(&app, "/b").await, "/real");
}

#[tokio::test]
async fn invalid_links_are_rejected() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a/f.md", "x").await;
    // target is an ancestor
    common::assert_refused(
        link(&app, "/a/sub/l", "/a", false).await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    common::assert_refused(
        link(&app, "/l", "/missing", false).await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    app.root().seed_text("/taken.md", "x").await;
    common::assert_refused(
        link(&app, "/taken.md", "/a", false).await,
        409,
        ErrorCode::AlreadyExists,
    )
    .await;
    // path has descendants
    common::assert_refused(
        link(&app, "/a", "/a/f.md", false).await,
        409,
        ErrorCode::AlreadyExists,
    )
    .await;
}

#[tokio::test]
async fn concurrent_links_to_one_implicit_folder_share_one_anchor() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/shared/doc.md", "x").await;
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
    app.root().seed_text("/real.md", "x").await;
    link(&app, "/alias.md", "/real.md", false).await;
    assert_eq!(unlink(&app.root(), "/alias.md").await.status(), 204);
    common::assert_refused(
        app.root().get_file("/alias.md").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    assert_eq!(app.root().get_file("/real.md").await.status(), 200);
    common::assert_refused(
        unlink(&app.root(), "/real.md").await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    common::assert_refused(
        unlink(&app.root(), "/missing").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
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
    app.root().seed_text("/team/x.md", "x").await;
    app.db_insert_anchor("/team").await;
    app.db_make_carrier("/hidden", &[("user", "bob", true, true)])
        .await;
    app.db_insert_link("/hidden/l", "/team", true).await;

    let denied = app
        .user("alice")
        .request(Method::POST, "/v1/links")
        .json(&link_body("/hidden/l/alias.md", "/team/x.md", false))
        .send()
        .await
        .unwrap();
    common::assert_refused(denied, 403, ErrorCode::Forbidden).await;
    common::assert_refused(
        unlink(&app.user("alice"), "/hidden/l").await,
        403,
        ErrorCode::Forbidden,
    )
    .await;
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

/// `method` on `/v1/links` as `actor`: a POST links `path` to `target`, a DELETE removes the
/// link at `path`.
async fn link_request(
    actor: &Actor<'_>,
    method: Method,
    path: &str,
    target: &str,
) -> reqwest::Response {
    let builder = actor.request(method.clone(), "/v1/links");
    let builder = if method == Method::POST {
        builder.json(&link_body(path, target, false))
    } else {
        builder.query(&[("path", path)])
    };
    builder.send().await.unwrap()
}

#[tokio::test]
async fn admin_tokens_keep_their_paths_restriction_on_links() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let unrestricted = issuer.token(&app.tenant, "boss", ADMIN_SCOPES, None);
    let scoped = issuer.token(&app.tenant, "scoped", ADMIN_SCOPES, Some(&["/a"]));
    for file in ["/secret/f.md", "/a/t.md", "/b"] {
        app.with_token(&unrestricted).seed_text(file, "x").await;
    }
    app.db_insert_anchor("/secret").await;
    app.db_insert_link("/a/out", "/secret", true).await;
    app.db_insert_link("/secret/l", "/a/t.md", false).await;

    let refused = [
        // link path outside
        ("/b-link", "/a/t.md"),
        // target outside
        ("/a/l", "/secret/f.md"),
        // target behind a file outside
        ("/a/l", "/b/x"),
        // link path behind a link out of paths
        ("/a/out/l", "/a/t.md"),
        // target flattens to a path outside
        ("/a/l", "/a/out"),
        // target through a link out of paths
        ("/a/l", "/a/out/f.md"),
    ];
    let scoped_actor = app.with_token(&scoped);
    for (path, target) in refused {
        common::assert_refused(
            link_request(&scoped_actor, Method::POST, path, target).await,
            403,
            ErrorCode::Forbidden,
        )
        .await;
    }
    for path in ["/secret/l", "/a/out/l"] {
        common::assert_refused(
            link_request(&scoped_actor, Method::DELETE, path, "/").await,
            403,
            ErrorCode::Forbidden,
        )
        .await;
    }
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE kind = 'link'").await,
        2,
        "nothing outside the paths changed"
    );

    assert_eq!(
        link_request(&scoped_actor, Method::POST, "/a/in", "/a/t.md")
            .await
            .status(),
        201
    );
    assert_eq!(
        link_request(&scoped_actor, Method::DELETE, "/a/in", "/")
            .await
            .status(),
        204
    );
}

#[tokio::test]
async fn stat_reports_the_link_itself_and_follows_links_below_it() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/projects/p-1/t.md", "abc").await;
    link(&app, "/team-root/p-1", "/projects/p-1", true).await;
    link(&app, "/alias.md", "/projects/p-1/t.md", false).await;
    let root = app.root();

    let folder_link: EntryMeta = root.stat("/team-root/p-1").await.json().await.unwrap();
    assert_eq!(folder_link.kind, NodeKind::Link);
    assert_eq!(folder_link.path.as_str(), "/team-root/p-1");
    assert_eq!(folder_link.link_target.unwrap().as_str(), "/projects/p-1");
    assert_eq!(folder_link.traverse, Some(true));

    let file_link: EntryMeta = root.stat("/alias.md").await.json().await.unwrap();
    assert_eq!(file_link.kind, NodeKind::Link);
    assert_eq!(file_link.traverse, Some(false));
    assert_eq!(file_link.size_bytes, None);

    let below: EntryMeta = root.stat("/team-root/p-1/t.md").await.json().await.unwrap();
    assert_eq!(below.kind, NodeKind::File);
    assert_eq!(below.size_bytes, Some(3));
}

#[tokio::test]
async fn stat_on_a_link_follows_the_visibility_rules() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/open/f.md", "x").await;
    app.root().seed_text("/vault/s.md", "x").await;
    app.db_make_carrier("/vault", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/hidden", &[("user", "bob", true, true)])
        .await;
    link(&app, "/hidden/l", "/open/f.md", false).await;
    link(&app, "/to-vault", "/vault/s.md", false).await;
    link(&app, "/visible", "/open/f.md", false).await;
    let alice = app.user("alice");

    let hidden = alice.stat("/hidden/l").await;
    // the link itself is unreadable
    let error = common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
    assert_eq!(error.path.as_deref(), Some("/hidden/l"));
    // the target is unreadable
    common::assert_refused(alice.stat("/to-vault").await, 404, ErrorCode::NotFound).await;
    let visible: EntryMeta = alice.stat("/visible").await.json().await.unwrap();
    assert_eq!(visible.kind, NodeKind::Link);
    assert!(visible.can_write);
    assert_eq!(app.user("bob").stat("/to-vault").await.status(), 200);
}

#[tokio::test]
async fn stat_hides_links_whose_target_is_outside_the_token_paths() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let unrestricted = issuer.token(&app.tenant, "boss", ADMIN_SCOPES, None);
    for file in ["/secret/f.md", "/a/t.md"] {
        app.with_token(&unrestricted).seed_text(file, "x").await;
    }
    app.db_insert_anchor("/secret").await;
    app.db_insert_link("/a/out", "/secret", true).await;
    app.db_insert_link("/a/in", "/a/t.md", false).await;
    let scoped = issuer.token(&app.tenant, "alice", ADMIN_SCOPES, Some(&["/a"]));
    let scoped_actor = app.with_token(&scoped);

    common::assert_refused(scoped_actor.stat("/a/out").await, 404, ErrorCode::NotFound).await;
    common::assert_refused(
        scoped_actor.stat("/a/out/f.md").await,
        403,
        ErrorCode::Forbidden,
    )
    .await;
    let inside: EntryMeta = scoped_actor.stat("/a/in").await.json().await.unwrap();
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

async fn lookup_paths(actor: &Actor<'_>, ids: Vec<NodeId>) -> Vec<String> {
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
async fn links_to_unreadable_anchors(app: &TestApp) -> Vec<NodeId> {
    app.root().seed_text("/team/shared/f.md", "x").await;
    app.root().seed_text("/vault/v.md", "x").await;
    app.db_make_carrier("/team", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/team/shared", &[("user", "alice", true, false)])
        .await;
    app.db_make_carrier("/vault", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/pub", &[("user", "alice", true, true)])
        .await;
    let mut ids = Vec::new();
    for (path, target) in [("/pub/team", "/team"), ("/pub/vault", "/vault")] {
        let created: EntryMeta = link(app, path, target, true).await.json().await.unwrap();
        ids.push(created.node_id.unwrap());
    }
    ids
}

/// `/team` is readable to alice only through `/team/shared`, `/vault` not at all. Stat, list,
/// tree and lookup all show the link to the first and hide the link to the second.
#[tokio::test]
async fn stat_list_tree_and_lookup_agree_on_links_to_unreadable_anchors() {
    let app = TestApp::spawn().await;
    let ids = links_to_unreadable_anchors(&app).await;
    let alice = app.user("alice");

    let shown: EntryMeta = alice.stat("/pub/team").await.json().await.unwrap();
    assert_eq!(shown.kind, NodeKind::Link);
    assert!(
        !shown.can_write,
        "nothing about the target's own node is shown"
    );
    common::assert_refused(alice.stat("/pub/vault").await, 404, ErrorCode::NotFound).await;
    assert_eq!(list_paths(&alice, "/pub").await, ["/pub/team"]);

    let walked: TreeResponse = alice
        .request(Method::GET, "/v1/tree")
        .query(&[("path", "/pub"), ("depth", "3")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let walked_paths: Vec<&str> = walked.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(
        walked_paths,
        ["/pub/team", "/pub/team/shared", "/pub/team/shared/f.md"]
    );
    assert_eq!(walked.entries[0].kind, NodeKind::Link);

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
    common::assert_refused(written, 400, ErrorCode::InvalidPath).await;
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE octet_length(path) > 4096"
        )
        .await,
        0
    );
}
