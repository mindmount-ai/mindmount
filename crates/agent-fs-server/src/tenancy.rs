use std::collections::HashMap;
use std::sync::RwLock;

use uuid::Uuid;

use crate::db::{Db, scope_to_tenant};
use crate::error::{AppError, AppResult};

pub const SYSTEM_ACTOR: &str = "system";

/// Maps the token's opaque tenant string to its UUID, creating the tenant on first use.
#[derive(Default)]
pub struct TenantRegistry {
    cache: RwLock<HashMap<String, Uuid>>,
}

impl TenantRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn resolve(&self, db: &Db, external_id: &str) -> AppResult<Uuid> {
        if let Some(id) = self.cache.read().expect("tenant cache").get(external_id) {
            return Ok(*id);
        }
        let id = match find(db, external_id).await? {
            Some(id) => id,
            None => create(db, external_id).await?,
        };
        self.cache
            .write()
            .expect("tenant cache")
            .insert(external_id.to_owned(), id);
        Ok(id)
    }
}

async fn find(db: &Db, external_id: &str) -> AppResult<Option<Uuid>> {
    Ok(
        sqlx::query_scalar("SELECT id FROM tenants WHERE external_id = $1")
            .bind(external_id)
            .fetch_optional(db.pool())
            .await?,
    )
}

/// Inserts the tenant, its root anchor, and `tenant:* read+write` in one transaction.
/// A concurrent creator waits on the unique index, inserts nothing, and reads the winner.
async fn create(db: &Db, external_id: &str) -> AppResult<Uuid> {
    let mut tx = db.pool().begin().await?;
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO tenants (id, external_id) VALUES ($1, $2)
         ON CONFLICT (external_id) DO NOTHING RETURNING id",
    )
    .bind(Uuid::new_v4())
    .bind(external_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(tenant) = inserted else {
        tx.rollback().await?;
        return find(db, external_id)
            .await?
            .ok_or_else(|| AppError::internal("tenant vanished"));
    };

    scope_to_tenant(&mut tx, tenant).await?;
    let root = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO nodes (tenant_id, id, path, kind, acl_node_id, created_by, modified_by)
         VALUES ($1, $2, '/', 'dir', $2, $3, $3)",
    )
    .bind(tenant)
    .bind(root)
    .bind(SYSTEM_ACTOR)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO acl_entries (tenant_id, acl_node_id, principal_type, principal_id, can_read, can_write, granted_by)
         VALUES ($1, $2, 'tenant', '*', true, true, $3)",
    )
    .bind(tenant)
    .bind(root)
    .bind(SYSTEM_ACTOR)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(tenant)
}
