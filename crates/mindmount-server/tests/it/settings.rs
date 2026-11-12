use crate::common;

use common::TestApp;
use mindmount_proto::api::TenantSettings;
use mindmount_proto::error::ErrorCode;
use mindmount_server::store::access::OUTSIDE_PATHS;
use mindmount_server::store::settings;
use reqwest::Method;

const OVER_MAX_INLINE_SETTING: usize = 10 * 1024 * 1024;

fn inline_limit(bytes: usize) -> TenantSettings {
    TenantSettings {
        inline_max_bytes: Some(bytes),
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
    assert_eq!(stored_settings(&app).await.inline_max_bytes, Some(10));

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

async fn put_settings_json(app: &TestApp, body: serde_json::Value) -> reqwest::Response {
    app.root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&body)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn the_inline_limit_is_named_inline_max_bytes_and_capped_at_the_ceiling() {
    let app = TestApp::spawn().await;
    let accepted = put_settings_json(&app, serde_json::json!({ "inline_max_bytes": 1024 })).await;
    assert_eq!(accepted.status(), 200);

    let old_name =
        put_settings_json(&app, serde_json::json!({ "inline_text_max_bytes": 1024 })).await;
    common::assert_refused(old_name, 400, ErrorCode::InvalidRequest).await;

    let over = put_settings_json(
        &app,
        serde_json::json!({ "inline_max_bytes": 1024 * 1024 + 1 }),
    )
    .await;
    let error = common::assert_refused(over, 400, ErrorCode::InvalidRequest).await;
    assert!(
        error
            .message
            .contains("inline_max_bytes must be at most 1048576"),
        "{}",
        error.message
    );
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
        .json(&serde_json::json!({ "inline_max_byte": 10 }))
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
        inline_max_bytes: Some(10),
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
        inline_max_bytes: None,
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

fn etag_of(response: &reqwest::Response) -> String {
    response
        .headers()
        .get(reqwest::header::ETAG)
        .unwrap_or_else(|| panic!("no ETag on {}", response.url()))
        .to_str()
        .unwrap()
        .to_owned()
}

async fn put_settings_if_match(
    app: &TestApp,
    settings: &TenantSettings,
    etag: &str,
) -> reqwest::Response {
    app.root()
        .request(Method::PUT, "/v1/tenant/settings")
        .header(reqwest::header::IF_MATCH, etag)
        .json(settings)
        .send()
        .await
        .unwrap()
}

/// A settings conflict names the settings, not a file.
const SETTINGS_CHANGED: &str = "settings changed since they were read";

/// Settings carry a tag; a PUT with a tag that no longer names them is refused (B-21).
#[tokio::test]
async fn settings_carry_an_etag_and_a_stale_if_match_is_refused() {
    let app = TestApp::spawn().await;
    let read = app
        .root()
        .request(Method::GET, "/v1/tenant/settings")
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), 200);
    let first = etag_of(&read);

    let stored = put_settings_if_match(&app, &inline_limit(10), &first).await;
    assert_eq!(stored.status(), 200);
    let second = etag_of(&stored);
    assert_ne!(second, first);

    let stale = put_settings_if_match(&app, &inline_limit(20), &first).await;
    let refused = common::assert_refused(stale, 412, ErrorCode::VersionConflict).await;
    assert_eq!(refused.message, SETTINGS_CHANGED);
    assert_eq!(stored_settings(&app).await, inline_limit(10));

    assert_eq!(put_settings(&app, &inline_limit(30)).await.status(), 200);
    assert_eq!(stored_settings(&app).await, inline_limit(30));
}

/// The swap is in the UPDATE itself: a write against JSON that another admin replaced after
/// the tag check is refused, not applied (B-21).
#[tokio::test]
async fn a_settings_swap_against_replaced_json_is_refused() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    let (_, read) = settings::get_stored(&app.state.db, tenant).await.unwrap();
    assert_eq!(put_settings(&app, &inline_limit(10)).await.status(), 200);

    let refused = settings::put(&app.state, tenant, "root", &inline_limit(20), Some(&read))
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::VersionConflict);
    assert_eq!(refused.message, SETTINGS_CHANGED);
    assert_eq!(stored_settings(&app).await, inline_limit(10));
}
