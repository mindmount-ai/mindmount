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
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, external_key, content, content_sha256, size_bytes, created_by, modified_by)
         SELECT $1, 'no-leading-slash', 'file', acl_node_id, 'bad:1', 'x', sha256('x'::bytea), 1, 't', 't'
         FROM nodes WHERE tenant_id = $1 AND path = '/'",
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
