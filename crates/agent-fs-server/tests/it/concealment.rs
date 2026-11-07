//! What is stored beyond what a caller may see never changes the answer they get: a missing
//! path and a path blocked by something hidden answer the same, on every route.

use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use agent_fs_proto::types::{EntryMeta, ListResponse};
use agent_fs_server::app::serve_on;
use agent_fs_server::auth::{Authenticate, Caller};
use agent_fs_server::config::AuthMode;
use agent_fs_server::error::AppResult;
use axum::http::HeaderMap;
use common::{Actor, JwtIssuer, TestApp, TestServer};
use reqwest::Method;

const READ_WRITE: &str = "fs:read fs:write";

#[derive(Debug, Clone, Copy)]
enum Route {
    Get,
    Head,
    Put,
    Delete,
    Stat,
    List,
}

const ALL_ROUTES: [Route; 6] = [
    Route::Get,
    Route::Head,
    Route::Put,
    Route::Delete,
    Route::Stat,
    Route::List,
];

fn request(app: &TestApp, route: Route, path: &str) -> reqwest::RequestBuilder {
    let file_url = app.url(&Actor::file_url(path));
    match route {
        Route::Get => app.client.get(file_url),
        Route::Head => app.client.head(file_url),
        Route::Put => app.client.put(file_url).body("x"),
        Route::Delete => app.client.delete(file_url),
        Route::Stat => app.client.get(app.url("/v1/stat")).query(&[("path", path)]),
        Route::List => app.client.get(app.url("/v1/list")).query(&[("path", path)]),
    }
}

async fn status_with_token(app: &TestApp, token: &str, route: Route, path: &str) -> u16 {
    request(app, route, path)
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

async fn status_as(actor: &Actor<'_>, route: Route, path: &str) -> reqwest::Response {
    let method = match route {
        Route::Get | Route::Stat | Route::List => Method::GET,
        Route::Head => Method::HEAD,
        Route::Put => Method::PUT,
        Route::Delete => Method::DELETE,
    };
    let builder = match route {
        Route::Stat => actor.request(method, "/v1/stat").query(&[("path", path)]),
        Route::List => actor.request(method, "/v1/list").query(&[("path", path)]),
        Route::Put => actor.request(method, &Actor::file_url(path)).body("x"),
        _ => actor.request(method, &Actor::file_url(path)),
    };
    builder.send().await.unwrap()
}

async fn add_file(app: &TestApp, path: &str) {
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content, content_sha256, size_bytes, created_by, modified_by)
         SELECT $1, '{path}', 'file', acl_node_id, 'x', '\\x00', 1, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'"
    ))
    .await;
}

async fn add_dir(app: &TestApp, path: &str) {
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, created_by, modified_by)
         SELECT $1, '{path}', 'dir', acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'"
    ))
    .await;
}

#[tokio::test]
async fn a_file_outside_the_token_paths_answers_like_nothing_there() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let token = issuer.token(&app.tenant, "alice", READ_WRITE, Some(&["/a"]));
    add_file(&app, "/b").await;

    for route in ALL_ROUTES {
        let blocked_by_file = status_with_token(&app, &token, route, "/b/x").await;
        let missing = status_with_token(&app, &token, route, "/c/x").await;
        assert_eq!(blocked_by_file, missing, "{route:?}");
        assert_eq!(missing, 403, "{route:?}");
    }
}

#[tokio::test]
async fn a_file_behind_a_readable_link_outside_the_token_paths_answers_like_nothing_there() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let token = issuer.token(&app.tenant, "alice", READ_WRITE, Some(&["/me"]));
    add_dir(&app, "/shared").await;
    add_file(&app, "/shared/f.md").await;
    app.db_insert_link("/me/l", "/shared", true).await;

    for route in ALL_ROUTES {
        let blocked_by_file = status_with_token(&app, &token, route, "/me/l/f.md/x").await;
        let missing = status_with_token(&app, &token, route, "/me/l/g.md/x").await;
        assert_eq!(blocked_by_file, missing, "{route:?}");
        assert_eq!(missing, 403, "{route:?}");
    }
}

/// `/team` is an anchor alice cannot read, `/team/projects` is an implicit folder whose
/// nearest carrier is `/team`, and `/team/projects/p1` is readable to her. `/vault` is an
/// anchor alice cannot read with nothing readable below it.
async fn unreadable_anchors(app: &TestApp) {
    app.root().put_text("/team/projects/p1/t.md", "x").await;
    app.root().put_text("/vault/s.md", "x").await;
    app.make_carrier("/team", &[]).await;
    app.make_carrier("/team/projects/p1", &[("user", "alice", true, true)])
        .await;
    app.make_carrier("/vault", &[]).await;
}

#[tokio::test]
async fn an_unreadable_anchor_answers_exactly_like_an_implicit_folder() {
    let app = TestApp::spawn().await;
    unreadable_anchors(&app).await;
    let alice = app.user("alice");

    for route in [Route::Get, Route::Head, Route::Put, Route::Delete] {
        for folder in ["/team", "/team/projects"] {
            let response = status_as(&alice, route, folder).await;
            assert_eq!(response.status(), 409, "{route:?} {folder}");
            if !matches!(route, Route::Head) {
                let body: serde_json::Value = response.json().await.unwrap();
                assert_eq!(body["code"], "is_a_directory", "{route:?} {folder}");
                assert_eq!(body["path"], folder, "{route:?} {folder}");
            }
        }
        let hidden = status_as(&alice, route, "/vault").await;
        assert_eq!(hidden.status(), 404, "{route:?}");
    }
    for route in [Route::Stat, Route::List] {
        for folder in ["/team", "/team/projects"] {
            let response = status_as(&alice, route, folder).await;
            assert_eq!(response.status(), 200, "{route:?} {folder}");
        }
        assert_eq!(status_as(&alice, route, "/vault").await.status(), 404);
    }
}

#[tokio::test]
async fn a_listed_unreadable_anchor_is_not_writable() {
    let app = TestApp::spawn().await;
    unreadable_anchors(&app).await;
    app.root().put_text("/plain/p1/t.md", "x").await;
    app.make_carrier("/plain/p1", &[("user", "alice", true, true)])
        .await;
    let alice = app.user("alice");

    let listing: ListResponse = status_as(&alice, Route::List, "/")
        .await
        .json()
        .await
        .unwrap();
    let can_write = |name: &str| {
        listing
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("{name} is listed"))
            .can_write
    };
    assert!(!can_write("team"), "alice cannot write in the anchor /team");
    assert!(
        can_write("plain"),
        "an implicit folder under a writable root"
    );

    let team: EntryMeta = status_as(&alice, Route::Stat, "/team")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(team.can_write, can_write("team"), "stat and list agree");
}

#[tokio::test]
async fn a_link_loop_behind_an_unreadable_link_is_not_found() {
    let app = TestApp::spawn().await;
    app.make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.make_carrier("/private/loop", &[("user", "bob", true, true)])
        .await;
    app.owner_sql(
        "UPDATE nodes SET kind = 'link', traverse = true, target_id = id
         WHERE tenant_id = $1 AND path = '/private/loop'",
    )
    .await;

    for route in ALL_ROUTES {
        let hidden = status_as(&app.user("alice"), route, "/private/loop/x").await;
        assert_eq!(hidden.status(), 404, "{route:?}");
        let visible = status_as(&app.user("bob"), route, "/private/loop/x").await;
        assert_eq!(visible.status(), 409, "{route:?}");
    }
}

#[tokio::test]
async fn a_hidden_link_to_a_readable_file_neither_reads_nor_deletes_it() {
    let app = TestApp::spawn().await;
    add_dir(&app, "/shared").await;
    add_file(&app, "/shared/f.md").await;
    app.make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.db_insert_link("/private/alias", "/shared", true).await;
    let alice = app.user("alice");

    for route in [Route::Get, Route::Head, Route::Delete] {
        let hidden = status_as(&alice, route, "/private/alias/f.md").await;
        assert_eq!(hidden.status(), 404, "{route:?}");
    }
    assert_eq!(alice.get_file("/shared/f.md").await.status(), 200);
}

/// A file alice cannot read obstructs `/vault/s.md/x`. The resolver reports
/// `not_a_directory` with an obstruction; the concealment middleware turns it into the
/// answer for a missing path, while bob, who can read the file, gets the structural error.
#[tokio::test]
async fn a_hidden_file_in_the_way_answers_not_found() {
    let app = TestApp::spawn().await;
    app.root().put_text("/vault/s.md", "x").await;
    app.make_carrier("/vault", &[("user", "bob", true, true)])
        .await;

    for route in [Route::Get, Route::Delete, Route::Stat] {
        let hidden = status_as(&app.user("alice"), route, "/vault/s.md/x").await;
        assert_eq!(hidden.status(), 404, "{route:?}");
        let visible = status_as(&app.user("bob"), route, "/vault/s.md/x").await;
        assert_eq!(visible.status(), 409, "{route:?}");
        let body: serde_json::Value = visible.json().await.unwrap();
        assert_eq!(body["code"], "not_a_directory", "{route:?}");
    }
}

struct CountingAuthenticator {
    inner: Arc<dyn Authenticate>,
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Authenticate for CountingAuthenticator {
    async fn authenticate(&self, headers: &HeaderMap) -> AppResult<Caller> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.authenticate(headers).await
    }

    fn mode(&self) -> AuthMode {
        self.inner.mode()
    }
}

/// A second server over `app`'s state whose authenticator counts its calls.
async fn with_counting_authenticator(app: &TestApp) -> (TestApp, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut state = app.state.clone();
    state.auth = Arc::new(CountingAuthenticator {
        inner: Arc::clone(&app.state.auth),
        calls: Arc::clone(&calls),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(serve_on(listener, state.clone()));
    let counted = TestApp {
        server: TestServer {
            base_url,
            tenant: app.tenant.clone(),
            state,
        },
        client: reqwest::Client::new(),
    };
    (counted, calls)
}

/// The concealment middleware answers for the caller the handler sees, authenticated once.
#[tokio::test]
async fn an_obstructed_request_authenticates_once() {
    let app = TestApp::spawn().await;
    app.root().put_text("/vault/s.md", "x").await;
    app.make_carrier("/vault", &[("user", "bob", true, true)])
        .await;
    let (counted, calls) = with_counting_authenticator(&app).await;

    let hidden = status_as(&counted.user("alice"), Route::Get, "/vault/s.md/x").await;

    assert_eq!(hidden.status(), 404);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
