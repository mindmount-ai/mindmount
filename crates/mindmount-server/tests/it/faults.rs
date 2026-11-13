//! A database error raised on purpose: a trigger that fails the first rows a statement
//! writes for one tenant, so a test sees how the server answers a failure it cannot cause
//! with requests alone.

use crate::common::TestApp;

/// SQLSTATE of a deadlock the database detected.
pub const DEADLOCK: &str = "40P01";

/// An `AFTER <event>` row trigger on `table` that raises an error with a chosen SQLSTATE on
/// its first `failures` firings for the app's tenant, then lets rows through. A sequence counts
/// the firings: it is not rolled back with the failed transaction.
pub struct Fault {
    name: String,
    table: &'static str,
}

impl Fault {
    /// Every test of the binary shares one database: the trigger, its function and its
    /// sequence are named after this test's tenant and fire for its rows only. The DDL takes
    /// the table lock first, so it never waits on a partition while holding another (a
    /// deadlock with the other tests' statements).
    pub async fn install(
        app: &TestApp,
        table: &'static str,
        event: &str,
        sqlstate: &str,
        failures: u32,
    ) -> Self {
        let tenant = app.tenant_id().await;
        let name = format!("fault_{}", tenant.to_string().replace('-', ""));
        let row = if event == "DELETE" { "OLD" } else { "NEW" };
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE;
             CREATE SEQUENCE {name};
             GRANT USAGE ON SEQUENCE {name} TO PUBLIC;
             CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN
                    IF nextval('{name}') <= {failures} THEN
                      RAISE EXCEPTION 'raised by test' USING ERRCODE = '{sqlstate}';
                    END IF;
                    RETURN NULL;
                  END $$;
             CREATE TRIGGER {name} AFTER {event} ON {table}
               FOR EACH ROW WHEN ({row}.tenant_id = '{tenant}') EXECUTE FUNCTION {name}();"
        )))
        .execute(app.owner_pool().await)
        .await
        .unwrap();
        Self { name, table }
    }

    /// How many times the trigger fired, failed or not.
    pub async fn fired(&self, app: &TestApp) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM {}",
            self.name
        )))
        .fetch_one(app.owner_pool().await)
        .await
        .unwrap()
    }

    pub async fn remove(self, app: &TestApp) {
        let Self { name, table } = self;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE;
             DROP TRIGGER {name} ON {table}; DROP FUNCTION {name}(); DROP SEQUENCE {name};"
        )))
        .execute(app.owner_pool().await)
        .await
        .unwrap();
    }
}
