use std::collections::HashSet;

use agent_fs_proto::api::MoveResponse;
use agent_fs_proto::path::{FsPath, MAX_PATH_BYTES, PathError};
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{
    Need, carrier_perm, check, check_route, folder_visibility, readable_carrier_ids,
};
use super::acl::{parent_carrier, stored_path};
use super::audit::{ChangeOp, ChangeRecord, RequestContext, record_change};
use super::files::{MAX_RESOLVE_ATTEMPTS, delete_file_locked, wait_before_attempt};
use super::locks::lock_paths;
use super::resolver::{FollowFinal, Resolved, resolve};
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

#[derive(sqlx::FromRow)]
struct SubtreeRow {
    id: Uuid,
    path: String,
    acl_node_id: Uuid,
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

/// Locks both physical paths exclusively and their ancestors shared, in one call so that the
/// global lock order holds. Returns `None` when either path changed before the locks were
/// taken.
async fn resolve_and_lock_move(
    conn: &mut PgConnection,
    tenant: Uuid,
    from: &FsPath,
    to: &FsPath,
    max_hops: u8,
) -> AppResult<Option<LockedMove>> {
    let first_source = resolve(conn, tenant, from, FollowFinal::No, max_hops).await?;
    let first_destination = resolve(conn, tenant, to, FollowFinal::No, max_hops).await?;
    let mut shared = first_source.physical.ancestors();
    shared.extend(first_destination.physical.ancestors());
    let exclusive = [
        first_source.physical.clone(),
        first_destination.physical.clone(),
    ];
    lock_paths(conn, tenant, &exclusive, &shared).await?;
    let source = resolve(conn, tenant, from, FollowFinal::No, max_hops).await?;
    let destination = resolve(conn, tenant, to, FollowFinal::No, max_hops).await?;
    let changed = source.physical != first_source.physical
        || destination.physical != first_destination.physical;
    Ok((!changed).then_some(LockedMove {
        source,
        destination,
    }))
}

/// A file or link source needs write access to its own carrier. A folder source must be
/// visible; its carriers are checked for write access with the rest of the subtree.
async fn check_source(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    source: &Resolved,
    readable: Option<&[Uuid]>,
) -> AppResult<()> {
    if source.node.as_ref().is_some_and(|node| node.kind != "dir") {
        check(conn, tenant, caller, source, Need::Write).await?;
        return Ok(());
    }
    if folder_visibility(conn, tenant, caller, source, readable)
        .await?
        .is_none()
    {
        return Err(AppError::not_found(&source.requested));
    }
    Ok(())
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
    readable: Option<&[Uuid]>,
) -> AppResult<Destination> {
    if let Some(node) = destination.node.as_ref().filter(|node| node.kind != "dir") {
        check(conn, tenant, caller, destination, Need::Read).await?;
        return Ok(if node.kind == "file" {
            Destination::File
        } else {
            Destination::Occupied
        });
    }
    if folder_visibility(conn, tenant, caller, destination, readable)
        .await?
        .is_some()
    {
        return Ok(Destination::Occupied);
    }
    if destination.node.is_some() {
        return Err(AppError::not_found(&destination.requested));
    }
    if let Some((carrier, path)) = any_descendant(conn, tenant, &destination.physical).await? {
        let obstruction = destination.obstruction(carrier, stored_path(&path)?);
        return Err(AppError::already_exists(&destination.requested).obstructed_by(obstruction));
    }
    check(conn, tenant, caller, destination, Need::Write).await?;
    Ok(Destination::Free)
}

/// The nodes that move: the source's own node, if any, and every node under it.
async fn subtree(
    conn: &mut PgConnection,
    tenant: Uuid,
    root: &FsPath,
) -> AppResult<Vec<SubtreeRow>> {
    let (lower, upper) = root.descendant_bounds();
    Ok(sqlx::query_as(
        "SELECT id, path, acl_node_id FROM nodes
         WHERE tenant_id = $1 AND (path = $2 OR (path > $3 AND path < $4)) ORDER BY path",
    )
    .bind(tenant)
    .bind(root.as_str())
    .bind(lower)
    .bind(upper)
    .fetch_all(&mut *conn)
    .await?)
}

/// All or nothing: the caller must be able to write every carrier the moved nodes use.
async fn check_subtree_writable(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    rows: &[SubtreeRow],
) -> AppResult<()> {
    let carriers: HashSet<Uuid> = rows.iter().map(|row| row.acl_node_id).collect();
    for carrier in carriers {
        if !carrier_perm(conn, tenant, caller, carrier).await?.write {
            return Err(AppError::forbidden("part of the subtree is not writable"));
        }
    }
    Ok(())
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

/// Rejects the moved subtree if some link touching it now sits at or inside its own
/// target. Two queries, each driven by one index range: an `OR` across both join sides
/// could use neither. The destination was free, so every such link is one the caller moved
/// (and could write); its target may be hidden, so the error is obstructed by the target.
async fn reject_link_inside_its_target(
    conn: &mut PgConnection,
    tenant: Uuid,
    destination: &Resolved,
) -> AppResult<()> {
    let root = &destination.physical;
    let (lower, upper) = root.descendant_bounds();
    for sql in [LINKS_IN_SUBTREE_SQL, LINKS_INTO_SUBTREE_SQL] {
        let pairs: Vec<(String, String, Uuid)> = sqlx::query_as(sql)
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
    }
    Ok(())
}

/// One `move` audit row per moved node.
async fn record_moves(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    rows: &[SubtreeRow],
    rebase: &Rebase<'_>,
) -> AppResult<()> {
    for row in rows {
        let old_path = stored_path(&row.path)?;
        record_change(
            conn,
            tenant,
            request,
            &ChangeRecord {
                node_id: row.id,
                op: ChangeOp::Move,
                path: &old_path.rebase(rebase.source, rebase.destination),
                old_path: Some(&old_path),
                acl_node_id: rebase.carrier_after(row.acl_node_id),
                old_acl_node_id: Some(row.acl_node_id),
                content_sha256: None,
                size_bytes: None,
            },
        )
        .await?;
    }
    Ok(())
}

/// Moves the file, link or folder at `from` to `to` in one transaction. With `overwrite`, a
/// file replaces a destination file like a Unix rename. The caller must hold `fs:write` and
/// have passed `check_requested_path` on both paths.
pub async fn move_path(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    from: &FsPath,
    to: &FsPath,
    overwrite: bool,
) -> AppResult<MoveResponse> {
    if from.is_root() || to.is_root() {
        return Err(AppError::invalid_request(
            "the root cannot be moved or replaced",
        ));
    }
    let max_hops = state.config.limits.max_link_hops;
    for attempt in 0..MAX_RESOLVE_ATTEMPTS {
        wait_before_attempt(attempt).await;
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(LockedMove {
            source,
            destination,
        }) = resolve_and_lock_move(&mut tx, tenant, from, to, max_hops).await?
        else {
            tx.rollback().await?;
            continue;
        };
        check_route(&mut tx, tenant, caller, &source).await?;
        check_route(&mut tx, tenant, caller, &destination).await?;
        let readable = readable_carrier_ids(&mut tx, tenant, caller).await?;
        check_source(&mut tx, tenant, caller, &source, readable.as_deref()).await?;
        let found =
            check_destination(&mut tx, tenant, caller, &destination, readable.as_deref()).await?;

        if destination
            .physical
            .is_same_or_descendant_of(&source.physical)
        {
            return Err(AppError::invalid_request("cannot move a path into itself").at(to));
        }
        let source_is_file = source.node.as_ref().is_some_and(|node| node.kind == "file");
        let replaced = match found {
            Destination::Free => None,
            Destination::File if overwrite && source_is_file => {
                check(&mut tx, tenant, caller, &destination, Need::Write).await?;
                destination.node.clone()
            }
            Destination::File | Destination::Occupied => {
                return Err(AppError::already_exists(to));
            }
        };
        let rows = subtree(&mut tx, tenant, &source.physical).await?;
        // A replaced file that carries its own entries takes them with it, like a Unix
        // rename: the moved file then inherits from the destination folder.
        let destination_carrier = match &replaced {
            Some(file) if file.is_carrier() => {
                parent_carrier(&mut tx, tenant, &destination.physical, max_hops).await?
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
        check_subtree_writable(&mut tx, tenant, caller, &rows).await?;
        check_destination_carrier_writable(&mut tx, tenant, caller, &rows, &rebase).await?;
        check_rebased_lengths(&rows, &source.physical, &destination.physical)
            .map_err(|error| error.at(to))?;

        if let Some(file) = &replaced {
            delete_file_locked(&mut tx, tenant, request, file, &destination.physical).await?;
        }
        apply_rebase(&mut tx, tenant, &rebase, &request.actor).await?;
        reject_link_inside_its_target(&mut tx, tenant, &destination).await?;
        record_moves(&mut tx, tenant, request, &rows, &rebase).await?;
        tx.commit().await?;
        return Ok(MoveResponse {
            from: from.clone(),
            to: to.clone(),
            moved: rows.len() as u64,
        });
    }
    Err(AppError::unavailable(
        "the paths kept changing during the move; retry",
    ))
}
