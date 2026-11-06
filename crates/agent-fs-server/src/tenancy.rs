use std::collections::HashMap;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use agent_fs_proto::api::{ReadableIdsResponse, TenantSettings};
use uuid::Uuid;

use crate::auth::Caller;
use crate::config::TenantDefaults;
use crate::db::{Db, scope_to_tenant};
use crate::error::{AppError, AppResult};
use crate::store::access::readable_carrier_ids;
use crate::store::acl::readable_carriers_within_paths;
use crate::store::settings;

pub const SYSTEM_ACTOR: &str = "system";
const SETTINGS_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveSettings {
    pub inline_text_max_bytes: usize,
    pub snapshot_retention_days: u32,
    pub snapshot_keep_last: u32,
}

impl EffectiveSettings {
    pub fn from_stored(stored: &TenantSettings, defaults: &TenantDefaults) -> Self {
        Self {
            inline_text_max_bytes: stored
                .inline_text_max_bytes
                .unwrap_or(defaults.inline_text_max_bytes),
            snapshot_retention_days: stored
                .snapshot_retention_days
                .unwrap_or(defaults.snapshot_retention_days),
            snapshot_keep_last: stored
                .snapshot_keep_last
                .unwrap_or(defaults.snapshot_keep_last),
        }
    }
}

/// The carriers `caller` can read, narrowed to the token's `paths` when it has them.
pub async fn readable_ids(
    db: &Db,
    tenant: Uuid,
    caller: &Caller,
) -> AppResult<ReadableIdsResponse> {
    let mut tx = db.tenant_read_tx(tenant).await?;
    let readable = readable_carrier_ids(&mut tx, tenant, caller).await?;
    let response = match (&caller.paths, readable) {
        (None, None) => ReadableIdsResponse {
            all: true,
            ids: Vec::new(),
            paths: None,
        },
        (None, Some(ids)) => ReadableIdsResponse {
            all: false,
            ids,
            paths: None,
        },
        (Some(allowed), readable) => ReadableIdsResponse {
            all: false,
            ids: readable_carriers_within_paths(&mut tx, tenant, readable.as_deref(), allowed)
                .await?,
            paths: Some(allowed.clone()),
        },
    };
    tx.commit().await?;
    Ok(response)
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
        defaults: &TenantDefaults,
    ) -> AppResult<EffectiveSettings> {
        if let Some((settings, loaded)) = self.settings.read().expect("settings cache").get(&tenant)
            && loaded.elapsed() < SETTINGS_TTL
        {
            return Ok(*settings);
        }
        let stored = settings::get(db, tenant).await?;
        let effective = EffectiveSettings::from_stored(&stored, defaults);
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
