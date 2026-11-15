//! A tenant's stored settings: the overrides of the server-wide defaults.

use mindmount_proto::api::TenantSettings;
use mindmount_proto::ids::ETag;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;

use crate::app::AppState;
use crate::config::TenantDefaults;
use crate::db::Db;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::tenancy::EffectiveSettings;

use super::idempotency::to_json;

const MIN_KEEP_LAST: u32 = 1;
/// Bytes of the SHA-256 a settings tag keeps: enough to tell one admin's change from another's.
const ETAG_DIGEST_BYTES: usize = 8;

/// The ranges a tenant may set its settings in. A trait because `TenantSettings` is a wire
/// type of `mindmount-proto`, which knows neither `TenantDefaults` nor `AppError`.
pub trait ValidateSettings {
    fn validate(&self, defaults: &TenantDefaults) -> AppResult<()>;
}

impl ValidateSettings for TenantSettings {
    fn validate(&self, defaults: &TenantDefaults) -> AppResult<()> {
        if self
            .inline_max_bytes
            .is_some_and(|bytes| bytes > defaults.max_inline_setting)
        {
            return Err(AppError::invalid_request(format!(
                "inline_max_bytes must be at most {}",
                defaults.max_inline_setting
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

/// The settings' entity tag: a hash of the decoded settings, not of the stored JSON, so the
/// key order Postgres keeps does not change it. No version column is needed for a document
/// this small.
pub fn settings_etag(settings: &TenantSettings) -> ETag {
    let encoded = serde_json::to_vec(settings).expect("settings of plain fields encode as JSON");
    let digest = Sha256::digest(encoded);
    ETag::from(format!(
        "\"settings-{}\"",
        hex::encode(&digest[..ETAG_DIGEST_BYTES])
    ))
}

pub async fn get(db: &Db, tenant: TenantId) -> AppResult<TenantSettings> {
    Ok(get_stored(db, tenant).await?.0)
}

/// The tenant's settings with the operator defaults filled in, read on the caller's
/// connection so a request sees the change another instance committed before it began.
pub async fn effective(
    conn: &mut PgConnection,
    tenant: TenantId,
    defaults: &TenantDefaults,
) -> AppResult<EffectiveSettings> {
    let value: serde_json::Value = sqlx::query_scalar("SELECT settings FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(conn)
        .await
        .db("effective")?;
    effective_from_stored(value, defaults)
}

/// The effective settings from the stored JSON, for a caller that read it with other work
/// in one statement (`lock_paths_reading_settings`).
pub fn effective_from_stored(
    value: serde_json::Value,
    defaults: &TenantDefaults,
) -> AppResult<EffectiveSettings> {
    let stored: TenantSettings = serde_json::from_value(value)
        .map_err(|error| AppError::internal_from("decoding the stored settings", error))?;
    Ok(EffectiveSettings::from_stored(&stored, defaults))
}

/// The settings and the JSON they were decoded from, which a compare-and-swap `put` takes.
pub async fn get_stored(
    db: &Db,
    tenant: TenantId,
) -> AppResult<(TenantSettings, serde_json::Value)> {
    let value: serde_json::Value = sqlx::query_scalar("SELECT settings FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(db.pool())
        .await
        .db("get")?;
    let settings = serde_json::from_value(value.clone())
        .map_err(|error| AppError::internal_from("decoding the stored settings", error))?;
    Ok((settings, value))
}

/// Validates and stores `settings`, and logs who changed them. Nothing is cached, so the next
/// request on any instance reads them.
/// With `swap_from`, the row is updated only while it still holds that JSON, in the same
/// statement, so another admin's change between the caller's read and this write is never
/// overwritten: `412 version_conflict` instead.
pub async fn put(
    state: &AppState,
    tenant: TenantId,
    actor: &str,
    settings: &TenantSettings,
    swap_from: Option<&serde_json::Value>,
) -> AppResult<()> {
    settings.validate(&state.config.limits.tenant_defaults)?;
    let stored = to_json(settings)?;
    let updated = sqlx::query(
        "UPDATE tenants SET settings = $2 WHERE id = $1 AND ($3::jsonb IS NULL OR settings = $3)",
    )
    .bind(tenant)
    .bind(stored)
    .bind(swap_from)
    .execute(state.db.pool())
    .await
    .db("put")?
    .rows_affected();
    if updated == 0 && swap_from.is_some() {
        return Err(AppError::settings_changed_since_read());
    }
    tracing::info!(%tenant, actor, settings = ?settings, "tenant settings changed");
    Ok(())
}
