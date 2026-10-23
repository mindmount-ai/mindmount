use agent_fs_proto::api::TenantSettings;
use axum::Json;
use axum::extract::State;

use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::tenancy::load_stored_settings;

const MIN_KEEP_LAST: u32 = 1;

pub async fn get_settings(
    State(state): State<AppState>,
    caller: Caller,
) -> AppResult<Json<TenantSettings>> {
    caller.require_admin()?;
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(load_stored_settings(&state.db, tenant).await?))
}

pub async fn put_settings(
    State(state): State<AppState>,
    caller: Caller,
    Json(settings): Json<TenantSettings>,
) -> AppResult<Json<TenantSettings>> {
    caller.require_admin()?;
    let limits = &state.config.limits;
    if settings
        .inline_text_max_bytes
        .is_some_and(|bytes| bytes > limits.max_inline_text_setting)
    {
        return Err(AppError::invalid_request(format!(
            "inline_text_max_bytes must be at most {}",
            limits.max_inline_text_setting
        )));
    }
    if settings
        .snapshot_keep_last
        .is_some_and(|keep| keep < MIN_KEEP_LAST)
    {
        return Err(AppError::invalid_request(
            "snapshot_keep_last must be at least 1",
        ));
    }
    let tenant = state.tenant_id(&caller).await?;
    let stored =
        serde_json::to_value(&settings).map_err(|error| AppError::internal(error.to_string()))?;
    sqlx::query("UPDATE tenants SET settings = $2 WHERE id = $1")
        .bind(tenant)
        .bind(stored)
        .execute(state.db.pool())
        .await?;
    state.tenants.invalidate_settings(tenant);
    Ok(Json(settings))
}
