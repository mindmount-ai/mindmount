use crate::common;

use agent_fs_proto::api::TenantSettings;
use agent_fs_proto::error::ErrorCode;
use agent_fs_server::store::access::OUTSIDE_PATHS;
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

    app.root()
        .seed_text("/long.md", "more than ten bytes")
        .await;
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let is_blob: bool =
        sqlx::query_scalar("SELECT blob_sha256 IS NOT NULL FROM nodes WHERE path = '/long.md'")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert!(is_blob);
}

#[tokio::test]
async fn settings_need_valid_values() {
    let app = TestApp::spawn().await;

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
        common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    }

    let typo = app
        .root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&serde_json::json!({ "inline_text_max_byte": 10 }))
        .send()
        .await
        .unwrap();
    // a PUT replaces every setting
    common::assert_refused(typo, 400, ErrorCode::InvalidRequest).await;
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
    let put = |token: &str| {
        app.with_token(token)
            .request(Method::PUT, "/v1/tenant/settings")
            .json(&inline_limit(10))
            .send()
    };
    // The token holds fs:admin, so the scope check passes: the paths check refuses.
    let refused =
        common::assert_refused(put(&limited).await.unwrap(), 403, ErrorCode::Forbidden).await;
    assert_eq!(refused.message, OUTSIDE_PATHS);
    let get = app
        .with_token(&limited)
        .request(Method::GET, "/v1/tenant/settings")
        .send()
        .await
        .unwrap();
    let refused = common::assert_refused(get, 403, ErrorCode::Forbidden).await;
    assert_eq!(refused.message, OUTSIDE_PATHS);

    let whole_tenant = issuer.token(&app.tenant, "admin", "fs:admin", Some(&["/"]));
    assert_eq!(put(&whole_tenant).await.unwrap().status(), 200);
    let unrestricted = issuer.token(&app.tenant, "admin", "fs:admin", None);
    assert_eq!(put(&unrestricted).await.unwrap().status(), 200);
}

/// Who changed which tenant setting is in the log (owner decision B-37: a log line, no
/// audit row).
#[tokio::test]
async fn a_settings_change_is_logged() {
    let app = TestApp::spawn().await;
    let change = TenantSettings {
        inline_text_max_bytes: None,
        snapshot_retention_days: None,
        snapshot_keep_last: Some(3),
    };
    let (_guard, logs) = common::logs::capture();
    assert_eq!(put_settings(&app, &change).await.status(), 200);
    let log = logs.text();
    let line = log
        .lines()
        .find(|line| line.contains("tenant settings changed"));
    let line = line.unwrap_or_else(|| panic!("{log}"));
    assert!(line.contains("snapshot_keep_last: Some(3)"), "{line}");
    assert!(line.contains("actor=\"root\""), "{line}");
}

async fn put_settings(app: &TestApp, settings: &TenantSettings) -> reqwest::Response {
    app.root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(settings)
        .send()
        .await
        .unwrap()
}
