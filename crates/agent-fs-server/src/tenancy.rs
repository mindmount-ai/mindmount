use std::collections::HashMap;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use agent_fs_proto::api::TenantSettings;
use uuid::Uuid;

use crate::config::Limits;
use crate::db::{Db, scope_to_tenant};
use crate::error::{AppError, AppResult};

pub const SYSTEM_ACTOR: &str = "system";
const SETTINGS_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveSettings {
    pub inline_text_max_bytes: usize,
    pub snapshot_retention_days: u32,
    pub snapshot_keep_last: u32,
}

impl EffectiveSettings {
    pub fn from_stored(stored: &TenantSettings, limits: &Limits) -> Self {
        Self {
            inline_text_max_bytes: stored
                .inline_text_max_bytes
                .unwrap_or(limits.inline_text_max_bytes),
            snapshot_retention_days: stored
                .snapshot_retention_days
                .unwrap_or(limits.snapshot_retention_days),
            snapshot_keep_last: stored
                .snapshot_keep_last
                .unwrap_or(limits.snapshot_keep_last),
        }
    }
}

pub async fn load_stored_settings(db: &Db, tenant: Uuid) -> AppResult<TenantSettings> {
    let value: serde_json::Value = sqlx::query_scalar("SELECT settings FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(db.pool())
        .await?;
    serde_json::from_value(value)
        .map_err(|error| AppError::internal(format!("bad stored settings: {error}")))
}

/// Maps the token's opaque tenant string to its UUID, creating the tenant on first use.
#[derive(Default)]
pub struct TenantRegistry {
    cache: RwLock<HashMap<String, Uuid>>,
    settings: RwLock<HashMap<Uuid, (EffectiveSettings, Instant)>>,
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

    pub async fn settings(
        &self,
        db: &Db,
        tenant: Uuid,
        limits: &Limits,
    ) -> AppResult<EffectiveSettings> {
        if let Some((settings, loaded)) = self.settings.read().expect("settings cache").get(&tenant)
            && loaded.elapsed() < SETTINGS_TTL
        {
            return Ok(*settings);
        }
        let stored = load_stored_settings(db, tenant).await?;
        let effective = EffectiveSettings::from_stored(&stored, limits);
        self.settings
            .write()
            .expect("settings cache")
            .insert(tenant, (effective, Instant::now()));
        Ok(effective)
    }

    pub fn invalidate_settings(&self, tenant: Uuid) {
        self.settings
            .write()
            .expect("settings cache")
            .remove(&tenant);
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
