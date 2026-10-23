mod common;

use agent_fs_proto::api::{
    AclEntry, CreateLinkRequest, GlobRequest, GlobResponse, PrincipalType, SetAclRequest,
    TruncatedReason,
};
use agent_fs_proto::path::FsPath;
use common::{Actor, JwtIssuer, TestApp};
use reqwest::Method;

const ADMIN_SCOPES: &str = "fs:read fs:write fs:admin";

pub fn p(raw: &str) -> FsPath {
    FsPath::parse(raw).unwrap()
}

pub async fn link(app: &TestApp, path: &str, target: &str, traverse: bool) {
    let body = CreateLinkRequest {
        path: p(path),
        target: p(target),
        traverse,
    };
    let response = app
        .root()
        .request(Method::POST, "/v1/links")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
}

pub async fn restrict(app: &TestApp, path: &str, user: &str) {
    let body = SetAclRequest {
        path: p(path),
        entries: vec![AclEntry {
            principal_type: PrincipalType::User,
            principal_id: user.into(),
            can_read: true,
            can_write: true,
        }],
    };
    let response = app
        .root()
        .request(Method::PUT, "/v1/acl")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

async fn glob_status(actor: Actor<'_>, path: &str, pattern: &str) -> u16 {
    let body = GlobRequest {
        path: p(path),
        pattern: pattern.into(),
        limit: None,
    };
    let response = actor
        .request(Method::POST, "/v1/glob")
        .json(&body)
        .send()
        .await
        .unwrap();
    response.status().as_u16()
}

async fn glob(actor: Actor<'_>, path: &str, pattern: &str, limit: Option<usize>) -> GlobResponse {
    let body = GlobRequest {
        path: p(path),
        pattern: pattern.into(),
        limit,
    };
    let response = actor
        .request(Method::POST, "/v1/glob")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

fn strs(paths: &[FsPath]) -> Vec<&str> {
    paths.iter().map(FsPath::as_str).collect()
}

#[tokio::test]
async fn globs_with_star_and_double_star() {
    let app = TestApp::spawn().await;
    for f in [
        "/kb/a.md",
        "/kb/b.txt",
        "/kb/x/c.md",
        "/kb/x/y/d.md",
        "/other/e.md",
    ] {
        app.root().put_text(f, "x").await;
    }
    assert_eq!(
        strs(&glob(app.root(), "/kb", "*.md", None).await.paths),
        vec!["/kb/a.md"]
    );
    assert_eq!(
        strs(&glob(app.root(), "/kb", "**/*.md", None).await.paths),
        vec!["/kb/a.md", "/kb/x/c.md", "/kb/x/y/d.md"]
    );
    assert_eq!(
        strs(&glob(app.root(), "/kb", "x/**/*.md", None).await.paths),
        vec!["/kb/x/c.md", "/kb/x/y/d.md"]
    );
    assert_eq!(
        strs(&glob(app.root(), "/", "**/d.md", None).await.paths),
        vec!["/kb/x/y/d.md"]
    );
}

#[tokio::test]
async fn follows_only_traversable_readable_links_with_virtual_paths() {
    let app = TestApp::spawn().await;
    app.root().put_text("/projects/p-1/t.md", "x").await;
    app.root().put_text("/projects/p-2/t.md", "x").await;
    app.root().put_text("/accounts/acme/info.md", "x").await;
    restrict(&app, "/projects/p-2", "bob").await;
    link(&app, "/me/p-1", "/projects/p-1", true).await;
    link(&app, "/me/p-2", "/projects/p-2", true).await;
    link(&app, "/me/acme", "/accounts/acme", false).await;
    let found = glob(app.user("alice"), "/me", "**/*.md", None).await;
    assert_eq!(strs(&found.paths), vec!["/me/p-1/t.md"]);
    assert!(found.complete);
}

#[tokio::test]
async fn link_cycles_terminate() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a/f.md", "x").await;
    app.root().put_text("/b/g.md", "x").await;
    link(&app, "/a/to-b", "/b", true).await;
    link(&app, "/b/to-a", "/a", true).await;
    let found = glob(app.root(), "/a", "**/*.md", None).await;
    assert_eq!(strs(&found.paths), vec!["/a/f.md", "/a/to-b/g.md"]);
}

#[tokio::test]
async fn hides_unreadable_files_and_reports_truncation() {
    let app = TestApp::spawn().await;
    for i in 0..5 {
        app.root().put_text(&format!("/kb/f{i}.md"), "x").await;
    }
    app.root().put_text("/kb/secret/s.md", "x").await;
    restrict(&app, "/kb/secret", "bob").await;
    let found = glob(app.user("alice"), "/kb", "**/*.md", Some(3)).await;
    assert_eq!(
        strs(&found.paths),
        vec!["/kb/f0.md", "/kb/f1.md", "/kb/f2.md"]
    );
    assert!(!found.complete);
    assert_eq!(found.truncated_reason, Some(TruncatedReason::Limit));
}

#[tokio::test]
async fn an_unreadable_link_is_not_searchable_even_when_its_target_is_readable() {
    let app = TestApp::spawn().await;
    app.root().put_text("/shared/doc.md", "x").await;
    app.root().put_text("/private/own.md", "x").await;
    restrict(&app, "/private", "bob").await;
    link(&app, "/private/alias", "/shared", true).await;
    assert_eq!(
        glob_status(app.user("alice"), "/private/alias", "**/*.md").await,
        404
    );
    assert_eq!(
        strs(
            &glob(app.user("alice"), "/shared", "**/*.md", None)
                .await
                .paths
        ),
        vec!["/shared/doc.md"]
    );
}

#[tokio::test]
async fn a_hidden_link_inside_the_searched_folder_is_not_followed() {
    let app = TestApp::spawn().await;
    app.root().put_text("/shared/doc.md", "x").await;
    app.root().put_text("/kb/sec/own.md", "x").await;
    app.root().put_text("/kb/open.md", "x").await;
    restrict(&app, "/kb/sec", "bob").await;
    link(&app, "/kb/sec/alias", "/shared", true).await;
    let found = glob(app.user("alice"), "/kb", "**/*.md", None).await;
    assert_eq!(strs(&found.paths), vec!["/kb/open.md"]);
    let as_bob = glob(app.user("bob"), "/kb", "**/*.md", None).await;
    assert_eq!(
        strs(&as_bob.paths),
        vec!["/kb/open.md", "/kb/sec/alias/doc.md", "/kb/sec/own.md"]
    );
}

#[tokio::test]
async fn a_search_root_that_is_a_file_answers_by_visibility() {
    let app = TestApp::spawn().await;
    app.root().put_text("/kb/mine.md", "x").await;
    app.root().put_text("/vault/secret.md", "x").await;
    app.root().put_text("/private/own.md", "x").await;
    restrict(&app, "/vault", "bob").await;
    restrict(&app, "/private", "bob").await;
    link(&app, "/private/to-file", "/kb/mine.md", true).await;
    let alice = || app.user("alice");
    assert_eq!(glob_status(alice(), "/vault/secret.md", "*").await, 404);
    assert_eq!(glob_status(alice(), "/kb/mine.md", "*").await, 409);
    assert_eq!(glob_status(alice(), "/private/to-file", "*").await, 404);
}

/// Hidden scopes are neither searched nor counted, so they can't push visible ones out or
/// reveal themselves through a `scopes` truncation.
#[tokio::test]
async fn hidden_scopes_do_not_count_against_the_scope_limit() {
    let app = TestApp::spawn_with(|config| config.limits.search_max_scopes = 3).await;
    app.root().put_text("/kb/own.md", "x").await;
    for i in 0..4 {
        app.root().put_text(&format!("/vault/v{i}/s.md"), "x").await;
        restrict(&app, &format!("/vault/v{i}"), "bob").await;
        link(
            &app,
            &format!("/kb/a-hidden-{i}"),
            &format!("/vault/v{i}"),
            true,
        )
        .await;
    }
    for i in 0..2 {
        app.root().put_text(&format!("/pub/p{i}/t.md"), "x").await;
        link(
            &app,
            &format!("/kb/z-open-{i}"),
            &format!("/pub/p{i}"),
            true,
        )
        .await;
    }
    let found = glob(app.user("alice"), "/kb", "**/*.md", None).await;
    assert_eq!(
        strs(&found.paths),
        vec!["/kb/own.md", "/kb/z-open-0/t.md", "/kb/z-open-1/t.md"]
    );
    assert!(found.complete, "{:?}", found.truncated_reason);
}

#[tokio::test]
async fn scopes_outside_the_token_paths_do_not_count_against_the_scope_limit() {
    use agent_fs_server::auth::{Caller, Scopes};

    let app = TestApp::spawn_with(|config| config.limits.search_max_scopes = 3).await;
    app.root().put_text("/me/own.md", "x").await;
    for i in 0..4 {
        app.root().put_text(&format!("/out/o{i}/s.md"), "x").await;
        link(&app, &format!("/me/a-out-{i}"), &format!("/out/o{i}"), true).await;
    }
    for i in 0..2 {
        app.root().put_text(&format!("/me/in/p{i}/t.md"), "x").await;
        link(
            &app,
            &format!("/me/z-in-{i}"),
            &format!("/me/in/p{i}"),
            true,
        )
        .await;
    }
    let restricted = Caller {
        tenant: app.tenant.clone(),
        principal: "agent".into(),
        groups: Vec::new(),
        scopes: Scopes::parse("fs:read fs:admin"),
        paths: Some(vec![p("/me")]),
        root: false,
    };
    let request = GlobRequest {
        path: p("/me"),
        pattern: "*/t.md".into(),
        limit: None,
    };
    let tenant = app.tenant_uuid().await;
    let found = agent_fs_server::store::search::glob(&app.state, tenant, &restricted, &request)
        .await
        .unwrap();
    assert_eq!(
        strs(&found.paths),
        vec!["/me/z-in-0/t.md", "/me/z-in-1/t.md"]
    );
    assert!(found.complete, "{:?}", found.truncated_reason);
}

#[tokio::test]
async fn a_spent_time_budget_returns_partial_results() {
    let app = TestApp::spawn_with(|config| config.limits.search_time_budget_ms = 0).await;
    app.root().put_text("/kb/a.md", "x").await;
    let found = glob(app.root(), "/kb", "**/*.md", None).await;
    assert!(!found.complete);
    assert_eq!(found.truncated_reason, Some(TruncatedReason::Time));
}

#[tokio::test]
async fn a_statement_timeout_counts_as_an_exhausted_budget() {
    use agent_fs_server::store::search::{limit_statement_time, within_budget};
    use std::time::{Duration, Instant};

    let app = TestApp::spawn().await;
    let mut tx = app
        .state
        .db
        .tenant_read_tx(app.tenant_uuid().await)
        .await
        .unwrap();
    assert!(
        limit_statement_time(&mut tx, Instant::now() + Duration::from_millis(20))
            .await
            .unwrap()
    );
    let slept = sqlx::query("SELECT pg_sleep(1)").execute(&mut *tx).await;
    assert!(within_budget(slept).unwrap().is_none());
    tx.rollback().await.unwrap();
}

async fn put_with_token(app: &TestApp, token: &str, path: &str) {
    let response = app
        .client
        .put(app.url(&Actor::file_url(path)))
        .bearer_auth(token)
        .header("content-type", "text/markdown")
        .body("x")
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{path}");
}

async fn link_with_token(app: &TestApp, token: &str, path: &str, target: &str) {
    let body = CreateLinkRequest {
        path: p(path),
        target: p(target),
        traverse: true,
    };
    let response = app
        .client
        .post(app.url("/v1/links"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201, "{path}");
}

async fn glob_with_token(app: &TestApp, token: &str, path: &str) -> reqwest::Response {
    let body = GlobRequest {
        path: p(path),
        pattern: "**/*.md".into(),
        limit: None,
    };
    app.client
        .post(app.url("/v1/glob"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap()
}

/// `/me/out` leads to `/a`, outside the token's paths, and `/a/back` leads back into `/me`.
/// The second hop names a link inside `/a`, so it must stay hidden as well.
#[tokio::test]
async fn a_paths_token_sees_no_scope_outside_its_paths_nor_reached_through_one() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let admin = issuer.token(&app.tenant, "setup", ADMIN_SCOPES, None);
    for file in ["/me/f.md", "/me/z/h.md", "/a/g.md"] {
        put_with_token(&app, &admin, file).await;
    }
    link_with_token(&app, &admin, "/me/out", "/a").await;
    link_with_token(&app, &admin, "/a/back", "/me/z").await;
    let narrow = issuer.token(&app.tenant, "agent", ADMIN_SCOPES, Some(&["/me"]));

    let response = glob_with_token(&app, &narrow, "/me").await;
    assert_eq!(response.status(), 200);
    let found: GlobResponse = response.json().await.unwrap();
    assert_eq!(strs(&found.paths), vec!["/me/f.md", "/me/z/h.md"]);

    assert_eq!(glob_with_token(&app, &narrow, "/a").await.status(), 403);
    assert_eq!(
        glob_with_token(&app, &narrow, "/me/out").await.status(),
        403
    );
}
