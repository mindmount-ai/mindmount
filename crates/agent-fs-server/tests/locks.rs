mod common;

use agent_fs_proto::error::ErrorCode;
use agent_fs_proto::path::FsPath;
use agent_fs_server::db::Db;
use agent_fs_server::store::locks::lock_paths;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

/// Long enough for an uncontended lock, short enough to keep a blocked test quick. A lock
/// that waits past it fails with SQLSTATE 55P03.
const LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = '200ms'";

async fn tx(db: &Db, tenant: Uuid) -> Transaction<'static, Postgres> {
    let mut tx = db.tenant_tx(tenant).await.unwrap();
    sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await.unwrap();
    tx
}

async fn lock(
    tx: &mut Transaction<'static, Postgres>,
    tenant: Uuid,
    exclusive: &[&str],
    shared: &[&str],
) -> Result<(), ErrorCode> {
    let parse = |raw: &[&str]| -> Vec<FsPath> {
        raw.iter()
            .map(|path| FsPath::parse(path).unwrap())
            .collect()
    };
    lock_paths(tx, tenant, &parse(exclusive), &parse(shared))
        .await
        .map_err(|error| error.code)
}

#[tokio::test]
async fn shared_locks_coexist_and_an_exclusive_lock_waits_for_them() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    let tenant = Uuid::new_v4();
    let mut first = tx(&db, tenant).await;
    let mut second = tx(&db, tenant).await;
    let mut writer = tx(&db, tenant).await;

    assert_eq!(lock(&mut first, tenant, &[], &["/a"]).await, Ok(()));
    assert_eq!(lock(&mut second, tenant, &[], &["/a"]).await, Ok(()));
    assert_eq!(
        lock(&mut writer, tenant, &["/a"], &[]).await,
        Err(ErrorCode::Unavailable),
        "the exclusive lock waits for the shared holders until lock_timeout"
    );
}

#[tokio::test]
async fn a_path_in_both_lists_is_locked_exclusively() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    let tenant = Uuid::new_v4();
    let mut holder = tx(&db, tenant).await;
    let mut reader = tx(&db, tenant).await;

    assert_eq!(lock(&mut holder, tenant, &["/b"], &["/b"]).await, Ok(()));
    assert_eq!(
        lock(&mut reader, tenant, &[], &["/b"]).await,
        Err(ErrorCode::Unavailable),
        "a shared lock waits for the exclusive holder until lock_timeout"
    );
}

#[tokio::test]
async fn the_same_path_in_two_tenants_does_not_conflict() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    let (one, other) = (Uuid::new_v4(), Uuid::new_v4());
    let mut first = tx(&db, one).await;
    let mut second = tx(&db, other).await;

    assert_eq!(lock(&mut first, one, &["/c"], &[]).await, Ok(()));
    assert_eq!(lock(&mut second, other, &["/c"], &[]).await, Ok(()));
}
