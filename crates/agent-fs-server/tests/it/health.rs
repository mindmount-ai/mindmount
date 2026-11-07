use crate::common;

use agent_fs_proto::error::ErrorCode;

#[tokio::test]
async fn health_reports_auth_mode_and_request_id() {
    let app = common::TestApp::spawn().await;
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
    let (app, issuer) = common::TestApp::spawn_jwt().await;
    let expired = issuer.expired_token(&app.tenant, "alice", common::ADMIN_SCOPES);
    let rejected = app
        .bearer(&expired, reqwest::Method::GET, "/v1/tenant/settings")
        .send()
        .await
        .unwrap();
    // the expired token is rejected elsewhere
    common::assert_refused(rejected, 401, ErrorCode::Unauthenticated).await;
    let answer = |path: &'static str, token: Option<&str>| {
        let mut request = app.client.get(app.url(path));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        async move {
            let response = request.send().await.unwrap();
            (response.status(), response.text().await.unwrap())
        }
    };

    let health = answer("/health", None).await;
    assert_eq!(health.0, 200, "/health: {}", health.1);
    assert_eq!(answer("/health", Some("garbage")).await, health);
    assert_eq!(answer("/health", Some(&expired)).await, health);

    // The metrics recorder is process-wide and parallel tests in this binary add samples
    // between calls, so only the status and the absence of an error body are comparable.
    for token in [None, Some("garbage"), Some(expired.as_str())] {
        let (status, body) = answer("/metrics", token).await;
        assert_eq!(status, 200, "/metrics with {token:?}: {body}");
        assert!(
            !body.contains("\"code\""),
            "/metrics with {token:?}: {body}"
        );
    }
}

#[tokio::test]
async fn errors_carry_the_request_id() {
    let app = common::TestApp::spawn().await;
    let response = app
        .client
        .get(app.url("/v1/files/nope"))
        .header("x-request-id", "req-123")
        .send()
        .await
        .unwrap();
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
    let db = agent_fs_server::db::Db::connect(&common::env().admin_db_url, 1)
        .await
        .unwrap();
    let isolation = db.role_isolation().await.unwrap();
    assert!(!isolation.bypass_reasons().is_empty());
}
