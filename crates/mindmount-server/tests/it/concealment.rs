//! What is stored beyond what a caller may see never changes the answer they get: a missing
//! path and a path blocked by something hidden answer the same, on every route.

use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::HeaderMap;
use common::{Actor, READ_WRITE_SCOPES, TestApp};
use mindmount_proto::error::{ApiError, ErrorCode};
use mindmount_proto::types::{EntryMeta, ListResponse};
use mindmount_server::app::serve_on;
use mindmount_server::auth::{Authenticate, Identity};
use mindmount_server::config::AuthMode;
use mindmount_server::error::AppResult;
use reqwest::Method;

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

/// Nothing is stored at or above it, so every route except PUT refuses it as missing.
const MISSING: &str = "/nothing/x";
/// Stands for the requested path when refusals of two different paths are compared.
const REQUESTED: &str = "<requested path>";

/// A refusal reduced to what may not depend on what is stored: the request id differs per
/// request, and a `path` naming the requested path is replaced by a marker.
fn comparable(
    error: ApiError,
    requested: &str,
) -> (ErrorCode, String, Option<String>, Option<usize>) {
    let path = error.path.map(|path| {
        if path == requested {
            REQUESTED.to_owned()
        } else {
            path
        }
    });
    (error.code, error.message, path, error.item_index)
}

/// `common::assert_refused`, except that a HEAD answer has no body, so only its status is
/// checked.
async fn assert_refused_on(
    route: Route,
    response: reqwest::Response,
    status: u16,
    code: ErrorCode,
) {
    if matches!(route, Route::Head) {
        assert_eq!(response.status(), status, "{route:?}");
        return;
    }
    common::assert_refused(response, status, code).await;
}

/// Asserts that `route` refuses `hidden` exactly as it refuses `missing`: the same status and
/// body but for the request id and the requested path. A HEAD answer has no body, so only its
/// statuses are compared.
async fn assert_refused_like(
    route: Route,
    (hidden, hidden_path): (reqwest::Response, &str),
    (missing, missing_path): (reqwest::Response, &str),
    status: u16,
    code: ErrorCode,
) {
    if matches!(route, Route::Head) {
        assert_eq!(hidden.status(), status, "{route:?} {hidden_path}");
        assert_eq!(missing.status(), status, "{route:?} {missing_path}");
        return;
    }
    let hidden = common::assert_refused(hidden, status, code).await;
    let missing = common::assert_refused(missing, status, code).await;
    assert_eq!(
        comparable(hidden, hidden_path),
        comparable(missing, missing_path),
        "{route:?}"
    );
}

/// Asserts that `actor` gets, at `hidden_path`, the answer for a path where nothing is
/// stored. PUT creates a missing path, so there the refusal is checked on its own.
async fn assert_hidden(actor: &Actor<'_>, route: Route, hidden_path: &str) {
    let hidden = status_as(actor, route, hidden_path).await;
    if matches!(route, Route::Put) {
        let error = common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
        assert_eq!(error.path.as_deref(), Some(hidden_path), "{route:?}");
        return;
    }
    let missing = status_as(actor, route, MISSING).await;
    assert_refused_like(
        route,
        (hidden, hidden_path),
        (missing, MISSING),
        404,
        ErrorCode::NotFound,
    )
    .await;
}

#[tokio::test]
async fn a_file_outside_the_token_paths_answers_like_nothing_there() {
    let app = TestApp::spawn().await;
    let issuer = app.issuer();
    let token = issuer.token(&app.tenant, "alice", READ_WRITE_SCOPES, Some(&["/a"]));
    app.db_insert_file("/b").await;

    let actor = app.with_token(&token);

    for route in ALL_ROUTES {
        let blocked_by_file = status_as(&actor, route, "/b/x").await;
        let missing = status_as(&actor, route, "/c/x").await;
        assert_refused_like(
            route,
            (blocked_by_file, "/b/x"),
            (missing, "/c/x"),
            403,
            ErrorCode::Forbidden,
        )
        .await;
    }
}

#[tokio::test]
async fn a_file_behind_a_readable_link_outside_the_token_paths_answers_like_nothing_there() {
    let app = TestApp::spawn().await;
    let issuer = app.issuer();
    let token = issuer.token(&app.tenant, "alice", READ_WRITE_SCOPES, Some(&["/me"]));
    app.db_insert_anchor("/shared").await;
    app.db_insert_file("/shared/f.md").await;
    app.db_insert_link("/me/l", "/shared", true).await;

    let actor = app.with_token(&token);

    for route in ALL_ROUTES {
        let blocked_by_file = status_as(&actor, route, "/me/l/f.md/x").await;
        let missing = status_as(&actor, route, "/me/l/g.md/x").await;
        assert_refused_like(
            route,
            (blocked_by_file, "/me/l/f.md/x"),
            (missing, "/me/l/g.md/x"),
            403,
            ErrorCode::Forbidden,
        )
        .await;
    }

    // Control: the path really is obstructed. Without the paths restriction the readable file
    // in the way is reported.
    let unrestricted = issuer.token(&app.tenant, "alice", READ_WRITE_SCOPES, None);
    let unrestricted = app.with_token(&unrestricted);
    for route in ALL_ROUTES {
        let visible = status_as(&unrestricted, route, "/me/l/f.md/x").await;
        assert_refused_on(route, visible, 409, ErrorCode::NotADirectory).await;
    }
}

/// `/team` is an anchor alice cannot read, `/team/projects` is an implicit folder whose
/// nearest carrier is `/team`, and `/team/projects/p1` is readable to her. `/vault` is an
/// anchor alice cannot read with nothing readable below it.
async fn unreadable_anchors(app: &TestApp) {
    app.root().seed_text("/team/projects/p1/t.md", "x").await;
    app.root().seed_text("/vault/s.md", "x").await;
    app.db_make_carrier("/team", &[]).await;
    app.db_make_carrier("/team/projects/p1", &[("user", "alice", true, true)])
        .await;
    app.db_make_carrier("/vault", &[]).await;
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
        assert_hidden(&alice, route, "/vault").await;
    }
    for route in [Route::Stat, Route::List] {
        for folder in ["/team", "/team/projects"] {
            let response = status_as(&alice, route, folder).await;
            assert_eq!(response.status(), 200, "{route:?} {folder}");
        }
        assert_hidden(&alice, route, "/vault").await;
    }
}

#[tokio::test]
async fn a_listed_unreadable_anchor_is_not_writable() {
    let app = TestApp::spawn().await;
    unreadable_anchors(&app).await;
    app.root().seed_text("/plain/p1/t.md", "x").await;
    app.db_make_carrier("/plain/p1", &[("user", "alice", true, true)])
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
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/private/loop", &[("user", "bob", true, true)])
        .await;
    app.owner_sql(
        "UPDATE nodes SET kind = 'link', traverse = true, target_id = id
         WHERE tenant_id = $1 AND path = '/private/loop'",
    )
    .await;

    for route in ALL_ROUTES {
        assert_hidden(&app.user("alice"), route, "/private/loop/x").await;
        let visible = status_as(&app.user("bob"), route, "/private/loop/x").await;
        assert_refused_on(route, visible, 409, ErrorCode::LinkLoop).await;
    }
}

#[tokio::test]
async fn a_hidden_link_to_a_readable_file_neither_reads_nor_deletes_it() {
    let app = TestApp::spawn().await;
    app.db_insert_anchor("/shared").await;
    app.db_insert_file("/shared/f.md").await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.db_insert_link("/private/alias", "/shared", true).await;
    let alice = app.user("alice");

    for route in [Route::Get, Route::Head, Route::Delete] {
        assert_hidden(&alice, route, "/private/alias/f.md").await;
    }
    assert_eq!(alice.get_file("/shared/f.md").await.status(), 200);
}

/// A file alice cannot read obstructs the path below it, hidden by its folder's carrier
/// (`/vault`) or by its own (`/secret.md`). The resolver reports `not_a_directory` with an
/// obstruction; the concealment middleware turns it into the answer for a missing path, while
/// bob, who can read the file, gets the structural error.
#[tokio::test]
async fn a_hidden_file_in_the_way_answers_not_found() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/vault/s.md", "x").await;
    app.db_make_carrier("/vault", &[("user", "bob", true, true)])
        .await;
    app.root().seed_text("/secret.md", "x").await;
    app.db_make_carrier("/secret.md", &[("user", "bob", true, true)])
        .await;

    for blocked in ["/vault/s.md/x", "/secret.md/x"] {
        for route in ALL_ROUTES {
            assert_hidden(&app.user("alice"), route, blocked).await;
            let visible = status_as(&app.user("bob"), route, blocked).await;
            assert_refused_on(route, visible, 409, ErrorCode::NotADirectory).await;
        }
    }
}

struct CountingAuthenticator {
    inner: Arc<dyn Authenticate>,
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Authenticate for CountingAuthenticator {
    async fn authenticate(&self, headers: &HeaderMap) -> AppResult<Identity> {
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
    let shutdown = tokio_util::sync::CancellationToken::new();
    tokio::spawn(serve_on(listener, state.clone(), shutdown.clone()));
    let mut server = app.server.clone();
    server.metrics_base_url = base_url.clone();
    server.base_url = base_url;
    server.state = state;
    server.shutdown = shutdown;
    let counted = TestApp::from_server(server);
    (counted, calls)
}

/// The concealment middleware answers for the caller the handler sees, authenticated once.
#[tokio::test]
async fn an_obstructed_request_authenticates_once() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/vault/s.md", "x").await;
    app.db_make_carrier("/vault", &[("user", "bob", true, true)])
        .await;
    let (counted, calls) = with_counting_authenticator(&app).await;

    let hidden = status_as(&counted.user("alice"), Route::Get, "/vault/s.md/x").await;

    common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
