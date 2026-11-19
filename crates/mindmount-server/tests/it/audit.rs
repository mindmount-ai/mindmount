use crate::common;

use common::TestApp;
use mindmount_proto::ids::{CarrierId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_server::auth::Caller;
use mindmount_server::ingest::content_hash_of;
use mindmount_server::store::audit::{ChangeOp, ChangeRecord, RequestContext, record_change};

#[tokio::test]
async fn records_changes() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let request = RequestContext::new(&Caller::root(), "claude-code");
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
            content_hash: Some(content_hash_of(b"abc")),
            size_bytes: Some(3),
        },
    )
    .await
    .unwrap();

    let (op, principal, actor, context): (String, String, String, Option<serde_json::Value>) =
        sqlx::query_as("SELECT op, principal, actor, context FROM changes WHERE id = $1")
            .bind(change_id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(
        (op.as_str(), principal.as_str(), actor.as_str()),
        ("create", "root", "claude-code")
    );
    assert_eq!(context, None);
}
