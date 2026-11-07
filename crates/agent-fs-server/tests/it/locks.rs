use crate::common;

use std::cmp::Ordering;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use agent_fs_proto::error::ErrorCode;
use agent_fs_proto::path::FsPath;
use agent_fs_server::db::Db;
use agent_fs_server::store::locks::{lock_key, lock_paths};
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

const ORDERED_PATHS: usize = 300;
const BLOCKED_AT: usize = 150;
const WAIT_FOR_BLOCK: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(10);

/// The advisory locks `pid` holds (`true`) or waits for (`false`), by 64-bit key.
async fn advisory_locks_of(db: &Db, pid: i32) -> HashMap<i64, bool> {
    let rows: Vec<(i64, bool)> = sqlx::query_as(
        "SELECT (classid::bigint << 32) | objid::bigint, granted FROM pg_locks
         WHERE locktype = 'advisory' AND pid = $1",
    )
    .bind(pid)
    .fetch_all(db.pool())
    .await
    .unwrap();
    rows.into_iter().collect()
}

async fn key_of(db: &Db, tenant: Uuid, path: &str) -> i64 {
    sqlx::query_scalar("SELECT hashtextextended($1, 0)")
        .bind(lock_key(tenant, path))
        .fetch_one(db.pool())
        .await
        .unwrap()
}

/// All of a transaction's locks are taken by one statement, which must still take them in
/// the global path order: blocked on the lock at position `BLOCKED_AT`, it holds exactly
/// the locks before it and none after it.
#[tokio::test]
async fn one_statement_takes_the_locks_in_path_order() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    let tenant = Uuid::new_v4();
    let mut sorted: Vec<String> = (0..ORDERED_PATHS).map(|i| format!("/o/{i:04}")).collect();
    sorted.sort();
    let mut holder = tx(&db, tenant).await;
    assert_eq!(
        lock(&mut holder, tenant, &[&sorted[BLOCKED_AT]], &[]).await,
        Ok(())
    );

    let mut writer = db.tenant_tx(tenant).await.unwrap();
    let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    // Requested in reverse, half shared: the order comes from the paths, not the caller.
    let exclusive: Vec<FsPath> = sorted
        .iter()
        .step_by(2)
        .rev()
        .map(|s| FsPath::parse(s).unwrap())
        .collect();
    let shared: Vec<FsPath> = sorted
        .iter()
        .skip(1)
        .step_by(2)
        .rev()
        .map(|s| FsPath::parse(s).unwrap())
        .collect();
    let locking = tokio::spawn(async move {
        lock_paths(&mut writer, tenant, &exclusive, &shared)
            .await
            .unwrap();
        writer
    });

    let started = Instant::now();
    let held = loop {
        let held = advisory_locks_of(&db, writer_pid).await;
        if held.values().any(|granted| !granted) {
            break held;
        }
        assert!(
            started.elapsed() < WAIT_FOR_BLOCK,
            "the writer never blocked"
        );
        tokio::time::sleep(POLL).await;
    };
    for (position, path) in sorted.iter().enumerate() {
        let state = held.get(&key_of(&db, tenant, path).await).copied();
        let expected = match position.cmp(&BLOCKED_AT) {
            Ordering::Less => Some(true),
            Ordering::Equal => Some(false),
            Ordering::Greater => None,
        };
        assert_eq!(state, expected, "{path} at position {position}");
    }

    holder.rollback().await.unwrap();
    let writer = locking.await.unwrap();
    assert_eq!(
        advisory_locks_of(&db, writer_pid).await.len(),
        ORDERED_PATHS
    );
    writer.rollback().await.unwrap();
}
