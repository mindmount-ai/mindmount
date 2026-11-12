use std::str::FromStr;

use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{PgPool, Postgres, Transaction};

use crate::error::{AppResult, DbContext};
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
    pub async fn connect(url: &str, max_connections: u32) -> Result<Self, sqlx::Error> {
        // PgBouncer refuses start-up parameters it does not know, and sqlx would send
        // `extra_float_digits=2`; `None` leaves it out.
        let options = PgConnectOptions::from_str(url)?.extra_float_digits(None);
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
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
        let mut tx = self.pool.begin().await?;
        scope_to_tenant(&mut tx, tenant).await?;
        Ok(tx)
    }

    /// A read-only tenant transaction on one snapshot. Reads take metadata (version, size,
    /// ETag) and content in separate queries; under READ COMMITTED a concurrent overwrite
    /// between them would pair an old ETag with new bytes.
    pub async fn tenant_read_tx(
        &self,
        tenant: TenantId,
    ) -> AppResult<Transaction<'static, Postgres>> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await
            .db("tenant_read_tx")?;
        scope_to_tenant(&mut tx, tenant).await?;
        Ok(tx)
    }
}

pub(crate) async fn scope_to_tenant(
    tx: &mut Transaction<'static, Postgres>,
    tenant: TenantId,
) -> AppResult<()> {
    sqlx::query("SELECT set_config('mindmount.tenant', $1, true)")
        .bind(tenant.to_string())
        .execute(&mut **tx)
        .await
        .db("scope_to_tenant")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
