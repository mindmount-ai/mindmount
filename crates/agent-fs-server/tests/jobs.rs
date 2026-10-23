mod common;

use std::time::Duration;

use agent_fs_proto::api::{PutAnchorRequest, TenantSettings};
use agent_fs_server::blobs::BlobKey;
use agent_fs_server::jobs::{
    prune_snapshots, release_lead, sweep_orphan_objects, sweep_unreferenced_blobs, try_lead,
};
use agent_fs_server::store::blob_rows::claim_blob;
use agent_fs_server::store::history::touch_snapshot_blob;
use bytes::Bytes;
use common::{Actor, TestApp, count, p};
use reqwest::Method;

const BLOB_SIZE: usize = 300_000;

async fn put_blob(app: &TestApp, path: &str, fill: u8) {
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url(path))
        .body(vec![fill; BLOB_SIZE])
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
}

async fn blob_keys(app: &TestApp) -> Vec<String> {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT object_key FROM blobs")
        .fetch_all(&mut *tx)
        .await
        .unwrap()
}

async fn object_exists(app: &TestApp, key: &str) -> bool {
    app.state
        .blobs
        .head(&BlobKey::from_stored(key.to_owned()))
        .await
        .unwrap()
        .is_some()
}

async fn enable_snapshots(app: &TestApp, path: &str) {
    let anchor = PutAnchorRequest {
        path: p(path),
        snapshots: Some(true),
    };
    let response = app
        .root()
        .request(Method::PUT, "/v1/anchors")
        .json(&anchor)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
}

#[tokio::test]
async fn unreferenced_blobs_are_swept_rows_first_then_objects() {
    let app = TestApp::spawn().await;
    put_blob(&app, "/keep.bin", 1).await;
    put_blob(&app, "/drop.bin", 2).await;
    let before = blob_keys(&app).await;
    app.root().delete_file("/drop.bin").await;

    let tenant = app.tenant_uuid().await;
    assert_eq!(
        sweep_unreferenced_blobs(&app.state, tenant, Duration::ZERO)
            .await
            .unwrap(),
        1
    );
    let after = blob_keys(&app).await;
    assert_eq!(after.len(), 1);
    let dropped = before.iter().find(|k| !after.contains(k)).unwrap();
    assert!(!object_exists(&app, dropped).await);
    assert_eq!(app.root().get_file("/keep.bin").await.status(), 200);
}

#[tokio::test]
async fn blobs_inside_the_grace_period_are_kept() {
    let app = TestApp::spawn().await;
    put_blob(&app, "/drop.bin", 7).await;
    app.root().delete_file("/drop.bin").await;
    let tenant = app.tenant_uuid().await;
    let grace = Duration::from_secs(app.state.config.jobs.unreferenced_grace_secs);

    assert_eq!(
        sweep_unreferenced_blobs(&app.state, tenant, grace)
            .await
            .unwrap(),
        0
    );
    assert_eq!(count(&app, "SELECT count(*) FROM blobs").await, 1);
}

#[tokio::test]
async fn a_blob_being_reclaimed_by_a_writer_is_skipped() {
    let app = TestApp::spawn().await;
    put_blob(&app, "/f.bin", 3).await;
    let tenant = app.tenant_uuid().await;
    let (sha, key): (Vec<u8>, String) = {
        let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
        sqlx::query_as("SELECT sha256, object_key FROM blobs")
            .fetch_one(&mut *tx)
            .await
            .unwrap()
    };
    app.root().delete_file("/f.bin").await;

    let mut writer = app.state.db.tenant_tx(tenant).await.unwrap();
    claim_blob(
        &mut writer,
        tenant,
        &sha,
        &BlobKey::from_stored("unused".into()),
        BLOB_SIZE as i64,
    )
    .await
    .unwrap();
    assert_eq!(
        sweep_unreferenced_blobs(&app.state, tenant, Duration::ZERO)
            .await
            .unwrap(),
        0,
        "locked row skipped"
    );
    writer.commit().await.unwrap();
    assert!(object_exists(&app, &key).await);
    assert_eq!(count(&app, "SELECT count(*) FROM blobs").await, 1);
}

#[tokio::test]
async fn orphan_objects_without_rows_are_deleted() {
    let app = TestApp::spawn().await;
    put_blob(&app, "/kept.bin", 4).await;
    let tenant = app.tenant_uuid().await;
    let orphan = BlobKey::for_new_blob(&app.state.config.blobs.prefix, tenant);
    let mut upload = app.state.blobs.start_upload(&orphan).await.unwrap();
    upload.write(Bytes::from_static(b"orphan")).await.unwrap();
    upload.finish().await.unwrap();

    assert_eq!(
        sweep_orphan_objects(&app.state, tenant, Duration::ZERO)
            .await
            .unwrap(),
        1
    );
    assert!(app.state.blobs.head(&orphan).await.unwrap().is_none());
    assert_eq!(app.root().get_file("/kept.bin").await.status(), 200);
}

#[tokio::test]
async fn retention_keeps_the_last_n_snapshots() {
    let app = TestApp::spawn().await;
    enable_snapshots(&app, "/kept").await;
    let settings = TenantSettings {
        inline_text_max_bytes: None,
        snapshot_retention_days: Some(0),
        snapshot_keep_last: Some(2),
    };
    app.root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&settings)
        .send()
        .await
        .unwrap();
    for i in 0..5 {
        app.root().put_text("/kept/a.md", &format!("v{i}")).await;
    }
    let changes_before = count(&app, "SELECT count(*) FROM changes").await;
    let tenant = app.tenant_uuid().await;

    assert_eq!(prune_snapshots(&app.state, tenant).await.unwrap(), 3);
    assert_eq!(count(&app, "SELECT count(*) FROM snapshots").await, 2);
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes").await,
        changes_before,
        "the change log is never pruned"
    );
}

#[tokio::test]
async fn retention_keeps_recent_snapshots_beyond_the_last_n() {
    let app = TestApp::spawn().await;
    enable_snapshots(&app, "/kept").await;
    let settings = TenantSettings {
        inline_text_max_bytes: None,
        snapshot_retention_days: Some(1),
        snapshot_keep_last: Some(1),
    };
    app.root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&settings)
        .send()
        .await
        .unwrap();
    for i in 0..3 {
        app.root().put_text("/kept/a.md", &format!("v{i}")).await;
    }
    let tenant = app.tenant_uuid().await;
    assert_eq!(prune_snapshots(&app.state, tenant).await.unwrap(), 0);

    app.owner_sql(
        "UPDATE snapshots SET created_at = now() - interval '2 days' WHERE tenant_id = $1",
    )
    .await;
    assert_eq!(prune_snapshots(&app.state, tenant).await.unwrap(), 2);
}

/// Restore's window: its first transaction touched the snapshot's blob, then retention
/// pruned the snapshot before `commit_write` ran. The sweep must keep the blob.
#[tokio::test]
async fn a_blob_touched_by_restore_survives_pruning_and_the_sweep() {
    let app = TestApp::spawn().await;
    enable_snapshots(&app, "/kept").await;
    put_blob(&app, "/kept/r.bin", 5).await;
    put_blob(&app, "/kept/r.bin", 6).await;
    let tenant = app.tenant_uuid().await;
    let (sha, key): (Vec<u8>, String) = {
        let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
        sqlx::query_as(
            "SELECT b.sha256, b.object_key FROM blobs b
             WHERE NOT EXISTS (SELECT 1 FROM nodes n
                               WHERE n.tenant_id = b.tenant_id AND n.blob_sha256 = b.sha256)",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap()
    };
    let age_blobs =
        "UPDATE blobs SET last_used_at = now() - interval '2 hours' WHERE tenant_id = $1";
    let grace = Duration::from_secs(app.state.config.jobs.unreferenced_grace_secs);

    app.owner_sql(age_blobs).await;
    let mut restoring = app.state.db.tenant_tx(tenant).await.unwrap();
    touch_snapshot_blob(&mut restoring, tenant, &sha)
        .await
        .unwrap();
    restoring.commit().await.unwrap();
    app.owner_sql("DELETE FROM snapshots WHERE tenant_id = $1")
        .await;
    assert_eq!(
        sweep_unreferenced_blobs(&app.state, tenant, grace)
            .await
            .unwrap(),
        0
    );
    assert!(object_exists(&app, &key).await);

    app.owner_sql(age_blobs).await;
    assert_eq!(
        sweep_unreferenced_blobs(&app.state, tenant, grace)
            .await
            .unwrap(),
        1,
        "control: an untouched blob is swept"
    );
    assert!(!object_exists(&app, &key).await);
}

#[tokio::test]
async fn only_one_instance_leads() {
    let app = TestApp::spawn().await;
    let leader = try_lead(&app.state.db)
        .await
        .unwrap()
        .expect("first caller leads");
    assert!(try_lead(&app.state.db).await.unwrap().is_none());
    release_lead(leader).await.unwrap();
    let again = try_lead(&app.state.db)
        .await
        .unwrap()
        .expect("lock released");
    release_lead(again).await.unwrap();
}
