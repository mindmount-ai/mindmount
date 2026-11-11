use crate::common;
use crate::common::TestApp;

use agent_fs_proto::api::LookupRequest;
use agent_fs_proto::error::ErrorCode;
use agent_fs_server::error::AppError;
use reqwest::Method;

/// Deadlock, serialization failure, lock not available, query cancelled.
const RETRYABLE_SQLSTATES: [&str; 4] = ["40P01", "40001", "55P03", "57014"];

#[tokio::test]
async fn retryable_database_errors_are_unavailable_with_retry_after() {
    let pool = common::app_pool().await;
    for sqlstate in RETRYABLE_SQLSTATES {
        let error = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DO $$ BEGIN RAISE EXCEPTION 'raised by test' USING ERRCODE = '{sqlstate}'; END $$"
        )))
        .execute(&pool)
        .await
        .unwrap_err();

        let error = AppError::from(error);
        assert_eq!(error.code, ErrorCode::Unavailable, "{sqlstate}");
        assert!(error.retry_after_secs.is_some(), "{sqlstate}");
        assert!(!error.message.contains("raised by test"), "{sqlstate}");
    }
}

#[tokio::test]
async fn only_a_cancelled_statement_is_marked_as_a_timeout() {
    let pool = common::app_pool().await;
    for sqlstate in RETRYABLE_SQLSTATES {
        let error = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DO $$ BEGIN RAISE EXCEPTION 'raised by test' USING ERRCODE = '{sqlstate}'; END $$"
        )))
        .execute(&pool)
        .await
        .unwrap_err();
        let marked = AppError::from(error).is_statement_timeout();
        assert_eq!(marked, sqlstate == "57014", "{sqlstate}");
    }
    assert!(!AppError::from(sqlx::Error::PoolTimedOut).is_statement_timeout());
}

#[tokio::test]
async fn other_database_errors_stay_internal() {
    let pool = common::app_pool().await;
    let error = sqlx::query("SELECT 1 / 0")
        .execute(&pool)
        .await
        .unwrap_err();
    assert_eq!(AppError::from(error).code, ErrorCode::Internal);
}

#[tokio::test]
async fn a_failing_query_names_the_store_function_that_ran_it() {
    let pool = common::app_pool().await;
    let mut conn = pool.acquire().await.unwrap();
    let error = agent_fs_server::store::node::fetch_node(
        &mut conn,
        agent_fs_server::store::ids::TenantId::new_v4(),
        agent_fs_proto::ids::NodeId::new_v4(),
    )
    .await
    .unwrap_err();
    assert!(error.report().contains("fetch_node"), "{}", error.report());
}

/// A stored path that breaks the path rules is a broken invariant: loading its row fails as an
/// internal error, never as an answer about the request.
#[tokio::test]
async fn a_bad_stored_path_is_an_internal_error_at_load() {
    let app = TestApp::spawn().await;
    app.owner_sql(
        "WITH file AS (
             INSERT INTO nodes (tenant_id, path, kind, acl_node_id, external_key, content, content_sha256, size_bytes, current_version_id, created_by, modified_by)
             SELECT $1, 'no-leading-slash', 'file', acl_node_id, 'bad:1', 'x', sha256('x'::bytea), 1, gen_random_uuid(), 't', 't'
             FROM nodes WHERE tenant_id = $1 AND path = '/'
             RETURNING id, acl_node_id, current_version_id)
         INSERT INTO versions (tenant_id, id, node_id, change_id, acl_node_id, content_sha256, size_bytes)
         SELECT $1, current_version_id, id, nextval('changes_id_seq'), acl_node_id, sha256('x'::bytea), 1
         FROM file",
    )
    .await;
    let request = LookupRequest {
        node_ids: None,
        external_keys: Some(vec!["bad:1".into()]),
    };
    let response = app
        .root()
        .request(Method::POST, "/v1/lookup")
        .json(&request)
        .send()
        .await
        .unwrap();
    common::assert_refused(response, 500, ErrorCode::Internal).await;
}

/// A `?path=` that is not a valid path answers `invalid_path` as JSON on every route that takes
/// one, never axum's plain-text query rejection. The server's query structs read the path as a
/// `String` for this.
#[tokio::test]
async fn an_invalid_query_path_answers_invalid_path() {
    let app = TestApp::spawn().await;
    let routes = [
        (Method::GET, "/v1/stat"),
        (Method::GET, "/v1/list"),
        (Method::GET, "/v1/tree"),
        (Method::GET, "/v1/changes"),
        (Method::GET, "/v1/versions"),
        (Method::GET, "/v1/acl"),
        (Method::DELETE, "/v1/acl"),
        (Method::DELETE, "/v1/anchors"),
        (Method::DELETE, "/v1/links"),
    ];
    for (method, route) in routes {
        let response = app
            .root()
            .request(method, &format!("{route}?path=relative"))
            .send()
            .await
            .unwrap();
        let error = common::assert_refused(response, 400, ErrorCode::InvalidPath).await;
        assert_eq!(error.message, "path must start with '/'", "{route}");
    }
}

/// axum's own rejections answer in plain text with their own statuses; every one must be
/// the API's JSON error with the request id, 400 or 413 as the OpenAPI document says.
#[tokio::test]
async fn rejected_bodies_and_queries_are_json_errors() {
    let app = TestApp::spawn_with(|config| {
        config.limits.batch.write_batch_max_bytes = 1_000;
        // The edit route's body limit is twice this plus 64 KiB of JSON room (`api::edit_body_limit`).
        config.limits.upload.edit_blob_max_bytes = 1_000;
    })
    .await;
    let over_the_edit_limit = "x".repeat(70_000);
    let cases = [
        // a body missing a required field (axum: 422)
        (
            app.root()
                .request(Method::POST, "/v1/move")
                .json(&serde_json::json!({"from": "/a"})),
            400,
            ErrorCode::InvalidRequest,
        ),
        // no content type (axum: 415)
        (
            app.root()
                .request(Method::POST, "/v1/move")
                .body(r#"{"from":"/a","to":"/b"}"#),
            400,
            ErrorCode::InvalidRequest,
        ),
        // a query value of the wrong type (axum: plain-text 400)
        (
            app.root().request(Method::GET, "/v1/list?path=/&limit=abc"),
            400,
            ErrorCode::InvalidRequest,
        ),
        // a body over the route's limit (axum: plain-text 413)
        (
            app.root().request(Method::POST, "/v1/write-batch").json(
                &serde_json::json!({"items": [{"path": "/a", "content": "x".repeat(2_000)}]}),
            ),
            413,
            ErrorCode::TooLarge,
        ),
        // an edit body over the edit route's limit (axum: plain-text 413)
        (
            app.root()
                .request(Method::POST, "/v1/edit")
                .json(&serde_json::json!({"path": "/a.md", "old": over_the_edit_limit, "new": ""})),
            413,
            ErrorCode::TooLarge,
        ),
    ];
    for (request, status, code) in cases {
        let response = request.send().await.unwrap();
        let error = common::assert_refused(response, status, code).await;
        assert!(!error.request_id.is_empty(), "{error:?}");
    }
}

/// Every route that takes one of the strict request bodies refuses a misspelled field with
/// 400 naming it, before it runs. The bodies are the minimal valid ones of
/// `scopes.rs:102-147`, plus the misspelling.
#[tokio::test]
async fn unknown_fields_in_request_bodies_are_rejected() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "x").await;
    let misspelled = |mut body: serde_json::Value| {
        body["if_verison"] = serde_json::json!(1);
        body
    };
    let item = misspelled(serde_json::json!({"path": "/a.md", "content": "x"}));
    let cases = [
        (
            Method::POST,
            "/v1/edit",
            misspelled(serde_json::json!({"path": "/a.md", "old": "x", "new": "y"})),
        ),
        (
            Method::PATCH,
            "/v1/metadata",
            misspelled(serde_json::json!({"path": "/a.md", "metadata": {}})),
        ),
        (
            Method::POST,
            "/v1/move",
            misspelled(serde_json::json!({"from": "/a.md", "to": "/b.md"})),
        ),
        (
            Method::POST,
            "/v1/delete-folder",
            misspelled(serde_json::json!({"path": "/a"})),
        ),
        (
            Method::POST,
            "/v1/restore",
            misspelled(serde_json::json!({"change_id": 1})),
        ),
        (
            Method::POST,
            "/v1/write-batch",
            misspelled(serde_json::json!({"items": [{"path": "/a.md", "content": "x"}]})),
        ),
        (
            Method::POST,
            "/v1/write-batch",
            serde_json::json!({"items": [item]}),
        ),
        (
            Method::POST,
            "/v1/read-batch",
            misspelled(serde_json::json!({"paths": ["/a.md"]})),
        ),
        (
            Method::POST,
            "/v1/lookup",
            misspelled(serde_json::json!({"node_ids": []})),
        ),
        (
            Method::POST,
            "/v1/glob",
            misspelled(serde_json::json!({"path": "/", "pattern": "*"})),
        ),
        (
            Method::POST,
            "/v1/grep",
            misspelled(serde_json::json!({"path": "/", "pattern": "x"})),
        ),
        (
            Method::PUT,
            "/v1/acl",
            misspelled(serde_json::json!({"path": "/a", "entries": []})),
        ),
        (
            Method::PUT,
            "/v1/anchors",
            misspelled(serde_json::json!({"path": "/a"})),
        ),
        (
            Method::POST,
            "/v1/links",
            misspelled(serde_json::json!({"path": "/l", "target": "/a.md"})),
        ),
    ];
    for (method, route, body) in cases {
        let response = app
            .root()
            .request(method.clone(), route)
            .json(&body)
            .send()
            .await
            .unwrap();
        let error = common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;
        assert!(
            error.message.contains("if_verison"),
            "{method} {route}: {error:?}"
        );
    }
    assert_eq!(
        app.root().get_file("/a.md").await.text().await.unwrap(),
        "x",
        "no write ran"
    );
}
