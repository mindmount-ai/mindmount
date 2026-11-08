use crate::common;

use agent_fs_proto::ids::{CarrierId, NodeId};
use agent_fs_proto::path::FsPath;
use agent_fs_server::auth::Caller;
use agent_fs_server::blobs::BlobKey;
use agent_fs_server::store::audit::{
    ChangeOp, ChangeRecord, RequestContext, SnapshotRecord, record_change, record_snapshot,
};
use agent_fs_server::store::blob_rows::claim_blob;
use agent_fs_server::store::ids::Sha256;
use common::TestApp;

#[tokio::test]
async fn records_changes_and_snapshots() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let request = RequestContext::new(&Caller::root(), Some(serde_json::json!({"k": "v"})));
    let path = FsPath::parse("/a.md").unwrap();
    let node = NodeId::new_v4();
    let carrier = CarrierId::new_v4();
    let change_id = record_change(
        &mut tx,
        tenant,
        &request,
        &ChangeRecord {
            node_id: node,
            op: ChangeOp::Create,
            path: &path,
            old_path: None,
            acl_node_id: carrier,
            old_acl_node_id: None,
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
            acl_node_id: carrier,
            content: Some("abc"),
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
