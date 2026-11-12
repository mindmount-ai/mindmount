//! Several server instances on one database: a change made through one is seen by the next
//! request on another.

use crate::common::{self, TestApp};
use mindmount_server::jobs::prune_snapshots;
use reqwest::Method;
use serde_json::json;

async fn put_settings(app: &TestApp, settings: serde_json::Value) {
    let response = app
        .root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&settings)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn a_settings_change_on_one_instance_is_used_by_the_next_write_on_another() {
    let a = TestApp::spawn().await;
    let b = a.spawn_instance().await;
    b.root().put_text("/warm.md", "warm").await; // B reads the settings before the change
    put_settings(&a, json!({ "inline_max_bytes": 16 })).await; // via A
    b.root().put_text("/big.md", &"x".repeat(32)).await;
    assert!(
        common::stored_content(&b, "/big.md")
            .await
            .in_object_storage,
        "B used A's new inline limit at once"
    );
}

#[tokio::test]
async fn a_retention_change_on_one_instance_is_used_by_a_run_on_another() {
    let a = TestApp::spawn().await;
    let b = a.spawn_instance().await;
    a.anchor("/kept", Some(true)).await;
    for i in 0..3 {
        a.root().seed_text("/kept/a.md", &format!("v{i}")).await;
    }
    let tenant = a.tenant_id().await;
    assert_eq!(prune_snapshots(&b.state, tenant).await.unwrap(), 0);

    put_settings(
        &a,
        json!({ "snapshot_keep_last": 1, "snapshot_retention_days": 0 }),
    )
    .await;

    assert_eq!(prune_snapshots(&b.state, tenant).await.unwrap(), 2);
}
