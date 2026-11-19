use crate::common;

use mindmount_proto::error::ErrorCode;
use reqwest::{Method, StatusCode};

#[tokio::test]
async fn health_reports_auth_mode_and_request_id() {
    let app = common::TestApp::spawn_open().await;
    let response = app.client.get(app.url("/health")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.headers().contains_key("x-request-id"));
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["auth_mode"], "none");
}

/// Ruling R20: the public routes ignore a bearer token, so a garbage or expired one answers
/// exactly like none.
#[tokio::test]
async fn public_routes_ignore_a_bad_bearer_token_in_jwt_mode() {
    let app = common::TestApp::spawn().await;
    let issuer = app.issuer();
    let expired = issuer.expired_token(&app.tenant, "alice", common::ADMIN_SCOPES);
    let rejected = app
        .bearer(&expired, reqwest::Method::GET, "/v1/tenant/settings")
        .send()
        .await
        .unwrap();
    // the expired token is rejected elsewhere
    common::assert_refused(rejected, 401, ErrorCode::Unauthenticated).await;
    let answer = |url: String, token: Option<&str>| {
        let mut request = app.client.get(url);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        async move {
            let response = request.send().await.unwrap();
            (response.status(), response.text().await.unwrap())
        }
    };

    let health = answer(app.url("/health"), None).await;
    assert_eq!(health.0, 200, "/health: {}", health.1);
    assert_eq!(answer(app.url("/health"), Some("garbage")).await, health);
    assert_eq!(answer(app.url("/health"), Some(&expired)).await, health);

    let ready = answer(app.url("/ready"), None).await;
    assert_eq!(ready.0, 200, "/ready: {}", ready.1);
    assert_eq!(answer(app.url("/ready"), Some("garbage")).await, ready);
    assert_eq!(answer(app.url("/ready"), Some(&expired)).await, ready);

    // The metrics recorder is process-wide and parallel tests in this binary add samples
    // between calls, so only the status and the absence of an error body are comparable.
    for token in [None, Some("garbage"), Some(expired.as_str())] {
        let (status, body) = answer(app.metrics_url("/metrics"), token).await;
        assert_eq!(status, 200, "/metrics with {token:?}: {body}");
        assert!(
            !body.contains("\"code\""),
            "/metrics with {token:?}: {body}"
        );
    }
}

/// Metrics are operational data: they are served on their own listener, which a deployment
/// keeps off the public network, and never on the API port.
#[tokio::test]
async fn metrics_are_served_on_their_own_listener_only() {
    mindmount_server::telemetry::metrics_handle();
    let app = common::TestApp::spawn().await;
    assert_ne!(app.metrics_base_url, app.base_url);
    app.root()
        .request(Method::GET, "/v1/files/nope")
        .send()
        .await
        .unwrap();
    let metrics = app
        .client
        .get(app.metrics_url("/metrics"))
        .send()
        .await
        .unwrap();
    assert_eq!(metrics.status(), 200);
    assert!(
        metrics
            .text()
            .await
            .unwrap()
            .contains("mindmount_http_requests_total")
    );
    let on_api_port = app.client.get(app.url("/metrics")).send().await.unwrap();
    assert_eq!(on_api_port.status(), 404);
    assert!(on_api_port.headers().contains_key("x-request-id"));
}

#[tokio::test]
async fn errors_carry_the_request_id() {
    let app = common::TestApp::spawn().await;
    let response = app
        .root()
        .request(Method::GET, "/v1/files/nope")
        .header("x-request-id", "req-123")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["request_id"], "req-123");
}

#[tokio::test]
async fn the_test_role_is_subject_to_row_level_security() {
    let app = common::TestApp::spawn().await;
    let isolation = app.state.db.role_isolation().await.unwrap();
    assert!(isolation.bypass_reasons().is_empty());
}

#[tokio::test]
async fn an_owner_role_is_reported_as_bypassing_row_level_security() {
    let db = mindmount_server::db::Db::connect(&common::env().admin_db_url, 1)
        .await
        .unwrap();
    let isolation = db.role_isolation().await.unwrap();
    assert!(!isolation.bypass_reasons().is_empty());
}

/// PgBouncer refuses start-up parameters it does not know, and sqlx sends `extra_float_digits=2`
/// unless told not to.
#[tokio::test]
async fn the_pool_sends_no_extra_float_digits() {
    let app = common::TestApp::spawn().await;
    let (value,): (String,) = sqlx::query_as("SHOW extra_float_digits")
        .fetch_one(app.state.db.pool())
        .await
        .unwrap();
    assert_eq!(value, "1");
}
