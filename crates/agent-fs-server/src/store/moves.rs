use agent_fs_proto::api::MoveResponse;
use agent_fs_proto::path::{FsPath, MAX_PATH_BYTES, PathError};
use agent_fs_proto::types::NodeKind;
use axum::http::StatusCode;
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{
    Need, PermCache, Target, carrier_perm, check_cached, check_route_cached, classify_target,
};
use super::acl::{parent_carrier, stored_path};
use super::audit::{ChangeOp, ChangeRecord, RequestContext, record_changes};
use super::files::{delete_file_locked, locked_version};
use super::idempotency::{KeyedOperation, remember, to_json};
use super::locking::{LockTarget, Locked, with_locked_retry};
use super::locks::lock_paths;
use super::resolver::{FollowFinal, Resolved, resolve};
use super::subtree::{SubtreeRow, check_subtree_writable, subtree};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

/// `(link path, target path, target carrier)` for the links that sit in a subtree. Driven by
/// the `(tenant_id, path)` range on the link side. `$2` is the subtree root, `$3`/`$4` its
/// descendant bounds.
pub const LINKS_IN_SUBTREE_SQL: &str = "SELECT l.path, t.path, t.acl_node_id FROM nodes l
 JOIN nodes t ON t.tenant_id = l.tenant_id AND t.id = l.target_id
 WHERE l.tenant_id = $1 AND l.kind = 'link' AND (l.path = $2 OR (l.path > $3 AND l.path < $4))";

/// `(link path, target path, target carrier)` for the links whose target sits in a subtree.
/// Driven by the `(tenant_id, path)` range on the target side, then `nodes_target`. Binds
/// like `LINKS_IN_SUBTREE_SQL`.
///
/// A move no longer runs it: the destination was free, so a link outside the moved subtree
/// cannot lie inside a target that is inside it, and links inside it are covered by
/// `LINKS_IN_SUBTREE_SQL`. It is kept for the plan of the index tests (EXPLAIN), which
/// checks that it uses the indexes.
pub const LINKS_INTO_SUBTREE_SQL: &str = "SELECT l.path, t.path, t.acl_node_id FROM nodes t
 JOIN nodes l ON l.tenant_id = t.tenant_id AND l.target_id = t.id
 WHERE t.tenant_id = $1 AND (t.path = $2 OR (t.path > $3 AND t.path < $4))";

/// Both paths of a move, resolved and locked in one transaction.
struct LockedMove {
    source: Resolved,
    destination: Resolved,
}

/// What the caller may learn is at the destination.
enum Destination {
    Free,
    /// A file the caller can see, held in `Resolved::node`.
    File,
    /// A folder or a link the caller can see.
    Occupied,
}

/// Where the moved nodes go, and which carrier each one ends up with.
struct Rebase<'a> {
    source: &'a FsPath,
    destination: &'a FsPath,
    /// Carriers inside the subtree: they keep their entries and their nodes.
    inner_carriers: Vec<Uuid>,
    /// The carrier every other moved node inherits from at the destination.
    destination_carrier: Uuid,
}

impl Rebase<'_> {
    fn carrier_after(&self, carrier: Uuid) -> Uuid {
        if self.inner_carriers.contains(&carrier) {
            carrier
        } else {
            self.destination_carrier
        }
    }
}

/// Both paths of a move. Locks both physical paths exclusively and their ancestors shared,
/// in one call so that the global lock order holds.
struct LockMove<'a> {
    from: &'a FsPath,
    to: &'a FsPath,
}

impl LockTarget for LockMove<'_> {
    type Locked = LockedMove;

    async fn resolve_and_lock(
        &self,
        conn: &mut PgConnection,
        tenant: Uuid,
        max_hops: u8,
    ) -> AppResult<Option<LockedMove>> {
        let first_source = resolve(conn, tenant, self.from, FollowFinal::No, max_hops).await?;
        let first_destination = resolve(conn, tenant, self.to, FollowFinal::No, max_hops).await?;
        let mut shared = first_source.physical.ancestors();
        shared.extend(first_destination.physical.ancestors());
        let exclusive = [
            first_source.physical.clone(),
            first_destination.physical.clone(),
        ];
        lock_paths(conn, tenant, &exclusive, &shared).await?;
        let source = resolve(conn, tenant, self.from, FollowFinal::No, max_hops).await?;
        let destination = resolve(conn, tenant, self.to, FollowFinal::No, max_hops).await?;
        let changed = source.physical != first_source.physical
            || destination.physical != first_destination.physical;
        Ok((!changed).then_some(LockedMove {
            source,
            destination,
        }))
    }
}

/// A file or link source needs write access to its own carrier. A folder source must be
/// visible; its carriers are checked for write access with the rest of the subtree.
async fn check_source(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    source: &Resolved,
    cache: &mut PermCache,
) -> AppResult<()> {
    match classify_target(conn, tenant, caller, source, Need::Write, cache).await? {
        Target::Entry(..) | Target::Folder(_) => Ok(()),
        Target::Hidden => Err(AppError::not_found(&source.requested)),
    }
}

/// Any one node under `root`. Used once `folder_visibility` found none of them readable, so
/// which one names the obstruction does not matter.
async fn any_descendant(
    conn: &mut PgConnection,
    tenant: Uuid,
    root: &FsPath,
) -> AppResult<Option<(Uuid, String)>> {
    let (lower, upper) = root.descendant_bounds();
    Ok(sqlx::query_as(
        "SELECT acl_node_id, path FROM nodes WHERE tenant_id = $1 AND path > $2 AND path < $3
         LIMIT 1",
    )
    .bind(tenant)
    .bind(lower)
    .bind(upper)
    .fetch_optional(&mut *conn)
    .await?)
}

/// Decides what the caller may learn about the destination. Something they cannot see
/// answers `not_found`; a free destination needs write access to its carrier.
async fn check_destination(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    destination: &Resolved,
    cache: &mut PermCache,
) -> AppResult<Destination> {
    match classify_target(conn, tenant, caller, destination, Need::Read, cache).await? {
        Target::Entry(node, _) if node.kind == NodeKind::File => return Ok(Destination::File),
        Target::Entry(..) | Target::Folder(_) => return Ok(Destination::Occupied),
        Target::Hidden => {}
    }
    if destination.node.is_some() {
        return Err(AppError::not_found(&destination.requested));
    }
    if let Some((carrier, path)) = any_descendant(conn, tenant, &destination.physical).await? {
        let obstruction = destination.obstruction(carrier, stored_path(&path)?);
        return Err(AppError::already_exists(&destination.requested).obstructed_by(obstruction));
    }
    check_cached(conn, tenant, caller, destination, Need::Write, cache).await?;
    Ok(Destination::Free)
}
/// The caller needs write access on the destination: every moved node that does not keep an
/// inner carrier ends up governed by the destination's carrier.
async fn check_destination_carrier_writable(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    rows: &[SubtreeRow],
    rebase: &Rebase<'_>,
) -> AppResult<()> {
    let inherits_destination = rows
        .iter()
        .any(|row| !rebase.inner_carriers.contains(&row.acl_node_id));
    if inherits_destination
        && !carrier_perm(conn, tenant, caller, rebase.destination_carrier)
            .await?
            .write
    {
        return Err(AppError::forbidden("no write access at the destination"));
    }
    Ok(())
}

/// Rejects a move whose longest rebased path would exceed `MAX_PATH_BYTES`. A rebase keeps
/// every segment, so the total length is the only rule it can break.
fn check_rebased_lengths(
    rows: &[SubtreeRow],
    source: &FsPath,
    destination: &FsPath,
) -> AppResult<()> {
    let Some(longest) = rows.iter().map(|row| row.path.len()).max() else {
        return Ok(());
    };
    if longest - source.as_str().len() + destination.as_str().len() > MAX_PATH_BYTES {
        return Err(AppError::invalid_path(PathError::TooLong));
    }
    Ok(())
}

/// Points the moved nodes whose carrier lies outside the subtree at the destination's
/// carrier, then moves every path under the destination.
async fn apply_rebase(
    conn: &mut PgConnection,
    tenant: Uuid,
    rebase: &Rebase<'_>,
    actor: &str,
) -> AppResult<()> {
    let (lower, upper) = rebase.source.descendant_bounds();
    sqlx::query(
        "UPDATE nodes SET acl_node_id = $5
         WHERE tenant_id = $1 AND (path = $2 OR (path > $3 AND path < $4))
           AND NOT (acl_node_id = ANY($6::uuid[]))",
    )
    .bind(tenant)
    .bind(rebase.source.as_str())
    .bind(&lower)
    .bind(&upper)
    .bind(rebase.destination_carrier)
    .bind(&rebase.inner_carriers)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE nodes SET path = $5 || substr(path, length($2) + 1),
                          modified_by = $6, modified_at = now()
         WHERE tenant_id = $1 AND (path = $2 OR (path > $3 AND path < $4))",
    )
    .bind(tenant)
    .bind(rebase.source.as_str())
    .bind(&lower)
    .bind(&upper)
    .bind(rebase.destination.as_str())
    .bind(actor)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Rejects the moved subtree if some link in it now sits at or inside its own target. The
/// destination was free, so every such link is one the caller moved (and could write); its
/// target may be hidden, so the error is obstructed by the target.
async fn reject_link_inside_its_target(
    conn: &mut PgConnection,
    tenant: Uuid,
    destination: &Resolved,
) -> AppResult<()> {
    let root = &destination.physical;
    let (lower, upper) = root.descendant_bounds();
    let pairs: Vec<(String, String, Uuid)> = sqlx::query_as(LINKS_IN_SUBTREE_SQL)
        .bind(tenant)
        .bind(root.as_str())
        .bind(&lower)
        .bind(&upper)
        .fetch_all(&mut *conn)
        .await?;
    for (link, target, target_carrier) in pairs {
        let target = stored_path(&target)?;
        if stored_path(&link)?.is_same_or_descendant_of(&target) {
            return Err(AppError::invalid_request(
                "the move would leave a link inside its own target",
            )
            .at(&destination.requested)
            .obstructed_by(destination.obstruction(target_carrier, target)));
        }
    }
    Ok(())
}

/// One `move` audit row per moved node, in a single insert.
async fn record_moves(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    rows: &[SubtreeRow],
    rebase: &Rebase<'_>,
) -> AppResult<()> {
    let old_paths = rows
        .iter()
        .map(|row| stored_path(&row.path))
        .collect::<AppResult<Vec<_>>>()?;
    let new_paths: Vec<FsPath> = old_paths
        .iter()
        .map(|old| old.rebase(rebase.source, rebase.destination))
        .collect();
    let records: Vec<ChangeRecord<'_>> = rows
        .iter()
        .zip(old_paths.iter().zip(&new_paths))
        .map(|(row, (old_path, path))| ChangeRecord {
            node_id: row.id,
            op: ChangeOp::Move,
            path,
            old_path: Some(old_path),
            acl_node_id: rebase.carrier_after(row.acl_node_id),
            old_acl_node_id: Some(row.acl_node_id),
            content_sha256: None,
            size_bytes: None,
        })
        .collect();
    record_changes(conn, tenant, request, &records).await?;
    Ok(())
}

/// How a move treats an existing destination.
#[derive(Debug, Clone, Copy, Default)]
pub struct MoveOptions {
    /// A file replaces a destination file like a Unix rename.
    pub overwrite: bool,
    /// With `overwrite`, the destination file must still be this node at this version.
    pub target_if_match: Option<(Uuid, i64)>,
}

/// Moves the file, link or folder at `from` to `to` in one transaction. The caller must hold
/// `fs:write` and have passed `check_requested_path` on both paths.
pub async fn move_path(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    from: &FsPath,
    to: &FsPath,
    options: MoveOptions,
) -> AppResult<MoveResponse> {
    if from.is_root() || to.is_root() {
        return Err(AppError::invalid_request(
            "the root cannot be moved or replaced",
        ));
    }
    let max_hops = state.config.limits.max_link_hops;
    let lock = LockMove { from, to };
    with_locked_retry(
        state,
        tenant,
        lock,
        "the move",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                let LockedMove {
                    source,
                    destination,
                } = resolved;
                let mut cache = PermCache::default();
                check_route_cached(tx, tenant, caller, source, &mut cache).await?;
                check_route_cached(tx, tenant, caller, destination, &mut cache).await?;
                check_source(tx, tenant, caller, source, &mut cache).await?;
                let found = check_destination(tx, tenant, caller, destination, &mut cache).await?;

                if destination
                    .physical
                    .is_same_or_descendant_of(&source.physical)
                {
                    return Err(AppError::invalid_request("cannot move a path into itself").at(to));
                }
                let source_is_file = source
                    .node
                    .as_ref()
                    .is_some_and(|node| node.kind == NodeKind::File);
                let replaced = match found {
                    Destination::Free if options.target_if_match.is_some() => {
                        return Err(AppError::version_conflict("destination does not exist").at(to));
                    }
                    Destination::Free => None,
                    Destination::File if options.overwrite && source_is_file => {
                        check_cached(tx, tenant, caller, destination, Need::Write, &mut cache)
                            .await?;
                        let file = destination.node.clone().ok_or_else(|| {
                            AppError::internal("a file destination without its node")
                        })?;
                        if let Some((node_id, version)) = options.target_if_match {
                            let current = locked_version(tx, tenant, file.id).await?;
                            if file.id != node_id || current != version {
                                return Err(AppError::version_conflict(
                                    "destination changed since it was read",
                                )
                                .at(to));
                            }
                        }
                        Some(file)
                    }
                    Destination::File | Destination::Occupied => {
                        return Err(AppError::already_exists(to));
                    }
                };
                let rows = subtree(tx, tenant, &source.physical).await?;
                // A replaced file that carries its own entries takes them with it, like a Unix
                // rename: the moved file then inherits from the destination folder.
                let destination_carrier = match &replaced {
                    Some(file) if file.is_carrier() => {
                        parent_carrier(tx, tenant, &destination.physical, max_hops).await?
                    }
                    _ => destination.carrier_id,
                };
                let rebase = Rebase {
                    source: &source.physical,
                    destination: &destination.physical,
                    inner_carriers: rows
                        .iter()
                        .filter(|row| row.id == row.acl_node_id)
                        .map(|row| row.id)
                        .collect(),
                    destination_carrier,
                };
                check_subtree_writable(tx, tenant, caller, &rows).await?;
                check_destination_carrier_writable(tx, tenant, caller, &rows, &rebase).await?;
                check_rebased_lengths(&rows, &source.physical, &destination.physical)
                    .map_err(|error| error.at(to))?;

                if let Some(file) = &replaced {
                    delete_file_locked(tx, tenant, request, file, &destination.physical).await?;
                }
                apply_rebase(tx, tenant, &rebase, &request.actor).await?;
                reject_link_inside_its_target(tx, tenant, destination).await?;
                record_moves(tx, tenant, request, &rows, &rebase).await?;
                let response = MoveResponse {
                    from: from.clone(),
                    to: to.clone(),
                    moved: rows.len() as u64,
                };
                if request.idempotency_key.is_some() {
                    let body = to_json(&response)?;
                    let operation = KeyedOperation::Move { from, to };
                    remember(tx, tenant, request, operation, StatusCode::OK, Some(&body)).await?;
                }
                Ok(response)
            })
        },
    )
    .await
}
