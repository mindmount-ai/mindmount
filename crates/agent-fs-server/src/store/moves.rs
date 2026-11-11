use std::time::Duration;

use agent_fs_proto::api::MoveResponse;
use agent_fs_proto::ids::CarrierId;
use agent_fs_proto::path::{FsPath, MAX_PATH_BYTES, PathError};
use agent_fs_proto::types::NodeKind;
use sqlx::PgConnection;

use super::access::{Access, Need, Target};
use super::acl::parent_carrier;
use super::advisory_locks::lock_paths;
use super::audit::{CarrierChange, ChangeRecord, RequestContext, record_changes};
use super::files::delete_file_locked;
use super::idempotency::{KeyedOperation, KeyedOutcome, remember, to_json};
use super::locking::{LockTarget, Locked, with_locked_retry};
use super::node::{NodeRow, locked_version};
use super::preconditions::Precondition;
use super::resolver::{FollowFinal, Resolved, resolve};
use super::subtree::{SubtreeRow, in_subtree, subtree};
use crate::app::AppState;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::store::operation::Operation;

/// `(link path, target path, target carrier)` for the links that sit in a subtree. Driven by
/// the `(tenant_id, path)` range on the link side. `$2` is the subtree root, `$3`/`$4` its
/// descendant bounds.
pub const LINKS_IN_SUBTREE_SQL: &str = concat!(
    "SELECT l.path AS link_path, t.path AS target_path, t.acl_node_id AS target_carrier FROM nodes l
 JOIN nodes t ON t.tenant_id = l.tenant_id AND t.id = l.target_id
 WHERE l.tenant_id = $1 AND l.kind = 'link' AND ",
    in_subtree!("l.path")
);

/// A link inside the moved subtree, with the node it points at and that node's carrier.
#[derive(sqlx::FromRow)]
struct LinkInSubtree {
    link_path: FsPath,
    target_path: FsPath,
    target_carrier: CarrierId,
}

/// Both paths of a move, resolved and locked in one transaction.
struct LockedMove {
    source: Resolved,
    destination: Resolved,
}

/// What the caller may learn is at the destination.
enum Destination<'r> {
    Free,
    /// A file the caller can see.
    File(&'r NodeRow),
    /// A folder or a link the caller can see.
    Occupied,
}

/// Where the moved nodes go, and which carrier each one ends up with.
struct Rebase<'a> {
    source: &'a FsPath,
    destination: &'a FsPath,
    /// Carriers inside the subtree: they keep their entries and their nodes.
    inner_carriers: Vec<CarrierId>,
    /// The carrier every other moved node inherits from at the destination.
    destination_carrier: CarrierId,
}

impl Rebase<'_> {
    fn carrier_after(&self, carrier_id: CarrierId) -> CarrierId {
        if self.inner_carriers.contains(&carrier_id) {
            carrier_id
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
        tenant: TenantId,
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
    access: &mut Access<'_>,
    source: &Resolved,
) -> AppResult<()> {
    match access.classify_target(conn, source, Need::Write).await? {
        Target::Entry(..) | Target::Folder(_) => Ok(()),
        Target::Hidden => Err(AppError::not_found(&source.requested)),
    }
}

/// A node under the destination: its carrier and path.
#[derive(sqlx::FromRow)]
struct Descendant {
    carrier_id: CarrierId,
    path: FsPath,
}

/// Any one node under `root`. Used once `folder_visibility` found none of them readable, so
/// which one names the obstruction does not matter.
async fn any_descendant(
    conn: &mut PgConnection,
    tenant: TenantId,
    root: &FsPath,
) -> AppResult<Option<Descendant>> {
    let (lower, upper) = root.descendant_bounds();
    sqlx::query_as(
        "SELECT acl_node_id AS carrier_id, path FROM nodes WHERE tenant_id = $1 AND path > $2 AND path < $3
         LIMIT 1",
    )
    .bind(tenant)
    .bind(lower)
    .bind(upper)
    .fetch_optional(&mut *conn)
    .await
    .db("any_descendant")
}

/// Decides what the caller may learn about the destination. Something they cannot see
/// answers `not_found`; a free destination needs write access to its carrier.
async fn check_destination<'r>(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    destination: &'r Resolved,
) -> AppResult<Destination<'r>> {
    match access
        .classify_target(conn, destination, Need::Read)
        .await?
    {
        Target::Entry(node, _) if node.kind == NodeKind::File => {
            return Ok(Destination::File(node));
        }
        Target::Entry(..) | Target::Folder(_) => return Ok(Destination::Occupied),
        Target::Hidden => {}
    }
    if destination.node.is_some() {
        return Err(AppError::not_found(&destination.requested));
    }
    if let Some(below) = any_descendant(conn, access.tenant, &destination.physical).await? {
        let obstruction = destination.obstruction(below.carrier_id, below.path);
        return Err(AppError::already_exists(&destination.requested).obstructed_by(obstruction));
    }
    access.check(conn, destination, Need::Write).await?;
    Ok(Destination::Free)
}
/// The caller needs write access on the destination: every moved node that does not keep an
/// inner carrier ends up governed by the destination's carrier.
async fn check_destination_carrier_writable(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    rows: &[SubtreeRow],
    rebase: &Rebase<'_>,
) -> AppResult<()> {
    let inherits_destination = rows
        .iter()
        .any(|row| !rebase.inner_carriers.contains(&row.carrier_id));
    if inherits_destination && !access.perm(conn, rebase.destination_carrier).await?.write {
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
    let Some(longest) = rows.iter().map(|row| row.path.as_str().len()).max() else {
        return Ok(());
    };
    if longest - source.as_str().len() + destination.as_str().len() > MAX_PATH_BYTES {
        return Err(AppError::invalid_path(PathError::TooLong));
    }
    Ok(())
}

/// Points the moved nodes whose carrier lies outside the subtree at the destination's
/// carrier, then moves every path under the destination. Nodes that already have the
/// destination's carrier are left alone: a move inside one ACL area would otherwise write
/// every row, and all its index entries, twice.
async fn apply_rebase(
    conn: &mut PgConnection,
    tenant: TenantId,
    rebase: &Rebase<'_>,
    actor: &str,
) -> AppResult<()> {
    let (lower, upper) = rebase.source.descendant_bounds();
    sqlx::query(concat!(
        "UPDATE nodes SET acl_node_id = $5 WHERE tenant_id = $1 AND ",
        in_subtree!("path"),
        " AND acl_node_id <> $5 AND NOT (acl_node_id = ANY($6::uuid[]))"
    ))
    .bind(tenant)
    .bind(rebase.source.as_str())
    .bind(&lower)
    .bind(&upper)
    .bind(rebase.destination_carrier)
    .bind(&rebase.inner_carriers)
    .execute(&mut *conn)
    .await
    .db("apply_rebase")?;
    sqlx::query(concat!(
        "UPDATE nodes SET path = $5 || substr(path, length($2) + 1),
                          modified_by = $6, modified_at = now()
             WHERE tenant_id = $1 AND ",
        in_subtree!("path")
    ))
    .bind(tenant)
    .bind(rebase.source.as_str())
    .bind(&lower)
    .bind(&upper)
    .bind(rebase.destination.as_str())
    .bind(actor)
    .execute(&mut *conn)
    .await
    .db("apply_rebase")?;
    Ok(())
}

/// Rejects the moved subtree if some link in it now sits at or inside its own target. The
/// destination was free, so every such link is one the caller moved (and could write); its
/// target may be hidden, so the error is obstructed by the target.
async fn reject_link_inside_its_target(
    conn: &mut PgConnection,
    tenant: TenantId,
    destination: &Resolved,
) -> AppResult<()> {
    let root = &destination.physical;
    let (lower, upper) = root.descendant_bounds();
    let links: Vec<LinkInSubtree> = sqlx::query_as(LINKS_IN_SUBTREE_SQL)
        .bind(tenant)
        .bind(root.as_str())
        .bind(&lower)
        .bind(&upper)
        .fetch_all(&mut *conn)
        .await
        .db("reject_link_inside_its_target")?;
    for link in links {
        if link.link_path.is_same_or_descendant_of(&link.target_path) {
            return Err(AppError::invalid_request(
                "the move would leave a link inside its own target",
            )
            .at(&destination.requested)
            .obstructed_by(destination.obstruction(link.target_carrier, link.target_path)));
        }
    }
    Ok(())
}

/// One `move` audit row per moved node, in a single insert.
async fn record_moves(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    rows: &[SubtreeRow],
    rebase: &Rebase<'_>,
) -> AppResult<()> {
    let new_paths: Vec<FsPath> = rows
        .iter()
        .map(|row| row.path.rebase(rebase.source, rebase.destination))
        .collect();
    let records: Vec<ChangeRecord<'_>> = rows
        .iter()
        .zip(&new_paths)
        .map(|(row, path)| {
            ChangeRecord::moved(
                row.id,
                &row.path,
                path,
                CarrierChange {
                    from: row.carrier_id,
                    to: rebase.carrier_after(row.carrier_id),
                },
            )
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
    /// With `overwrite`, what the destination file must still be.
    pub target_precondition: Precondition,
}

/// The configuration a move reads, taken once before its locked retries.
#[derive(Clone, Copy)]
struct MoveSettings {
    max_hops: u8,
    max_nodes: usize,
    /// How long the keyed answer is kept.
    retention: Duration,
    /// How long a replaced file's objects wait in the delete queue.
    grace: Duration,
}

/// Moves the file, link or folder at `from` to `to` in one transaction. The caller must hold
/// `fs:write` and have passed `check_requested_path` on both paths.
pub async fn move_path(
    state: &AppState,
    op: &Operation,
    from: &FsPath,
    to: &FsPath,
    options: MoveOptions,
) -> AppResult<MoveResponse> {
    if from.is_root() || to.is_root() {
        return Err(AppError::invalid_request(
            "the root cannot be moved or replaced",
        ));
    }
    let settings = MoveSettings {
        max_hops: state.config.limits.links.max_link_hops,
        max_nodes: state.config.limits.listing.max_subtree_nodes,
        retention: state.config.jobs.idempotency_retention,
        grace: state.config.jobs.object_delete_grace,
    };
    let lock = LockMove { from, to };
    with_locked_retry(
        state,
        op.tenant,
        lock,
        "the move",
        |Locked { tx, resolved, .. }| Box::pin(move_locked(tx, op, options, settings, resolved)),
    )
    .await
}

/// The move once both paths are locked: the checks in the concealment order, then the
/// replaced file's delete, the rebase, its audit rows and the keyed answer.
async fn move_locked(
    conn: &mut PgConnection,
    op: &Operation,
    options: MoveOptions,
    settings: MoveSettings,
    locked: &LockedMove,
) -> AppResult<MoveResponse> {
    let MoveSettings {
        max_hops,
        max_nodes,
        retention,
        grace,
    } = settings;
    let LockedMove {
        source,
        destination,
    } = locked;
    let to = &destination.requested;
    let mut access = op.access();
    access.check_route(conn, source).await?;
    access.check_route(conn, destination).await?;
    check_source(conn, &mut access, source).await?;
    let found = check_destination(conn, &mut access, destination).await?;

    if destination
        .physical
        .is_same_or_descendant_of(&source.physical)
    {
        return Err(AppError::invalid_request("cannot move a path into itself").at(to));
    }
    let replaced =
        replaced_destination(conn, &mut access, source, destination, found, options).await?;
    let rows = subtree(conn, op.tenant, &source.physical, max_nodes).await?;
    let carrier_id = destination_carrier(conn, op.tenant, destination, replaced, max_hops).await?;
    let rebase = Rebase {
        source: &source.physical,
        destination: &destination.physical,
        inner_carriers: rows
            .iter()
            .filter(|row| row.id.as_carrier() == row.carrier_id)
            .map(|row| row.carrier_id)
            .collect(),
        destination_carrier: carrier_id,
    };
    access.check_subtree_writable(conn, &rows).await?;
    check_destination_carrier_writable(conn, &mut access, &rows, &rebase).await?;
    check_rebased_lengths(&rows, &source.physical, &destination.physical)
        .map_err(|error| error.at(to))?;

    if let Some(file) = replaced {
        delete_file_locked(conn, op.tenant, &op.ctx, file, &destination.physical, grace).await?;
    }
    apply_rebase(conn, op.tenant, &rebase, &op.ctx.actor).await?;
    reject_link_inside_its_target(conn, op.tenant, destination).await?;
    record_moves(conn, op.tenant, &op.ctx, &rows, &rebase).await?;
    let response = MoveResponse {
        from: source.requested.clone(),
        to: to.clone(),
        moved: rows.len() as u64,
    };
    remember_move(conn, op.tenant, &op.ctx, &response, retention).await?;
    Ok(response)
}

/// The file the move replaces: only a visible file, under `overwrite`, when the source is a
/// file too, and with write access to it. The destination precondition is checked either way.
async fn replaced_destination<'r>(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    source: &Resolved,
    destination: &'r Resolved,
    found: Destination<'r>,
    options: MoveOptions,
) -> AppResult<Option<&'r NodeRow>> {
    let to = &destination.requested;
    let source_is_file = source
        .node
        .as_ref()
        .is_some_and(|node| node.kind == NodeKind::File);
    match found {
        Destination::Free => {
            options
                .target_precondition
                .check_destination(None)
                .map_err(|error| error.at(to))?;
            Ok(None)
        }
        Destination::File(file) if options.overwrite && source_is_file => {
            access.check(conn, destination, Need::Write).await?;
            if options.target_precondition.is_conditional() {
                let current = locked_version(conn, access.tenant, file.id).await?;
                options
                    .target_precondition
                    .check_destination(Some((file.id, current)))
                    .map_err(|error| error.at(to))?;
            }
            Ok(Some(file))
        }
        Destination::File(_) | Destination::Occupied => Err(AppError::already_exists(to)),
    }
}

/// The carrier the moved nodes inherit from at the destination. A replaced file that carries
/// its own entries takes them with it, like a Unix rename: the moved file then inherits from
/// the destination folder.
async fn destination_carrier(
    conn: &mut PgConnection,
    tenant: TenantId,
    destination: &Resolved,
    replaced: Option<&NodeRow>,
    max_hops: u8,
) -> AppResult<CarrierId> {
    match replaced {
        Some(file) if file.is_carrier() => {
            parent_carrier(conn, tenant, &destination.physical, max_hops).await
        }
        _ => Ok(destination.carrier_id),
    }
}

/// Records, for a keyed request, the answer the move gives.
async fn remember_move(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    response: &MoveResponse,
    retention: Duration,
) -> AppResult<()> {
    if request.idempotency_key.is_none() {
        return Ok(());
    }
    let body = to_json(response)?;
    let keyed = KeyedOperation::Move {
        from: &response.from,
        to: &response.to,
    };
    remember(
        conn,
        tenant,
        request,
        keyed,
        KeyedOutcome::Updated,
        Some(&body),
        retention,
    )
    .await
}

#[cfg(test)]
mod tests {
    use agent_fs_proto::error::ErrorCode;
    use agent_fs_proto::ids::NodeId;
    use agent_fs_proto::path::MAX_SEGMENT_BYTES;
    use uuid::Uuid;

    use super::*;

    fn row(path: FsPath) -> SubtreeRow {
        SubtreeRow {
            id: NodeId::new(Uuid::nil()),
            path,
            kind: NodeKind::File,
            carrier_id: CarrierId::new(Uuid::nil()),
            content_sha256: None,
            size_bytes: None,
        }
    }

    /// A path under `/s` of exactly `len` bytes, in segments short enough to parse.
    fn path_under_s(len: usize) -> FsPath {
        let mut raw = String::from("/s");
        while raw.len() < len {
            let segment = (len - raw.len() - 1).min(MAX_SEGMENT_BYTES);
            raw.push('/');
            raw.push_str(&"x".repeat(segment));
        }
        FsPath::parse(&raw).unwrap()
    }

    #[test]
    fn a_rebase_may_reach_the_path_limit_but_not_pass_it() {
        // "/s" -> "/dd" adds one byte to every moved path.
        let (source, destination) = (FsPath::parse("/s").unwrap(), FsPath::parse("/dd").unwrap());
        let at_limit = row(path_under_s(MAX_PATH_BYTES - 1));
        let over = row(path_under_s(MAX_PATH_BYTES));
        assert!(check_rebased_lengths(&[], &source, &destination).is_ok());
        assert!(check_rebased_lengths(&[at_limit], &source, &destination).is_ok());
        let error = check_rebased_lengths(&[over], &source, &destination).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidPath);
    }
}
