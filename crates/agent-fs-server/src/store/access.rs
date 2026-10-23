use agent_fs_proto::path::FsPath;
use sqlx::PgConnection;
use uuid::Uuid;

use super::resolver::Resolved;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Perm {
    pub read: bool,
    pub write: bool,
}

pub const OUTSIDE_PATHS: &str = "path is outside the token's allowed paths";

/// Entries that apply to the caller: their user, any of their groups, or the whole tenant.
fn principal_match(user_param: usize, groups_param: usize) -> String {
    format!(
        "((principal_type = 'user' AND principal_id = ${user_param}) \
         OR (principal_type = 'group' AND principal_id = ANY(${groups_param})) \
         OR (principal_type = 'tenant' AND principal_id = '*'))"
    )
}

/// ACL entries on one carrier, combined across matching principals, capped by token scopes.
pub async fn carrier_perm(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    carrier: Uuid,
) -> AppResult<Perm> {
    if caller.bypasses_acl() {
        return Ok(Perm {
            read: true,
            write: true,
        });
    }
    let (read, write): (bool, bool) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT coalesce(bool_or(can_read), false), coalesce(bool_or(can_write), false)
         FROM acl_entries WHERE tenant_id = $1 AND acl_node_id = $2 AND {}",
        principal_match(3, 4)
    )))
    .bind(tenant)
    .bind(carrier)
    .bind(&caller.principal)
    .bind(&caller.groups)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Perm {
        read: read && caller.scopes.read,
        write: write && caller.scopes.write,
    })
}

/// Every path must sit inside some allowed prefix. An empty restriction allows nothing.
pub fn paths_allow(caller: &Caller, paths: &[&FsPath]) -> bool {
    let Some(allowed) = &caller.paths else {
        return true;
    };
    paths.iter().all(|path| {
        allowed
            .iter()
            .any(|prefix| path.is_same_or_descendant_of(prefix))
    })
}

/// Whether the route to a path may be used at all: the token's `paths` cover the requested
/// and the physical path, and every link on the way is readable. Run it before any
/// "something below is readable" fallback, so that the fallback never makes a hidden link
/// usable. Errors name the requested path, never the physical one.
///
/// The order matters: a hidden link whose target lies outside `paths` must answer
/// `not_found`, so the physical path is only checked once the links are known readable.
pub async fn check_route(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
) -> AppResult<()> {
    if !paths_allow(caller, &[&resolved.requested]) {
        return Err(AppError::forbidden(OUTSIDE_PATHS));
    }
    check_traversed_links(conn, tenant, caller, resolved).await?;
    if !paths_allow(caller, &[&resolved.physical]) {
        return Err(AppError::forbidden(OUTSIDE_PATHS));
    }
    Ok(())
}

pub async fn check(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
    need: Need,
) -> AppResult<Perm> {
    check_route(conn, tenant, caller, resolved).await?;
    let perm = carrier_perm(conn, tenant, caller, resolved.carrier_id).await?;
    if !perm.read {
        return Err(AppError::not_found(&resolved.requested));
    }
    if need == Need::Write && !perm.write {
        return Err(AppError::forbidden("no write access"));
    }
    Ok(perm)
}

/// A path reached through a link the caller cannot read does not exist for them, even when
/// the target's content is readable on its own path.
pub async fn check_traversed_links(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
) -> AppResult<()> {
    for link in &resolved.traversed_links {
        if !carrier_perm(conn, tenant, caller, link.link_carrier)
            .await?
            .read
        {
            return Err(AppError::not_found(&resolved.requested));
        }
    }
    Ok(())
}

/// Carriers the caller may read, for `acl_node_id = ANY(..)` filters. `None` means no filter.
pub async fn readable_carrier_ids(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
) -> AppResult<Option<Vec<Uuid>>> {
    if caller.bypasses_acl() {
        return Ok(None);
    }
    if !caller.scopes.read {
        return Ok(Some(Vec::new()));
    }
    let ids: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT DISTINCT acl_node_id FROM acl_entries WHERE tenant_id = $1 AND can_read AND {}",
        principal_match(2, 3)
    )))
    .bind(tenant)
    .bind(&caller.principal)
    .bind(&caller.groups)
    .fetch_all(&mut *conn)
    .await?;
    Ok(Some(ids))
}
