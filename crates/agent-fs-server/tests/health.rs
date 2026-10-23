mod common;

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

#[tokio::test]
#[ignore = "enabled in Task 14"]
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
