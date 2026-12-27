//! Token scopes: every route answers a token that lacks the scope it needs with `403
//! forbidden`. The suite fails when a route registered in `api::routes` has no row.

use crate::batch::{BatchForm, item_statuses, items_json, put_json, send_batch};
use crate::common;

use std::collections::BTreeSet;

use common::{Actor, READ_WRITE_SCOPES, TestApp, routed_operations};
use mindmount_proto::api::{AclEntry, MoveRequest, PrincipalType, SetAclRequest};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{ETag, NodeId, Version};
use mindmount_proto::types::EntryMeta;
use reqwest::{Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use uuid::Uuid;

const SUBJECT: &str = "agent";
const READ_ONLY: &str = "fs:read";
const WRITE_ONLY: &str = "fs:write";
const FILES_ROUTE: &str = "/v1/files/{*path}";
const FILE_PATH: &str = "/a/f.md";
/// `%2F` inside a segment is not a valid path.
const INVALID_FILE_URL: &str = "/v1/files/x%2Fy";

/// One operation, and the scopes of a token that lacks what it needs.
struct ScopeCase {
    method: Method,
    route: &'static str,
    url: String,
    query: &'static [(&'static str, &'static str)],
    headers: Vec<(&'static str, String)>,
    body: Option<Value>,
    lacking_token_scope: &'static str,
}

impl ScopeCase {
    fn new(method: Method, route: &'static str, lacking_token_scope: &'static str) -> Self {
        Self {
            method,
            route,
            url: route.to_owned(),
            query: &[],
            headers: Vec::new(),
            body: None,
            lacking_token_scope,
        }
    }

    fn file(method: Method, lacking_token_scope: &'static str) -> Self {
        Self {
            url: Actor::file_url(FILE_PATH),
            ..Self::new(method, FILES_ROUTE, lacking_token_scope)
        }
    }

    fn query(mut self, query: &'static [(&'static str, &'static str)]) -> Self {
        self.query = query;
        self
    }

    fn header(mut self, name: &'static str, value: String) -> Self {
        self.headers.push((name, value));
        self
    }

    fn json(mut self, body: Value) -> Self {
        self.body = Some(body);
        self
    }

    fn operation(&self) -> String {
        format!("{} {}", self.method, self.route)
    }

    fn apply(&self, mut request: RequestBuilder) -> RequestBuilder {
        request = request.query(self.query);
        for (name, value) in &self.headers {
            request = request.header(*name, value);
        }
        match &self.body {
            Some(body) => request.json(body),
            None => request,
        }
    }
}

const PATH_QUERY: &[(&str, &str)] = &[("path", "/a")];
const FILE_QUERY: &[(&str, &str)] = &[("path", FILE_PATH)];

fn write_cases() -> Vec<ScopeCase> {
    let if_match = ETag::current(NodeId::new(Uuid::nil()), Version::new(1)).to_string();
    vec![
        ScopeCase::file(Method::PUT, READ_ONLY),
        ScopeCase::file(Method::DELETE, READ_ONLY),
        ScopeCase::file(Method::PATCH, READ_ONLY).header("if-match", if_match),
        ScopeCase::new(Method::POST, "/v1/edit", READ_ONLY)
            .json(json!({"path": FILE_PATH, "old": "a", "new": "b"})),
        ScopeCase::new(Method::PATCH, "/v1/metadata", READ_ONLY)
            .json(json!({"path": FILE_PATH, "metadata": {}})),
        ScopeCase::new(Method::PATCH, "/v1/executable", READ_ONLY)
            .json(json!({"path": FILE_PATH, "executable": true})),
        ScopeCase::new(Method::POST, "/v1/move", READ_ONLY)
            .json(json!({"from": FILE_PATH, "to": "/a/g.md"})),
        ScopeCase::new(Method::POST, "/v1/delete-folder", READ_ONLY).json(json!({"path": "/a"})),
        ScopeCase::new(Method::POST, "/v1/batch", READ_ONLY),
    ]
}

fn read_cases() -> Vec<ScopeCase> {
    vec![
        ScopeCase::file(Method::GET, WRITE_ONLY),
        ScopeCase::file(Method::HEAD, WRITE_ONLY),
        ScopeCase::new(Method::GET, "/v1/stat", WRITE_ONLY).query(FILE_QUERY),
        ScopeCase::new(Method::GET, "/v1/list", WRITE_ONLY).query(PATH_QUERY),
        ScopeCase::new(Method::GET, "/v1/tree", WRITE_ONLY).query(PATH_QUERY),
        ScopeCase::new(Method::POST, "/v1/glob", WRITE_ONLY)
            .json(json!({"path": "/a", "pattern": "*"})),
        ScopeCase::new(Method::POST, "/v1/grep", WRITE_ONLY)
            .json(json!({"path": "/a", "pattern": "x"})),
        ScopeCase::new(Method::POST, "/v1/read-batch", WRITE_ONLY)
            .json(json!({"paths": [FILE_PATH]})),
        ScopeCase::new(Method::POST, "/v1/lookup", WRITE_ONLY)
            .json(json!({"node_ids": [Uuid::nil()]})),
        ScopeCase::new(Method::GET, "/v1/acl/readable-ids", WRITE_ONLY),
        // Refused before the upgrade, so a plain request shows it.
        ScopeCase::new(Method::GET, "/v1/feed", WRITE_ONLY),
    ]
}

/// The change log and the version list need `fs:history`; `fs:read` alone shows no history.
fn history_cases() -> Vec<ScopeCase> {
    vec![
        ScopeCase::new(Method::GET, "/v1/changes", READ_WRITE_SCOPES).query(PATH_QUERY),
        ScopeCase::new(Method::GET, "/v1/versions", READ_WRITE_SCOPES).query(FILE_QUERY),
    ]
}

/// A restore writes old content: `fs:write` is not enough without `fs:versions`.
fn restore_cases() -> Vec<ScopeCase> {
    vec![
        ScopeCase::new(Method::POST, "/v1/restore", READ_WRITE_SCOPES)
            .json(json!({"path": FILE_PATH, "at": "1"})),
    ]
}

fn admin_cases() -> Vec<ScopeCase> {
    vec![
        ScopeCase::new(Method::GET, "/v1/tenant/settings", READ_WRITE_SCOPES),
        ScopeCase::new(Method::PUT, "/v1/tenant/settings", READ_WRITE_SCOPES).json(json!({})),
        ScopeCase::new(Method::GET, "/v1/acl", READ_WRITE_SCOPES).query(PATH_QUERY),
        ScopeCase::new(Method::PUT, "/v1/acl", READ_WRITE_SCOPES)
            .json(json!({"path": "/a", "entries": []})),
        ScopeCase::new(Method::DELETE, "/v1/acl", READ_WRITE_SCOPES).query(PATH_QUERY),
        ScopeCase::new(Method::GET, "/v1/anchors", READ_WRITE_SCOPES).query(PATH_QUERY),
        ScopeCase::new(Method::PUT, "/v1/anchors", READ_WRITE_SCOPES).json(json!({"path": "/a"})),
        ScopeCase::new(Method::DELETE, "/v1/anchors", READ_WRITE_SCOPES).query(PATH_QUERY),
        ScopeCase::new(
            Method::POST,
            "/v1/history/purge",
            "fs:read fs:write fs:versions",
        )
        .json(json!({"path": "/a"})),
        ScopeCase::new(Method::POST, "/v1/links", READ_WRITE_SCOPES)
            .json(json!({"path": "/l", "target": "/a"})),
        ScopeCase::new(Method::DELETE, "/v1/links", READ_WRITE_SCOPES).query(&[("path", "/l")]),
    ]
}

fn all_cases() -> Vec<ScopeCase> {
    let mut cases = write_cases();
    cases.extend(read_cases());
    cases.extend(history_cases());
    cases.extend(restore_cases());
    cases.extend(admin_cases());
    cases
}

/// A `403` with the `forbidden` code; `HEAD` has no body to carry the code.
async fn assert_forbidden(case: &ScopeCase, request: RequestBuilder) {
    let response = request.send().await.unwrap();
    let operation = case.operation();
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "{operation}");
    if case.method != Method::HEAD {
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["code"], "forbidden", "{operation}: {body}");
    }
}

#[test]
fn every_routed_operation_has_a_scope_case() {
    let covered: BTreeSet<String> = all_cases().iter().map(ScopeCase::operation).collect();
    let missing: Vec<_> = routed_operations().difference(&covered).cloned().collect();
    assert!(
        missing.is_empty(),
        "routes without a scope case: {missing:?}"
    );
}

#[tokio::test]
async fn jwt_tokens_lacking_the_scope_are_forbidden() {
    let app = TestApp::spawn().await;
    let issuer = app.issuer();
    for case in all_cases() {
        let token = issuer.token(&app.tenant, SUBJECT, case.lacking_token_scope, None);
        let request = case.apply(app.bearer(&token, case.method.clone(), &case.url));
        assert_forbidden(&case, request).await;
    }
}

async fn error_of(request: RequestBuilder) -> (StatusCode, Value) {
    let response = request.send().await.unwrap();
    let status = response.status();
    (status, response.json().await.unwrap())
}

/// A file write checks the scope before the path; a file read parses the path first.
#[tokio::test]
async fn a_write_checks_the_scope_before_the_path_and_a_read_parses_the_path_first() {
    let app = TestApp::spawn().await;
    let issuer = app.issuer();
    let reader = issuer.token(&app.tenant, SUBJECT, READ_ONLY, None);
    let writer = issuer.token(&app.tenant, SUBJECT, WRITE_ONLY, None);

    let (status, body) =
        error_of(app.bearer(&reader, Method::PUT, INVALID_FILE_URL).body("x")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "forbidden");

    let (status, body) = error_of(app.bearer(&writer, Method::GET, INVALID_FILE_URL)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "invalid_path");
}

/// The concealment middleware authenticates every request; the route's extractor must use
/// that outcome, a failure included, instead of verifying the token again.
#[tokio::test]
async fn a_rejected_token_is_verified_once_per_request() {
    let (_guard, logs) = common::logs::capture();
    let app = common::TestApp::spawn().await;
    let issuer = app.issuer();
    let expired = issuer.expired_token(&app.tenant, "alice", common::ADMIN_SCOPES);
    let response = app
        .bearer(&expired, Method::GET, "/v1/tenant/settings")
        .send()
        .await
        .unwrap();
    common::assert_refused(response, 401, ErrorCode::Unauthenticated).await;
    assert_eq!(
        logs.text().matches("token rejected").count(),
        1,
        "{}",
        logs.text()
    );
}

/// Open mode is root and holds every scope.
#[tokio::test]
async fn open_mode_without_identity_is_root() {
    let app = TestApp::spawn_open().await;
    let response = app
        .root()
        .request(Method::GET, "/v1/tenant/settings")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(app.root().put_text(FILE_PATH, "x").await.status(), 201);
}

/// The status of each history route for a caller holding only `scope`, with a
/// file at `FILE_PATH`.
async fn history_statuses(app: &TestApp, scope: &str) -> Vec<(String, StatusCode)> {
    let mut statuses = Vec::new();
    for case in history_cases() {
        let request = app
            .user(SUBJECT)
            .scope(scope)
            .request(case.method.clone(), &case.url);
        let response = case.apply(request).send().await.unwrap();
        statuses.push((case.operation(), response.status()));
    }
    statuses
}

async fn assert_history_statuses(scope: &str, expected: StatusCode) {
    let app = TestApp::spawn().await;
    app.root().seed_text(FILE_PATH, "x").await;
    for (operation, status) in history_statuses(&app, scope).await {
        assert_eq!(status, expected, "{scope}: {operation}");
    }
}

/// The actor names who acted for the principal; access is the principal's alone.
#[tokio::test]
async fn act_never_changes_access() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/r/f.md", "x").await;
    app.restrict("/r", "alice").await;

    let through_agent = app
        .user("alice")
        .act("claude-code")
        .get_file("/r/f.md")
        .await;
    assert_eq!(through_agent.status(), StatusCode::OK);

    common::assert_refused(
        app.user("bob").act("alice").get_file("/r/f.md").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    common::assert_refused(
        app.user("bob").get_file("/r/f.md").await,
        404,
        ErrorCode::NotFound,
    )
    .await;

    let write_through_agent = app
        .user("alice")
        .act("claude-code")
        .put_text("/r/f.md", "y")
        .await;
    assert!(write_through_agent.status().is_success());
    common::assert_refused(
        app.user("bob").put_text("/r/f.md", "z").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    common::assert_refused(
        app.user("bob").act("alice").put_text("/r/f.md", "z").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
}

/// The node and ACL columns name who is accountable, the principal, never the agent.
#[tokio::test]
async fn act_tokens_record_the_principal_on_nodes() {
    let app = TestApp::spawn().await;
    app.user("alice")
        .act("claude-code")
        .seed_text("/n.md", "x")
        .await;
    let meta: EntryMeta = app.root().stat("/n.md").await.json().await.unwrap();
    assert_eq!(meta.created_by.as_deref(), Some("alice"));
    assert_eq!(meta.modified_by.as_deref(), Some("alice"));

    let entries = SetAclRequest {
        path: common::p("/n.md"),
        entries: vec![AclEntry {
            principal_type: PrincipalType::User,
            principal_id: "bob".to_owned(),
            can_read: true,
            can_write: false,
        }],
    };
    let response = app
        .root()
        .act("claude-code")
        .request(Method::PUT, "/v1/acl")
        .json(&entries)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let granted_by: Vec<String> = sqlx::query_scalar(
        "SELECT granted_by FROM acl_entries WHERE tenant_id = $1 AND principal_id = 'bob'",
    )
    .bind(app.tenant_id().await)
    .fetch_all(app.owner_pool().await)
    .await
    .unwrap();
    assert_eq!(granted_by, ["root"]);
}

/// The statements that write many change rows at once, a move (`record_changes`) and a keyed
/// batch put (`record_changes_and_keys`), keep the principal and the actor apart.
#[tokio::test]
async fn bulk_change_statements_keep_principal_and_actor_apart() {
    let app = TestApp::spawn().await;
    let agent = || app.user("alice").act("claude-code");
    agent().seed_text("/m.md", "x").await;
    let moved = agent()
        .move_path(&MoveRequest {
            from: common::p("/m.md"),
            to: common::p("/moved.md"),
            overwrite: false,
            target_if_match: None,
            executable: None,
        })
        .await;
    assert_eq!(moved.status(), StatusCode::OK);
    let mut put = put_json("/batch.md", "b");
    put["key"] = Uuid::new_v4().to_string().into();
    let form = BatchForm::new(items_json(vec![put])).part("b", "x");
    assert_eq!(item_statuses(send_batch(agent(), form).await).await, [201]);

    let recorded: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT op, principal, actor FROM changes
         WHERE tenant_id = $1 AND path IN ('/moved.md', '/batch.md') ORDER BY id",
    )
    .bind(app.tenant_id().await)
    .fetch_all(app.owner_pool().await)
    .await
    .unwrap();
    let expected = |op: &str| (op.to_owned(), "alice".to_owned(), "claude-code".to_owned());
    assert_eq!(recorded, [expected("move"), expected("create")]);
}

/// Open mode has no token: root is both the principal and the actor.
#[tokio::test]
async fn open_mode_records_root_as_principal_and_actor() {
    let app = TestApp::spawn_open().await;
    assert_eq!(app.root().put_text("/o.md", "x").await.status(), 201);
    let recorded: (String, String) = sqlx::query_as(
        "SELECT principal, actor FROM changes WHERE tenant_id = $1 AND path = '/o.md'",
    )
    .bind(app.tenant_id().await)
    .fetch_one(app.owner_pool().await)
    .await
    .unwrap();
    assert_eq!(recorded, ("root".to_owned(), "root".to_owned()));
}

#[tokio::test]
async fn fs_read_alone_sees_no_history() {
    assert_history_statuses(READ_ONLY, StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn fs_versions_implies_fs_history() {
    assert_history_statuses("fs:read fs:versions", StatusCode::OK).await;
}

#[tokio::test]
async fn admin_implies_both() {
    assert_history_statuses("fs:admin", StatusCode::OK).await;
}
