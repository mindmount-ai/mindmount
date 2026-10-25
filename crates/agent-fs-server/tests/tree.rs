mod common;

use agent_fs_proto::api::{CreateLinkRequest, TreeResponse, TruncatedReason};
use agent_fs_proto::types::{EntryMeta, ListResponse, NodeKind};
use common::{ADMIN_SCOPES, Actor, TestApp, link, p, restrict};
use reqwest::Method;

fn tree_query(path: &str, depth: u32, per_dir: usize, limit: usize) -> [(&'static str, String); 4] {
    [
        ("path", path.to_owned()),
        ("depth", depth.to_string()),
        ("per_dir", per_dir.to_string()),
        ("limit", limit.to_string()),
    ]
}

async fn tree_status(actor: Actor<'_>, path: &str) -> u16 {
    actor
        .request(Method::GET, "/v1/tree")
        .query(&[("path", path)])
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

async fn tree(
    actor: Actor<'_>,
    path: &str,
    depth: u32,
    per_dir: usize,
    limit: usize,
) -> TreeResponse {
    let response = actor
        .request(Method::GET, "/v1/tree")
        .query(&tree_query(path, depth, per_dir, limit))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

fn paths(tree: &TreeResponse) -> Vec<&str> {
    tree.entries.iter().map(|e| e.path.as_str()).collect()
}

#[tokio::test]
async fn walks_breadth_first_with_depth_and_caps() {
    let app = TestApp::spawn().await;
    for f in ["/t/a.md", "/t/d/b.md", "/t/d/e/c.md", "/t/z.md"] {
        app.root().put_text(f, "x").await;
    }
    let shallow = tree(app.root(), "/t", 1, 20, 500).await;
    assert_eq!(paths(&shallow), vec!["/t/a.md", "/t/d", "/t/z.md"]);
    assert!(shallow.is_complete());
    assert_eq!(shallow.entries[0].size_bytes, Some(1));
    assert!(shallow.entries[1].implicit);
    assert_eq!(
        paths(&tree(app.root(), "/t", 2, 20, 500).await),
        vec!["/t/a.md", "/t/d", "/t/z.md", "/t/d/b.md", "/t/d/e"]
    );
    let capped = tree(app.root(), "/t", 3, 2, 500).await;
    assert_eq!(
        capped.more.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
        vec!["/t"]
    );
    let limited = tree(app.root(), "/t", 3, 20, 2).await;
    assert_eq!(limited.entries.len(), 2);
    assert!(!limited.is_complete());
    assert_eq!(limited.truncated_reason, Some(TruncatedReason::Limit));
}

#[tokio::test]
async fn descends_only_into_traversable_readable_links() {
    let app = TestApp::spawn().await;
    app.root().put_text("/projects/p-1/t.md", "x").await;
    app.root().put_text("/accounts/acme/info.md", "x").await;
    app.root().put_text("/projects/p-2/t.md", "x").await;
    restrict(&app, "/projects/p-2", "bob").await;
    link(&app, "/me/p-1", "/projects/p-1", true).await;
    link(&app, "/me/acme", "/accounts/acme", false).await;
    link(&app, "/me/p-2", "/projects/p-2", true).await;
    let walked = tree(app.user("alice"), "/me", 3, 20, 500).await;
    assert_eq!(paths(&walked), vec!["/me/acme", "/me/p-1", "/me/p-1/t.md"]);
    assert_eq!(walked.entries[0].kind, NodeKind::Link);
    assert_eq!(
        walked.entries[0].link_target.as_ref().unwrap().as_str(),
        "/accounts/acme"
    );
}

#[tokio::test]
async fn link_cycles_are_walked_once() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a/f.md", "x").await;
    app.root().put_text("/b/g.md", "x").await;
    link(&app, "/a/to-b", "/b", true).await;
    link(&app, "/b/to-a", "/a", true).await;
    assert_eq!(
        paths(&tree(app.root(), "/a", 10, 20, 500).await),
        vec!["/a/f.md", "/a/to-b", "/a/to-b/g.md", "/a/to-b/to-a"]
    );
}

#[tokio::test]
async fn a_folder_sorts_before_siblings_whose_names_extend_it() {
    let app = TestApp::spawn().await;
    for f in ["/n/notes/a.md", "/n/notes-old.md", "/n/notes.md"] {
        app.root().put_text(f, "x").await;
    }
    assert_eq!(
        paths(&tree(app.root(), "/n", 1, 1, 500).await),
        vec!["/n/notes"]
    );
    assert_eq!(
        paths(&tree(app.root(), "/n", 1, 3, 500).await),
        vec!["/n/notes", "/n/notes-old.md", "/n/notes.md"]
    );
}

#[tokio::test]
async fn a_hidden_link_inside_the_walked_folder_is_neither_shown_nor_followed() {
    let app = TestApp::spawn().await;
    app.root().put_text("/shared/doc.md", "x").await;
    app.root().put_text("/kb/sec/own.md", "x").await;
    app.root().put_text("/kb/open.md", "x").await;
    restrict(&app, "/kb/sec", "bob").await;
    link(&app, "/kb/sec/alias", "/shared", true).await;
    assert_eq!(
        paths(&tree(app.user("alice"), "/kb", 3, 20, 500).await),
        vec!["/kb/open.md"]
    );
    assert_eq!(
        paths(&tree(app.user("bob"), "/kb", 3, 20, 500).await),
        vec![
            "/kb/open.md",
            "/kb/sec",
            "/kb/sec/alias",
            "/kb/sec/own.md",
            "/kb/sec/alias/doc.md"
        ]
    );
}

#[tokio::test]
async fn a_tree_root_answers_in_the_concealment_order() {
    let app = TestApp::spawn().await;
    app.root().put_text("/kb/mine.md", "x").await;
    app.root().put_text("/vault/secret.md", "x").await;
    app.root().put_text("/private/own.md", "x").await;
    restrict(&app, "/vault", "bob").await;
    restrict(&app, "/private", "bob").await;
    link(&app, "/private/to-file", "/kb/mine.md", true).await;
    let alice = || app.user("alice");
    assert_eq!(tree_status(alice(), "/vault/secret.md").await, 404);
    assert_eq!(tree_status(alice(), "/kb/mine.md").await, 409);
    assert_eq!(tree_status(alice(), "/private/to-file").await, 404);
}

/// `/team` is an anchor alice cannot read, with readable content below it: the link to it
/// shows the same in `stat`, `list` of its parent, and `tree`.
#[tokio::test]
async fn stat_list_and_tree_agree_on_a_link_to_an_unreadable_anchor() {
    let app = TestApp::spawn().await;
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
    link(&app, "/pub/team", "/team", true).await;
    link(&app, "/pub/vault", "/vault", true).await;
    let alice = || app.user("alice");

    let stat = |path: &'static str| {
        alice()
            .request(Method::GET, "/v1/stat")
            .query(&[("path", path)])
            .send()
    };
    let team: EntryMeta = stat("/pub/team").await.unwrap().json().await.unwrap();
    assert_eq!(team.kind, NodeKind::Link);
    assert_eq!(stat("/pub/vault").await.unwrap().status(), 404);
    let listed: ListResponse = alice()
        .request(Method::GET, "/v1/list")
        .query(&[("path", "/pub")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let listed: Vec<&str> = listed.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(listed, vec!["/pub/team"]);

    let walked = tree(alice(), "/pub", 3, 20, 500).await;
    assert_eq!(
        paths(&walked),
        vec!["/pub/team", "/pub/team/shared", "/pub/team/shared/f.md"]
    );
    assert_eq!(walked.entries[0].kind, NodeKind::Link);
}

#[tokio::test]
async fn a_spent_time_budget_returns_a_partial_tree() {
    let app = TestApp::spawn_with(|config| {
        config.limits.search.search_time_budget = std::time::Duration::ZERO
    })
    .await;
    app.root().put_text("/kb/a.md", "x").await;
    let walked = tree(app.root(), "/kb", 3, 20, 500).await;
    assert!(walked.entries.is_empty());
    assert!(!walked.is_complete());
    assert_eq!(walked.truncated_reason, Some(TruncatedReason::Time));
}

#[tokio::test]
async fn links_to_targets_outside_the_token_paths_are_not_listed() {
    let (app, jwt) = TestApp::spawn_jwt().await;
    let admin = jwt.token(&app.tenant, "setup", ADMIN_SCOPES, None);
    for f in ["/private/plan.md", "/work/notes.md"] {
        let response = app
            .bearer(&admin, Method::PUT, &Actor::file_url(f))
            .header("content-type", "text/markdown")
            .body("x")
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "{f}");
    }
    let body = CreateLinkRequest {
        path: p("/work/private"),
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
    let walked: TreeResponse = app
        .bearer(&fenced, Method::GET, "/v1/tree")
        .query(&[("path", "/work")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        paths(&walked),
        vec!["/work/notes.md"],
        "the link would reveal /private"
    );
    let outside = app
        .bearer(&fenced, Method::GET, "/v1/tree")
        .query(&[("path", "/private")])
        .send()
        .await
        .unwrap();
    assert_eq!(outside.status(), 403);
}
