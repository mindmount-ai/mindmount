use crate::common;

use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, ListResponse, NodeKind};
use agent_fs_proto::wire::ListQuery;
use agent_fs_server::api::browse;
use agent_fs_server::api::extract::{ReadScope, Tenant};
use agent_fs_server::auth::{Caller, Scopes};
use axum::Json;
use axum::extract::{Query, State};
use common::{Actor, JwtIssuer, TestApp};
use reqwest::Method;

async fn list(actor: &Actor<'_>, path: &str, cursor: Option<&str>, limit: usize) -> ListResponse {
    let mut query = vec![("path", path.to_owned()), ("limit", limit.to_string())];
    if let Some(cursor) = cursor {
        query.push(("cursor", cursor.to_owned()));
    }
    let response = actor
        .request(Method::GET, "/v1/list")
        .query(&query)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        200,
        "{}",
        response.text().await.unwrap_or_default()
    );
    response.json().await.unwrap()
}

async fn browse(actor: &Actor<'_>, route: &str, path: &str) -> reqwest::Response {
    actor
        .request(Method::GET, route)
        .query(&[("path", path)])
        .send()
        .await
        .unwrap()
}

fn names(listing: &ListResponse) -> Vec<String> {
    listing.entries.iter().map(|e| e.name.clone()).collect()
}

#[tokio::test]
async fn lists_files_and_implicit_folders_in_byte_order() {
    let app = TestApp::spawn().await;
    for path in ["/b.md", "/a/x.md", "/a/y/z.md", "/a.txt", "/C.md"] {
        app.root().put_text(path, "x").await;
    }
    let root = list(&app.root(), "/", None, 100).await;
    assert_eq!(names(&root), vec!["C.md", "a", "a.txt", "b.md"]);
    let folder = root.entries.iter().find(|e| e.name == "a").unwrap();
    assert!(folder.implicit);
    assert_eq!(folder.kind, NodeKind::Dir);
    assert_eq!(
        names(&list(&app.root(), "/a", None, 100).await),
        vec!["x.md", "y"]
    );
}

#[tokio::test]
async fn anchor_with_children_is_listed_once() {
    let app = TestApp::spawn().await;
    app.root().put_text("/p/a/inner.md", "x").await;
    app.root().put_text("/p/a.txt", "x").await;
    app.db_make_carrier("/p/a", &[("tenant", "*", true, true)])
        .await;
    let listing = list(&app.root(), "/p", None, 100).await;
    assert_eq!(names(&listing), vec!["a", "a.txt"]);
    assert!(!listing.entries[0].implicit, "the anchor row is explicit");
}

#[tokio::test]
async fn paginates_without_duplicates() {
    let app = TestApp::spawn().await;
    for i in 0..5 {
        app.root().put_text(&format!("/d/f{i}.md"), "x").await;
    }
    app.root().put_text("/d/f2/deeper.md", "x").await;
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = list(&app.root(), "/d", cursor.as_deref(), 2).await;
        seen.extend(names(&page));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(
        seen,
        vec!["f0.md", "f1.md", "f2", "f2.md", "f3.md", "f4.md"]
    );
}

#[tokio::test]
async fn hides_unreadable_content_and_shows_folders_on_the_way_to_readable_content() {
    let app = TestApp::spawn().await;
    app.root().put_text("/private/s.md", "x").await;
    app.root().put_text("/team/projects/p1/t.md", "x").await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/team", &[]).await;
    app.db_make_carrier("/team/projects/p1", &[("user", "alice", true, true)])
        .await;

    let alice = app.user("alice");
    let root = list(&alice, "/", None, 100).await;
    assert_eq!(names(&root), vec!["team"]);
    assert_eq!(
        names(&list(&alice, "/team", None, 100).await),
        vec!["projects"]
    );
    assert_eq!(
        names(&list(&alice, "/team/projects", None, 100).await),
        vec!["p1"]
    );

    let anchor = browse(&alice, "/v1/stat", "/team").await;
    assert_eq!(
        anchor.status(),
        200,
        "an anchor on the way to readable content"
    );
    let anchor: EntryMeta = anchor.json().await.unwrap();
    assert_eq!(
        anchor,
        EntryMeta::implicit_dir(FsPath::parse("/team").unwrap(), false),
        "an unreadable anchor shows nothing of its own node, exactly as list shows it"
    );

    let readable_anchor: EntryMeta = browse(&alice, "/v1/stat", "/team/projects/p1")
        .await
        .json()
        .await
        .unwrap();
    assert!(!readable_anchor.implicit);
    assert!(readable_anchor.node_id.is_some());
    assert!(readable_anchor.can_write);
    assert_eq!(browse(&alice, "/v1/stat", "/private").await.status(), 404);
    assert_eq!(browse(&alice, "/v1/list", "/private").await.status(), 404);
}

#[tokio::test]
async fn links_are_listed_only_when_the_target_is_readable() {
    let app = TestApp::spawn().await;
    app.root().put_text("/projects/p1/t.md", "x").await;
    app.root().put_text("/projects/p2/t.md", "x").await;
    app.db_make_carrier("/projects/p1", &[("user", "alice", true, true)])
        .await;
    app.db_make_carrier("/projects/p2", &[("user", "bob", true, true)])
        .await;
    app.db_insert_link("/me/p1", "/projects/p1", true).await;
    app.db_insert_link("/me/p2", "/projects/p2", true).await;

    let listing = list(&app.user("alice"), "/me", None, 100).await;
    assert_eq!(names(&listing), vec!["p1"]);
    assert_eq!(listing.entries[0].kind, NodeKind::Link);
    assert_eq!(
        listing.entries[0].link_target.as_ref().unwrap().as_str(),
        "/projects/p1"
    );

    let through = list(&app.user("alice"), "/me/p1", None, 100).await;
    assert_eq!(
        through.entries[0].path.as_str(),
        "/me/p1/t.md",
        "virtual path is kept"
    );
}

async fn all_pages(actor: &Actor<'_>, path: &str, limit: usize) -> Vec<String> {
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = list(actor, path, cursor.as_deref(), limit).await;
        seen.extend(names(&page));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return seen,
        }
    }
}

/// Bytes below `/` sort before it, so `notes-1.md`…`notes.md` come before the rows of the
/// folder `notes/` in the index. With enough such siblings the walk stops before reaching
/// `notes/`; the folder must still appear, first and exactly once.
#[tokio::test]
async fn folders_that_prefix_a_sibling_name_are_never_skipped() {
    let app = TestApp::spawn().await;
    for path in [
        "/n/notes/x.md",
        "/n/notes-1.md",
        "/n/notes-2.md",
        "/n/notes-3.md",
        "/n/notes-4.md",
        "/n/notes.md",
    ] {
        app.root().put_text(path, "x").await;
    }
    let expected = vec![
        "notes",
        "notes-1.md",
        "notes-2.md",
        "notes-3.md",
        "notes-4.md",
        "notes.md",
    ];
    for limit in 1..=3 {
        assert_eq!(
            all_pages(&app.root(), "/n", limit).await,
            expected,
            "limit {limit}"
        );
    }

    for path in ["/s/a!", "/s/a#", "/s/a$", "/s/a%", "/s/a/x"] {
        app.root().put_text(path, "x").await;
    }
    assert_eq!(
        all_pages(&app.root(), "/s", 1).await,
        vec!["a", "a!", "a#", "a$", "a%"]
    );

    for path in [
        "/q/a/x",
        "/q/a-b/x",
        "/q/a-b-c/x",
        "/q/a-b-c-d.md",
        "/q/z1",
        "/q/z2",
    ] {
        app.root().put_text(path, "x").await;
    }
    assert_eq!(
        all_pages(&app.root(), "/q", 1).await,
        vec!["a", "a-b", "a-b-c", "a-b-c-d.md", "z1", "z2"]
    );

    for path in [
        "/h/notes/x.md",
        "/h/notes-1.md",
        "/h/notes-2.md",
        "/h/notes.md",
    ] {
        app.root().put_text(path, "x").await;
    }
    app.db_make_carrier("/h/notes", &[("user", "bob", true, true)])
        .await;
    for limit in 1..=2 {
        assert_eq!(
            all_pages(&app.user("alice"), "/h", limit).await,
            vec!["notes-1.md", "notes-2.md", "notes.md"],
            "a displaced folder with nothing readable below it stays hidden (limit {limit})"
        );
    }
}

async fn link_folder(app: &TestApp, link: &str, target: &str) {
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, created_by, modified_by)
         SELECT $1, '{target}', 'dir', acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'
         ON CONFLICT DO NOTHING"
    ))
    .await;
    app.db_insert_link(link, target, true).await;
}

#[tokio::test]
async fn listing_through_an_unreadable_link_is_not_found() {
    let app = TestApp::spawn().await;
    app.root().put_text("/shared/doc.md", "x").await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    link_folder(&app, "/private/alias", "/shared").await;

    let alice = app.user("alice");
    assert_eq!(
        names(&list(&alice, "/shared", None, 100).await),
        vec!["doc.md"]
    );
    let hidden = browse(&alice, "/v1/list", "/private/alias").await;
    assert_eq!(
        hidden.status(),
        404,
        "a link alice cannot read must not work, even to readable content"
    );
}

#[tokio::test]
async fn links_to_targets_outside_the_token_paths_are_not_listed() {
    let app = TestApp::spawn().await;
    app.root().put_text("/me/target/a.md", "x").await;
    app.root().put_text("/projects/p1/t.md", "x").await;
    link_folder(&app, "/me/in", "/me/target").await;
    link_folder(&app, "/me/out", "/projects/p1").await;

    let restricted = Caller {
        tenant: app.tenant.clone(),
        principal: "alice".into(),
        groups: Vec::new(),
        scopes: Scopes::parse("fs:read"),
        paths: Some(vec![FsPath::parse("/me").unwrap()]),
        root: false,
    };
    let query = ListQuery {
        path: "/me".into(),
        cursor: None,
        limit: None,
    };
    let reader = ReadScope(Tenant {
        id: app.tenant_uuid().await,
        caller: restricted,
    });
    let Json(listing) = browse::list(State(app.state.clone()), reader, Query(query))
        .await
        .unwrap();
    assert_eq!(names(&listing), vec!["in", "target"]);
}

#[tokio::test]
async fn stat_reports_files_implicit_folders_and_missing_paths() {
    let app = TestApp::spawn().await;
    app.root().put_text("/s/f.md", "abc").await;
    let root = app.root();
    let file: EntryMeta = browse(&root, "/v1/stat", "/s/f.md")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(file.size_bytes, Some(3));
    assert!(file.can_write);
    let folder: EntryMeta = browse(&root, "/v1/stat", "/s").await.json().await.unwrap();
    assert!(folder.implicit);
    assert_eq!(browse(&root, "/v1/stat", "/nope").await.status(), 404);
    assert_eq!(browse(&root, "/v1/list", "/nope").await.status(), 404);
}

/// `/shared` is unreadable to alice except for `/shared/d`, so only the descendant fallback
/// makes it visible. `/hid/l` and `/pub/l` both link to it; alice can read only `/pub`.
async fn hidden_and_visible_links_to_a_partly_shared_folder(app: &TestApp) {
    app.owner_sql(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content, content_sha256, size_bytes, created_by, modified_by)
         SELECT $1, '/shared/d/f.md', 'file', acl_node_id, 'x', '\\x00', 1, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .await;
    app.db_make_carrier("/shared", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/shared/d", &[("user", "alice", true, false)])
        .await;
    app.db_make_carrier("/hid", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/pub", &[("user", "alice", true, false)])
        .await;
    app.db_insert_link("/hid/l", "/shared", true).await;
    app.db_insert_link("/pub/l", "/shared", true).await;
}

#[tokio::test]
async fn a_hidden_link_never_reveals_a_folder_with_readable_content() {
    let app = TestApp::spawn().await;
    hidden_and_visible_links_to_a_partly_shared_folder(&app).await;
    let alice = app.user("alice");

    for route in ["/v1/list", "/v1/stat"] {
        let hidden = browse(&alice, route, "/hid/l").await;
        assert_eq!(hidden.status(), 404, "{route}");
        let body: serde_json::Value = hidden.json().await.unwrap();
        assert_eq!(body["path"], "/hid/l", "{route}");

        let visible = browse(&alice, route, "/pub/l").await;
        assert_eq!(visible.status(), 200, "{route}");
    }
    assert_eq!(names(&list(&alice, "/pub/l", None, 100).await), vec!["d"]);
}

async fn browse_with_token(
    app: &TestApp,
    token: &str,
    route: &str,
    path: &str,
) -> reqwest::Response {
    app.client
        .get(app.url(route))
        .query(&[("path", path)])
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_hidden_link_outside_the_token_paths_answers_not_found() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    hidden_and_visible_links_to_a_partly_shared_folder(&app).await;
    let narrow = issuer.token(&app.tenant, "alice", "fs:read", Some(&["/hid"]));
    let wide = issuer.token(&app.tenant, "alice", "fs:read", Some(&["/pub", "/shared"]));

    for route in ["/v1/list", "/v1/stat"] {
        let hidden = browse_with_token(&app, &narrow, route, "/hid/l").await;
        assert_eq!(hidden.status(), 404, "{route}");
        let body: serde_json::Value = hidden.json().await.unwrap();
        assert_eq!(body["path"], "/hid/l", "{route}");

        let visible = browse_with_token(&app, &wide, route, "/pub/l").await;
        assert_eq!(visible.status(), 200, "{route}");
    }
}
