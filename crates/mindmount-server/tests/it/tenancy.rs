use crate::common;

use mindmount_server::db::Db;
use mindmount_server::tenancy::TenantRegistry;
use uuid::Uuid;

async fn db() -> Db {
    Db::connect(&common::env().app_db_url, 8).await.unwrap()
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
