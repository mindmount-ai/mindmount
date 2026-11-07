use crate::common;

use agent_fs_proto::api::TenantSettings;
use common::TestApp;
use reqwest::Method;

const OVER_MAX_INLINE_SETTING: usize = 10 * 1024 * 1024;

fn inline_limit(bytes: usize) -> TenantSettings {
    TenantSettings {
        inline_text_max_bytes: Some(bytes),
        snapshot_retention_days: None,
        snapshot_keep_last: None,
    }
}

async fn stored_settings(app: &TestApp) -> TenantSettings {
    app.root()
        .request(Method::GET, "/v1/tenant/settings")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn admin_sets_inline_limit_and_writes_follow_it() {
    let app = TestApp::spawn().await;
    let response = app
        .root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&inline_limit(10))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(stored_settings(&app).await.inline_text_max_bytes, Some(10));

    app.root().put_text("/long.md", "more than ten bytes").await;
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let is_blob: bool =
        sqlx::query_scalar("SELECT blob_sha256 IS NOT NULL FROM nodes WHERE path = '/long.md'")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert!(is_blob);
}

#[tokio::test]
async fn settings_need_admin_and_valid_values() {
    let app = TestApp::spawn().await;
    let forbidden = app
        .user("alice")
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&inline_limit(10))
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status(), 403);
    let forbidden_read = app
        .user("alice")
        .request(Method::GET, "/v1/tenant/settings")
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden_read.status(), 403);

    let invalid_values = [
        inline_limit(OVER_MAX_INLINE_SETTING),
        TenantSettings {
            snapshot_keep_last: Some(0),
            ..TenantSettings::default()
        },
    ];
    for invalid in invalid_values {
        let response = app
            .root()
            .request(Method::PUT, "/v1/tenant/settings")
            .json(&invalid)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{invalid:?}");
    }

    let typo = app
        .root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&serde_json::json!({ "inline_text_max_byte": 10 }))
        .send()
        .await
        .unwrap();
    assert_eq!(typo.status(), 400, "a PUT replaces every setting");
    let body: serde_json::Value = typo.json().await.unwrap();
    assert_eq!(body["code"], "invalid_request");
    assert_eq!(stored_settings(&app).await, TenantSettings::default());
}

#[tokio::test]
async fn unset_settings_read_back_as_null_and_a_put_replaces_them() {
    let app = TestApp::spawn().await;
    assert_eq!(stored_settings(&app).await, TenantSettings::default());

    let full = TenantSettings {
        inline_text_max_bytes: Some(10),
        snapshot_retention_days: Some(7),
        snapshot_keep_last: Some(3),
    };
    for settings in [full, TenantSettings::default()] {
        let echoed: TenantSettings = app
            .root()
            .request(Method::PUT, "/v1/tenant/settings")
            .json(&settings)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(echoed, settings);
        assert_eq!(stored_settings(&app).await, settings);
    }
}

#[tokio::test]
async fn tenant_settings_need_a_token_whose_paths_cover_the_root() {
    let (app, issuer) = TestApp::spawn_jwt().await;
    let limited = issuer.token(&app.tenant, "admin", "fs:admin", Some(&["/a"]));
    let put = |token: String| {
        app.client
            .put(app.url("/v1/tenant/settings"))
            .bearer_auth(token)
            .json(&inline_limit(10))
            .send()
    };
    assert_eq!(put(limited.clone()).await.unwrap().status(), 403);
    let get = app
        .client
        .get(app.url("/v1/tenant/settings"))
        .bearer_auth(&limited)
        .send()
        .await
        .unwrap();
    assert_eq!(get.status(), 403);

    let whole_tenant = issuer.token(&app.tenant, "admin", "fs:admin", Some(&["/"]));
    assert_eq!(put(whole_tenant).await.unwrap().status(), 200);
    let unrestricted = issuer.token(&app.tenant, "admin", "fs:admin", None);
    assert_eq!(put(unrestricted).await.unwrap().status(), 200);

    let reader = issuer.token(&app.tenant, "reader", "fs:read", None);
    let denied = app
        .client
        .get(app.url("/v1/tenant/settings"))
        .bearer_auth(&reader)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);
}
