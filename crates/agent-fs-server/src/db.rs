use sqlx::migrate::Migrator;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::error::AppResult;

pub static MIGRATOR: Migrator = sqlx::migrate!("../../migrations");

#[derive(Clone)]
pub struct Db {
    pool: PgPool,
}

impl Db {
    pub async fn connect(url: &str, max_connections: u32) -> Result<Self, sqlx::Error> {
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .connect(url)
            .await?;
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// A transaction scoped to one tenant: row-level security sees only that tenant's rows.
    pub async fn tenant_tx(&self, tenant: Uuid) -> AppResult<Transaction<'static, Postgres>> {
        let mut tx = self.pool.begin().await?;
        scope_to_tenant(&mut tx, tenant).await?;
        Ok(tx)
    }

    /// A read-only tenant transaction on one snapshot. Reads take metadata (version, size,
    /// ETag) and content in separate queries; under READ COMMITTED a concurrent overwrite
    /// between them would pair an old ETag with new bytes.
    pub async fn tenant_read_tx(&self, tenant: Uuid) -> AppResult<Transaction<'static, Postgres>> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        scope_to_tenant(&mut tx, tenant).await?;
        Ok(tx)
    }
}

pub(crate) async fn scope_to_tenant(
    tx: &mut Transaction<'static, Postgres>,
    tenant: Uuid,
) -> AppResult<()> {
    sqlx::query("SELECT set_config('agent_fs.tenant', $1, true)")
        .bind(tenant.to_string())
        .execute(&mut **tx)
        .await?;
    Ok(())
}
