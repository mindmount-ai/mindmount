use crate::common;

use mindmount_server::db::Db;
use mindmount_server::tenancy::TenantRegistry;
use uuid::Uuid;

async fn db() -> Db {
    Db::connect(&common::env().app_db_url, 8).await.unwrap()
}

#[tokio::test]
async fn first_use_creates_tenant_with_root_anchor_and_default_acl() {
    let db = db().await;
    let registry = TenantRegistry::new();
    let external = format!("t-{}", Uuid::new_v4());
    let tenant = registry.resolve(&db, &external).await.unwrap();

    let mut tx = db.tenant_tx(tenant).await.unwrap();
    let (root_id, acl_node_id, kind): (Uuid, Uuid, String) =
        sqlx::query_as("SELECT id, acl_node_id, kind FROM nodes WHERE path = '/'")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(root_id, acl_node_id);
    assert_eq!(kind, "dir");
    let entry: (String, String, bool, bool) = sqlx::query_as(
        "SELECT principal_type, principal_id, can_read, can_write FROM acl_entries WHERE acl_node_id = $1",
    )
    .bind(root_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(entry, ("tenant".into(), "*".into(), true, true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resolve_is_stable_and_safe_under_concurrency() {
    let db = db().await;
    let external = format!("t-{}", Uuid::new_v4());
    let registries: Vec<TenantRegistry> = (0..8).map(|_| TenantRegistry::new()).collect();
    let ids = futures::future::join_all(registries.iter().map(|r| r.resolve(&db, &external))).await;
    let first = *ids[0].as_ref().unwrap();
    assert!(ids.iter().all(|id| *id.as_ref().unwrap() == first));

    let mut tx = db.tenant_tx(first).await.unwrap();
    let roots: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes WHERE path = '/'")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(roots, 1);
}
