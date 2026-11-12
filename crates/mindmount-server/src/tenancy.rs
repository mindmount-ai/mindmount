use std::collections::HashMap;
use std::sync::RwLock;

use mindmount_proto::api::TenantSettings;
use mindmount_proto::ids::NodeId;

use crate::config::TenantDefaults;
use crate::db::{Db, scope_to_tenant};
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;

pub const SYSTEM_ACTOR: &str = "system";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveSettings {
    pub inline_max_bytes: usize,
    pub snapshot_retention_days: u32,
    pub snapshot_keep_last: u32,
}

impl EffectiveSettings {
    pub fn from_stored(stored: &TenantSettings, defaults: &TenantDefaults) -> Self {
        Self {
            inline_max_bytes: stored.inline_max_bytes.unwrap_or(defaults.inline_max_bytes),
            snapshot_retention_days: stored
                .snapshot_retention_days
                .unwrap_or(defaults.snapshot_retention_days),
            snapshot_keep_last: stored
                .snapshot_keep_last
                .unwrap_or(defaults.snapshot_keep_last),
        }
    }
}

/// Maps the token's opaque tenant string to its UUID, creating the tenant on first use.
#[derive(Default)]
pub struct TenantRegistry {
    cache: RwLock<HashMap<String, TenantId>>,
}

impl TenantRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn resolve(&self, db: &Db, external_id: &str) -> AppResult<TenantId> {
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

async fn find(db: &Db, external_id: &str) -> AppResult<Option<TenantId>> {
    sqlx::query_scalar("SELECT id FROM tenants WHERE external_id = $1")
        .bind(external_id)
        .fetch_optional(db.pool())
        .await
        .db("find")
}

/// Inserts the tenant, its root anchor, and `tenant:* read+write` in one transaction.
/// A concurrent creator waits on the unique index, inserts nothing, and reads the winner.
async fn create(db: &Db, external_id: &str) -> AppResult<TenantId> {
    let mut tx = db.pool().begin().await?;
    let inserted: Option<TenantId> = sqlx::query_scalar(
        "INSERT INTO tenants (id, external_id) VALUES ($1, $2)
         ON CONFLICT (external_id) DO NOTHING RETURNING id",
    )
    .bind(TenantId::new_v4())
    .bind(external_id)
    .fetch_optional(&mut *tx)
    .await
    .db("create")?;
    let Some(tenant) = inserted else {
        tx.rollback().await?;
        return find(db, external_id)
            .await?
            .ok_or_else(|| AppError::internal("tenant vanished"));
    };

    scope_to_tenant(&mut tx, tenant).await?;
    let root = NodeId::new_v4();
    sqlx::query(
        "INSERT INTO nodes (tenant_id, id, path, kind, acl_node_id, created_by, modified_by)
         VALUES ($1, $2, '/', 'dir', $2, $3, $3)",
    )
    .bind(tenant)
    .bind(root)
    .bind(SYSTEM_ACTOR)
    .execute(&mut *tx)
    .await
    .db("create")?;
    sqlx::query(
        "INSERT INTO acl_entries (tenant_id, acl_node_id, principal_type, principal_id, can_read, can_write, granted_by)
         VALUES ($1, $2, 'tenant', '*', true, true, $3)",
    )
    .bind(tenant)
    .bind(root)
    .bind(SYSTEM_ACTOR)
    .execute(&mut *tx)
    .await.db("create")?;
    tx.commit().await?;
    Ok(tenant)
}
