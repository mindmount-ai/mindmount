use crate::common;

use agent_fs_proto::error::ErrorCode;
use agent_fs_server::error::AppError;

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
