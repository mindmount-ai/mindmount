use crate::common;

use common::TestApp;
use mindmount_proto::ids::{CarrierId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_server::auth::Caller;
use mindmount_server::blobs::BlobKey;
use mindmount_server::store::audit::{
    ChangeOp, ChangeRecord, RequestContext, SnapshotRecord, record_change, record_snapshot,
};
use mindmount_server::store::blob_rows::claim_blob;
use mindmount_server::store::ids::Sha256;

#[tokio::test]
async fn records_changes_and_snapshots() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let request = RequestContext::new(&Caller::root(), Some(serde_json::json!({"k": "v"})));
    let path = FsPath::parse("/a.md").unwrap();
    let node = NodeId::new_v4();
    let carrier_id = CarrierId::new_v4();
    let change_id = record_change(
        &mut tx,
        tenant,
        &request,
        &ChangeRecord {
            node_id: node,
            op: ChangeOp::Create,
            path: &path,
            old_path: None,
            carrier_id,
            old_carrier_id: None,
            content_sha256: Some(Sha256::of(b"abc")),
            size_bytes: Some(3),
        },
    )
    .await
    .unwrap();
    record_snapshot(
        &mut tx,
        tenant,
        &SnapshotRecord {
            change_id,
            node_id: node,
            carrier_id,
            content: Some(b"abc"),
            content_is_text: Some(true),
            blob_sha256: None,
            content_sha256: Sha256::of(b"abc"),
            size_bytes: 3,
        },
    )
    .await
    .unwrap();

    let (op, actor, context): (String, String, serde_json::Value) =
        sqlx::query_as("SELECT op, actor, context FROM changes WHERE id = $1")
            .bind(change_id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!((op.as_str(), actor.as_str()), ("create", "root"));
    assert_eq!(context["k"], "v");
    let snapshots: i64 = sqlx::query_scalar("SELECT count(*) FROM snapshots WHERE change_id = $1")
        .bind(change_id)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(snapshots, 1);
}

#[tokio::test]
async fn claiming_an_existing_hash_returns_the_existing_key() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    let sha = Sha256::from_bytes([7; 32]);
    let first = BlobKey::for_new_blob("p", tenant);
    let second = BlobKey::for_new_blob("p", tenant);

    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    assert_eq!(
        claim_blob(&mut tx, tenant, &sha, &first, 10).await.unwrap(),
        first
    );
    tx.commit().await.unwrap();

    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    assert_eq!(
        claim_blob(&mut tx, tenant, &sha, &second, 10)
            .await
            .unwrap(),
        first
    );
    tx.commit().await.unwrap();
}
