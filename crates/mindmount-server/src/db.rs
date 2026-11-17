use std::str::FromStr;

use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres, Transaction};

use crate::error::{AppResult, DbContext, is_connection_lost};
use crate::store::ids::TenantId;

pub static MIGRATOR: Migrator = sqlx::migrate!("../../migrations");

/// Row-level security is ENABLE, not FORCE: these roles skip it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoleIsolation {
    pub owns_tables: bool,
    pub superuser: bool,
    pub bypasses_rls: bool,
}

impl RoleIsolation {
    pub fn bypass_reasons(&self) -> Vec<&'static str> {
        [
            (self.owns_tables, "owns the tables"),
            (self.superuser, "is a superuser"),
            (self.bypasses_rls, "has BYPASSRLS"),
        ]
        .into_iter()
        .filter_map(|(applies, reason)| applies.then_some(reason))
        .collect()
    }
}

#[derive(Clone)]
pub struct Db {
    pool: PgPool,
}

impl Db {
    /// The pool does not ping a connection before handing it out (`test_before_acquire`): the
    /// ping is a round trip on every request. A connection that died while idle fails the
    /// opening statement instead, which `begin_tenant_tx` sends once more.
    pub async fn connect(url: &str, max_connections: u32) -> Result<Self, sqlx::Error> {
        // PgBouncer refuses start-up parameters it does not know, and sqlx would send
        // `extra_float_digits=2`; `None` leaves it out.
        let options = PgConnectOptions::from_str(url)?.extra_float_digits(None);
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .test_before_acquire(false)
            .connect_with(options)
            .await?;
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// How the connected role relates to row-level security on `nodes`.
    pub async fn role_isolation(&self) -> Result<RoleIsolation, sqlx::Error> {
        let (owns_tables, superuser, bypasses_rls) = sqlx::query_as(
            "SELECT pg_has_role(current_user, c.relowner, 'USAGE'), r.rolsuper, r.rolbypassrls
             FROM pg_class c, pg_roles r
             WHERE c.oid = 'nodes'::regclass AND r.rolname = current_user",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(RoleIsolation {
            owns_tables,
            superuser,
            bypasses_rls,
        })
    }

    /// A transaction scoped to one tenant: row-level security sees only that tenant's rows.
    pub async fn tenant_tx(&self, tenant: TenantId) -> AppResult<Transaction<'static, Postgres>> {
        self.tenant_tx_opened(tenant, Opening::Plain).await
    }

    /// `tenant_tx` opened as `opening` says.
    pub(crate) async fn tenant_tx_opened(
        &self,
        tenant: TenantId,
        opening: Opening,
    ) -> AppResult<Transaction<'static, Postgres>> {
        self.begin_tenant_tx(tenant_scope_sql(
            tenant,
            WRITE_BEGIN,
            opening.plan_setting(),
        ))
        .await
    }

    /// A read-only tenant transaction on one snapshot. Reads take metadata (version, size,
    /// ETag) and content in separate queries; under READ COMMITTED a concurrent overwrite
    /// between them would pair an old ETag with new bytes.
    pub async fn tenant_read_tx(
        &self,
        tenant: TenantId,
    ) -> AppResult<Transaction<'static, Postgres>> {
        self.begin_tenant_tx(tenant_scope_sql(tenant, READ_ONLY_BEGIN, ""))
            .await
    }

    /// Opens the transaction and scopes it in one round trip. A lost connection is retried
    /// once on another: nothing of the request has run yet, so the retry is safe, and sqlx
    /// closes the broken connection when it is released. A second loss is returned.
    async fn begin_tenant_tx(
        &self,
        opening_sql: AssertSqlSafe<String>,
    ) -> AppResult<Transaction<'static, Postgres>> {
        let opened = match self
            .pool
            .begin_with(AssertSqlSafe(opening_sql.0.clone()))
            .await
        {
            Err(error) if is_connection_lost(&error) => self.pool.begin_with(opening_sql).await,
            opened => opened,
        };
        opened.db("open tenant transaction")
    }
}

const WRITE_BEGIN: &str = "BEGIN";
const READ_ONLY_BEGIN: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY";

/// How a write transaction plans its prepared statements.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Opening {
    /// Postgres chooses between custom and generic plans, as by default.
    Plain,
    /// Generic plans from the first call (`SET LOCAL plan_cache_mode = force_generic_plan`,
    /// in the same opening statement). A batch's statements look rows up by key on
    /// `tenant_id`'s partition, which a generic plan prunes at run time, so planning them
    /// again for every call's values buys nothing and costs about 2 ms a batch. The setting
    /// reaches every statement the transaction runs, the foreign-key checks Postgres makes
    /// among them, so a transaction that deletes nodes must not use it: a generic plan of
    /// the carrier check reads the tenant's whole partition (`Batch::opening`). The setting
    /// ends with the transaction: other requests on the connection, the listings among them,
    /// keep their custom plans.
    GenericPlans,
}

impl Opening {
    fn plan_setting(self) -> &'static str {
        match self {
            Self::Plain => "",
            Self::GenericPlans => "; SET LOCAL plan_cache_mode = force_generic_plan",
        }
    }
}

/// The opening statement of a tenant transaction: `begin`, the tenant setting that
/// row-level security reads, transaction-local as `scope_to_tenant` sets it, and the plan
/// setting (`Opening::plan_setting`, empty or starting with `;`). The tenant is formatted
/// into the SQL text, which is safe only because the argument is a `TenantId`, never a
/// string: it prints as a hyphenated UUID, hex digits and dashes, never caller text.
fn tenant_scope_sql(tenant: TenantId, begin: &str, plan_setting: &str) -> AssertSqlSafe<String> {
    AssertSqlSafe(format!(
        "{begin}; SELECT set_config('mindmount.tenant', '{tenant}', true){plan_setting}"
    ))
}

/// Scopes a transaction that `Db` did not open (tenant creation starts one before the tenant
/// exists) to `tenant`. Transaction-local: it must run inside a transaction.
pub(crate) async fn scope_to_tenant(conn: &mut PgConnection, tenant: TenantId) -> AppResult<()> {
    sqlx::query("SELECT set_config('mindmount.tenant', $1, true)")
        .bind(tenant.to_string())
        .execute(&mut *conn)
        .await
        .db("scope_to_tenant")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tenant_scope_sql_is_one_statement_with_the_hyphenated_tenant() {
        let tenant = TenantId::new(uuid::Uuid::from_u128(
            0x0123_4567_89ab_cdef_0123_4567_89ab_cdef,
        ));
        let set_tenant =
            "SELECT set_config('mindmount.tenant', '01234567-89ab-cdef-0123-456789abcdef', true)";
        assert_eq!(
            tenant_scope_sql(tenant, READ_ONLY_BEGIN, "").0,
            format!("BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY; {set_tenant}")
        );
        assert_eq!(
            tenant_scope_sql(tenant, WRITE_BEGIN, Opening::Plain.plan_setting()).0,
            format!("BEGIN; {set_tenant}")
        );
        assert_eq!(
            tenant_scope_sql(tenant, WRITE_BEGIN, Opening::GenericPlans.plan_setting()).0,
            format!("BEGIN; {set_tenant}; SET LOCAL plan_cache_mode = force_generic_plan")
        );
    }

    #[test]
    fn a_plain_role_has_no_bypass_reasons() {
        let isolation = RoleIsolation {
            owns_tables: false,
            superuser: false,
            bypasses_rls: false,
        };
        assert!(isolation.bypass_reasons().is_empty());
    }

    #[test]
    fn every_bypass_is_named() {
        let isolation = RoleIsolation {
            owns_tables: true,
            superuser: true,
            bypasses_rls: true,
        };
        assert_eq!(
            isolation.bypass_reasons(),
            ["owns the tables", "is a superuser", "has BYPASSRLS"]
        );
    }
}
