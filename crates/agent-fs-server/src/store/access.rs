use std::collections::HashMap;
use std::sync::Arc;

use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::NodeKind;
use sqlx::PgConnection;
use uuid::Uuid;

use super::listing::has_readable_descendant;
use super::node::NodeRow;
use super::resolver::Resolved;
use crate::auth::Caller;
use crate::error::{AppError, AppResult, Obstruction};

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

/// The token's `paths` must cover the requested path. Handlers check this before resolving,
/// so that nothing stored on the way (a file, a link) can change the answer.
pub fn check_requested_path(caller: &Caller, requested: &FsPath) -> AppResult<()> {
    if !paths_allow(caller, &[requested]) {
        return Err(AppError::forbidden(OUTSIDE_PATHS));
    }
    Ok(())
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
    check_route_cached(conn, tenant, caller, resolved, &mut PermCache::default()).await
}

/// `check_route`, then read (and for `Need::Write`, write) access on the node's carrier.
pub async fn check(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
    need: Need,
) -> AppResult<Perm> {
    check_cached(
        conn,
        tenant,
        caller,
        resolved,
        need,
        &mut PermCache::default(),
    )
    .await
}

/// What one request already looked up about the caller's access, so that each carrier's
/// permission and the readable-carrier set are queried at most once.
#[derive(Debug, Default)]
pub struct PermCache {
    perms: HashMap<Uuid, Perm>,
    /// `readable_carrier_ids`, once looked up.
    readable: Option<Option<Arc<[Uuid]>>>,
}

impl PermCache {
    pub async fn perm(
        &mut self,
        conn: &mut PgConnection,
        tenant: Uuid,
        caller: &Caller,
        carrier: Uuid,
    ) -> AppResult<Perm> {
        if let Some(perm) = self.perms.get(&carrier) {
            return Ok(*perm);
        }
        let perm = carrier_perm(conn, tenant, caller, carrier).await?;
        self.perms.insert(carrier, perm);
        Ok(perm)
    }

    /// The carriers the caller may read (`None`: no filter), looked up once.
    pub async fn readable(
        &mut self,
        conn: &mut PgConnection,
        tenant: Uuid,
        caller: &Caller,
    ) -> AppResult<Option<Arc<[Uuid]>>> {
        if let Some(readable) = &self.readable {
            return Ok(readable.clone());
        }
        let readable = readable_carrier_ids(conn, tenant, caller)
            .await?
            .map(Arc::from);
        self.readable = Some(readable.clone());
        Ok(readable)
    }
}

/// The concealment order for a route, in one place: the token's `paths` on the requested
/// path, then every traversed link readable (`not_found` otherwise), then `paths` on the
/// physical path.
pub async fn check_route_cached(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
    cache: &mut PermCache,
) -> AppResult<()> {
    check_requested_path(caller, &resolved.requested)?;
    for link in &resolved.traversed_links {
        if !cache
            .perm(conn, tenant, caller, link.link_carrier)
            .await?
            .read
        {
            return Err(AppError::not_found(&resolved.requested));
        }
    }
    if !paths_allow(caller, &[&resolved.physical]) {
        return Err(AppError::forbidden(OUTSIDE_PATHS));
    }
    Ok(())
}

/// `check` with every carrier queried at most once per cache.
pub async fn check_cached(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
    need: Need,
    cache: &mut PermCache,
) -> AppResult<Perm> {
    check_route_cached(conn, tenant, caller, resolved, cache).await?;
    check_carrier_cached(conn, tenant, caller, resolved, need, cache).await
}

/// The carrier part of `check_cached`, for callers that checked the route already.
pub async fn check_carrier_cached(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
    need: Need,
    cache: &mut PermCache,
) -> AppResult<Perm> {
    let perm = cache
        .perm(conn, tenant, caller, resolved.carrier_id)
        .await?;
    if !perm.read {
        return Err(AppError::not_found(&resolved.requested));
    }
    if need == Need::Write && !perm.write {
        return Err(AppError::forbidden("no write access"));
    }
    Ok(perm)
}

/// A folder is visible when the caller can read its own node, or when something under it is
/// readable (folders on the way to shared content). An anchor the caller cannot read is
/// therefore visible exactly like an implicit folder. Returns `None` when the folder is not
/// visible, and otherwise the caller's permission on the folder's carrier, with `read` (and
/// so `write`) false when only the descendant fallback makes it visible: nothing about the
/// folder's own node may then be shown.
///
/// The route (token paths, links on the way) is checked first, with its errors propagated:
/// the descendant fallback must never make a hidden link usable.
pub async fn folder_visibility(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
    cache: &mut PermCache,
) -> AppResult<Option<Perm>> {
    check_route_cached(conn, tenant, caller, resolved, cache).await?;
    let perm = cache
        .perm(conn, tenant, caller, resolved.carrier_id)
        .await?;
    if resolved.node.is_some() && perm.read {
        return Ok(Some(perm));
    }
    let readable = cache.readable(conn, tenant, caller).await?;
    if !has_readable_descendant(conn, tenant, &resolved.physical, readable.as_deref()).await? {
        return Ok(None);
    }
    Ok(Some(Perm {
        read: perm.read,
        write: perm.read && perm.write,
    }))
}

/// Whether a link may be shown, since its `link_target` names its target: the target must
/// lie inside the token's paths and be readable, or, for a folder target, be visible through
/// readable content below it, as `folder_visibility` shows a folder. `stat`, `list` and
/// `lookup` all decide with this.
pub async fn link_target_visible(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    target_path: &FsPath,
    target_carrier: Uuid,
    target_kind: NodeKind,
    readable: Option<&[Uuid]>,
) -> AppResult<bool> {
    if !paths_allow(caller, &[target_path]) {
        return Ok(false);
    }
    if readable.is_none_or(|ids| ids.contains(&target_carrier)) {
        return Ok(true);
    }
    if target_kind != NodeKind::Dir {
        return Ok(false);
    }
    has_readable_descendant(conn, tenant, target_path, readable).await
}

/// What a caller who named a path directly may learn is there.
pub enum Target<'a> {
    /// A file or link, with the needed access on its carrier.
    Entry(&'a NodeRow, Perm),
    /// A folder (an anchor or an implicit folder) the caller can see; see `folder_visibility`.
    Folder(Perm),
    /// Nothing the caller can see.
    Hidden,
}

/// The shared rule for a path that may hold a file, a link or a folder: a file or link
/// needs `need` on its own carrier (with `check`'s errors), anything else is a folder that
/// must be visible.
pub async fn classify_target<'a>(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &'a Resolved,
    need: Need,
    cache: &mut PermCache,
) -> AppResult<Target<'a>> {
    if let Some(node) = resolved
        .node
        .as_ref()
        .filter(|node| node.kind != NodeKind::Dir)
    {
        let perm = check_cached(conn, tenant, caller, resolved, need, cache).await?;
        return Ok(Target::Entry(node, perm));
    }
    Ok(
        match folder_visibility(conn, tenant, caller, resolved, cache).await? {
            Some(perm) => Target::Folder(perm),
            None => Target::Hidden,
        },
    )
}

/// The answer for a structural error caused by `obstruction`, decided in `check_route`'s
/// order: `None` reveals the error. The obstructing node must also lie inside the token's
/// paths, since the error tells that something is there.
pub async fn obstruction_answer(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    obstruction: &Obstruction,
) -> AppResult<Option<AppError>> {
    let outside_paths = || Some(obstruction.replaced_by(AppError::forbidden(OUTSIDE_PATHS)));
    if !paths_allow(caller, &[&obstruction.requested]) {
        return Ok(outside_paths());
    }
    for carrier in &obstruction.link_carriers {
        if !carrier_perm(conn, tenant, caller, *carrier).await?.read {
            return Ok(Some(obstruction.concealed()));
        }
    }
    if !paths_allow(caller, &[&obstruction.physical]) {
        return Ok(outside_paths());
    }
    if !paths_allow(caller, &[&obstruction.path])
        || !carrier_perm(conn, tenant, caller, obstruction.node_carrier)
            .await?
            .read
    {
        return Ok(Some(obstruction.concealed()));
    }
    Ok(None)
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
