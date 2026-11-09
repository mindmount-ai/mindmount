//! A tenant's stored settings: the overrides of the server-wide defaults.

use agent_fs_proto::api::TenantSettings;

use crate::app::AppState;
use crate::config::TenantDefaults;
use crate::db::Db;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;

use super::idempotency::to_json;

const MIN_KEEP_LAST: u32 = 1;

/// The ranges a tenant may set its settings in. A trait because `TenantSettings` is a wire
/// type of `agent-fs-proto`, which knows neither `TenantDefaults` nor `AppError`.
pub trait ValidateSettings {
    fn validate(&self, defaults: &TenantDefaults) -> AppResult<()>;
}

impl ValidateSettings for TenantSettings {
    fn validate(&self, defaults: &TenantDefaults) -> AppResult<()> {
        if self
            .inline_text_max_bytes
            .is_some_and(|bytes| bytes > defaults.max_inline_text_setting)
        {
            return Err(AppError::invalid_request(format!(
                "inline_text_max_bytes must be at most {}",
                defaults.max_inline_text_setting
            )));
        }
        if self
            .snapshot_keep_last
            .is_some_and(|keep| keep < MIN_KEEP_LAST)
        {
            return Err(AppError::invalid_request(format!(
                "snapshot_keep_last must be at least {MIN_KEEP_LAST}"
            )));
        }
        Ok(())
    }
}

pub async fn get(db: &Db, tenant: TenantId) -> AppResult<TenantSettings> {
    let value: serde_json::Value = sqlx::query_scalar("SELECT settings FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(db.pool())
        .await
        .db("get")?;
    serde_json::from_value(value)
        .map_err(|error| AppError::internal_from("decoding the stored settings", error))
}

/// Validates and stores `settings`, logs who changed them, then drops the cached copy so the next request sees them.
pub async fn put(
    state: &AppState,
    tenant: TenantId,
    actor: &str,
    settings: &TenantSettings,
) -> AppResult<()> {
    settings.validate(&state.config.limits.tenant_defaults)?;
    let stored = to_json(settings)?;
    sqlx::query("UPDATE tenants SET settings = $2 WHERE id = $1")
        .bind(tenant)
        .bind(stored)
        .execute(state.db.pool())
        .await
        .db("put")?;
    tracing::info!(%tenant, actor, settings = ?settings, "tenant settings changed");
    state.tenants.invalidate_settings(tenant);
    Ok(())
}
