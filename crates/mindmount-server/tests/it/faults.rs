//! A database error raised on purpose: the test database's fault triggers (installed once by
//! the testkit, before any test runs) fail the first rows a statement writes for one tenant,
//! so a test sees how the server answers a failure it cannot cause with requests alone.
//! Arming and disarming a fault writes one row of `test_faults`; no test runs DDL.

use mindmount_testkit::FAULT_SLOTS;

use crate::common::TestApp;

/// SQLSTATE of a deadlock the database detected.
pub const DEADLOCK: &str = "40P01";

/// A fault armed for the app's tenant: `sqlstate` raised on the first `failures` rows of
/// `table` (`nodes` or `versions`) written by `op` (`INSERT`, `UPDATE` or `DELETE`), then
/// rows go through. Tenant-scoped, so tests running at the same time do not see it.
pub struct Fault {
    slot: i32,
}

impl Fault {
    pub async fn install(
        app: &TestApp,
        table: &'static str,
        op: &str,
        sqlstate: &str,
        failures: u32,
    ) -> Self {
        let tenant = app.tenant_id().await;
        let mut tx = app.owner_pool().await.begin().await.unwrap();
        let slot: i32 = sqlx::query_scalar(
            "INSERT INTO test_faults (tenant_id, table_name, op, sqlstate, failures, slot)
             VALUES ($1, $2, $3, $4, $5, (nextval('test_fault_slots') % $6)::int)
             RETURNING slot",
        )
        .bind(tenant)
        .bind(table)
        .bind(op)
        .bind(sqlstate)
        .bind(i64::from(failures))
        .bind(i64::from(FAULT_SLOTS))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        // The slot's count starts at zero before the row arms it.
        sqlx::query("SELECT setval(format('test_fault_firings_%s', $1)::regclass, 1, false)")
            .bind(slot)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        Self { slot }
    }

    /// How many times the fault fired, failed or not.
    pub async fn fired(&self, app: &TestApp) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM test_fault_firings_{}",
            self.slot
        )))
        .fetch_one(app.owner_pool().await)
        .await
        .unwrap()
    }

    pub async fn remove(self, app: &TestApp) {
        sqlx::query("DELETE FROM test_faults WHERE slot = $1")
            .bind(self.slot)
            .execute(app.owner_pool().await)
            .await
            .unwrap();
    }
}
