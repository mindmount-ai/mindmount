use std::collections::HashMap;
use std::time::Duration;

use mindmount_proto::api::MoveResponse;
use mindmount_proto::ids::{CarrierId, ChangeId, NodeId};
use mindmount_proto::path::{FsPath, MAX_PATH_BYTES, MAX_PATH_DEPTH, PathError};
use mindmount_proto::types::{NodeKind, VersionKind};
use serde::Serialize;
use sqlx::PgConnection;

use super::access::{Access, Need, Target};
use super::acl::{audit_entries_replaced, copy_entries, parent_carrier};
use super::advisory_locks::lock_paths;
use super::audit::{AuditFields, CarrierChange, ChangeRecord, RequestContext, record_changes};
use super::files::{DeletedRows, delete_file_rows};
use super::folder_versions::{
    AffectedFolders, FolderEnds, lock_folders, removed_anchors, update_folders,
};
use super::history_policy::{HistoryPolicy, subtree_anchors};
use super::idempotency::{KeyedOperation, KeyedOutcome, remember, to_json};
use super::locking::{LockTarget, Locked, with_locked_retry};
use super::node::{LockedFile, NodeRow, locked_file};
use super::object_queue::queue_dropped;
use super::preconditions::Precondition;
use super::resolver::{FollowFinal, Resolved, resolve};
use super::subtree::{SubtreeRow, WrittenRow, in_subtree, subtree};
use super::versions::{HistoryWrites, NewVersion};
use super::write::WriteSettings;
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
    /// The carrier of every moved node not in `inner_carriers`: the destination folder's, or
    /// the moved file itself when it keeps a replaced file's ACL.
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
/// The caller needs write access on the destination folder's carrier when a moved node ends up
/// governed by it, or when the move replaces a file with its own ACL: that ACL stays, but the
/// folder's file is another one.
async fn check_destination_folder_writable(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    rows: &[SubtreeRow],
    inner_carriers: &[CarrierId],
    folder_carrier: CarrierId,
    keeps_acl: bool,
) -> AppResult<()> {
    let inherits_destination = rows
        .iter()
        .any(|row| !inner_carriers.contains(&row.carrier_id));
    if (keeps_acl || inherits_destination) && !access.perm(conn, folder_carrier).await?.write {
        return Err(AppError::forbidden("no write access at the destination"));
    }
    Ok(())
}

/// Rejects a move whose longest or deepest rebased path would exceed `MAX_PATH_BYTES` or
/// `MAX_PATH_DEPTH`. A rebase keeps every segment, so only these two totals can break a rule;
/// a path over either could not be read back from the database.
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
    let deepest = rows.iter().map(|row| row.path.depth()).max().unwrap_or(0);
    if deepest - source.depth() + destination.depth() > MAX_PATH_DEPTH {
        return Err(AppError::invalid_path(PathError::TooDeep));
    }
    Ok(())
}

/// Points the moved nodes whose carrier lies outside the subtree at the destination's
/// carrier, then moves every path under the destination. Nodes that already have the
/// destination's carrier are left alone: a move inside one ACL area would otherwise write
/// every row, and all its index entries, twice. Returns each moved row's key and newest
/// version, read under the row lock the move takes.
async fn apply_rebase(
    conn: &mut PgConnection,
    tenant: TenantId,
    rebase: &Rebase<'_>,
    principal: &str,
) -> AppResult<HashMap<NodeId, WrittenRow>> {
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
    let moved: Vec<WrittenRow> = sqlx::query_as(concat!(
        "UPDATE nodes SET path = $5 || substr(path, length($2) + 1),
                          modified_by = $6, modified_at = now()
             WHERE tenant_id = $1 AND ",
        in_subtree!("path"),
        " RETURNING id, history_change_id"
    ))
    .bind(tenant)
    .bind(rebase.source.as_str())
    .bind(&lower)
    .bind(&upper)
    .bind(rebase.destination.as_str())
    .bind(principal)
    .fetch_all(&mut *conn)
    .await
    .db("apply_rebase")?;
    Ok(moved.into_iter().map(|row| (row.id, row)).collect())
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

/// One `move` audit row per moved node, in a single insert; returns each node's change.
async fn record_moves(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    rows: &[SubtreeRow],
    rebase: &Rebase<'_>,
) -> AppResult<HashMap<NodeId, ChangeId>> {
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
    Ok(record_changes(conn, tenant, request, &records)
        .await?
        .into_iter()
        .collect())
}

/// How a move treats an existing destination.
#[derive(Debug, Clone, Copy, Default)]
pub struct MoveOptions {
    /// A file replaces a destination file like a Unix rename.
    pub overwrite: bool,
    /// With `overwrite`, what the destination file must still be.
    pub target_precondition: Precondition,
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
    let max_hops = state.config.limits.links.max_link_hops;
    let max_nodes = state.config.limits.listing.max_subtree_nodes;
    let settings = WriteSettings::from_config(&state.config);
    let lock = LockMove { from, to };
    with_locked_retry(
        state,
        op.tenant,
        lock,
        "the move",
        |Locked { tx, resolved, .. }| {
            Box::pin(move_locked(
                tx, op, options, max_hops, max_nodes, &settings, resolved,
            ))
        },
    )
    .await
}

/// A move that passed every check, before its first write.
struct CheckedMove<'l> {
    /// The moved nodes, as they were before the move.
    rows: Vec<SubtreeRow>,
    rebase: Rebase<'l>,
    replacement: Option<Replacement<'l>>,
}

/// A file that takes the place of another.
struct Replacement<'l> {
    moved: &'l NodeRow,
    replaced: &'l NodeRow,
    /// The replaced file, as the move row-locked it.
    locked: LockedFile,
}

impl Replacement<'_> {
    /// Whether the moved file takes over the replaced file's ACL: that file has its own.
    fn keeps_acl(&self) -> bool {
        self.replaced.is_carrier()
    }
}

/// Every check of a move, in the concealment order, before its first write. `Access` lives only
/// here: its cache must not outlive a write to the entries it read.
async fn check_move<'l>(
    conn: &mut PgConnection,
    op: &Operation,
    options: MoveOptions,
    max_hops: u8,
    max_nodes: usize,
    locked: &'l LockedMove,
) -> AppResult<CheckedMove<'l>> {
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
    let replacement =
        replaced_destination(conn, &mut access, source, destination, found, options).await?;
    let rows = subtree(conn, op.tenant, &source.physical, max_nodes).await?;
    let replaced = replacement.as_ref().map(|replacement| replacement.replaced);
    let folder_carrier =
        destination_folder_carrier(conn, op.tenant, destination, replaced, max_hops).await?;
    let inner_carriers: Vec<CarrierId> = rows
        .iter()
        .filter(|row| row.is_carrier())
        .map(|row| row.carrier_id)
        .collect();
    let keeping = replacement.as_ref().filter(|new| new.keeps_acl());
    access
        .check_subtree_removable(conn, &source.physical, &rows, max_hops)
        .await?;
    check_destination_folder_writable(
        conn,
        &mut access,
        &rows,
        &inner_carriers,
        folder_carrier,
        keeping.is_some(),
    )
    .await?;
    check_rebased_lengths(&rows, &source.physical, &destination.physical)
        .map_err(|error| error.at(to))?;
    let rebase = Rebase {
        source: &source.physical,
        destination: &destination.physical,
        inner_carriers,
        destination_carrier: keeping.map_or(folder_carrier, |new| new.moved.id.as_carrier()),
    };
    Ok(CheckedMove {
        rows,
        rebase,
        replacement,
    })
}

/// The move once both paths are locked: its checks, then the replaced file's delete, the
/// rebase, its audit rows and the keyed answer.
async fn move_locked(
    conn: &mut PgConnection,
    op: &Operation,
    options: MoveOptions,
    max_hops: u8,
    max_nodes: usize,
    settings: &WriteSettings,
    locked: &LockedMove,
) -> AppResult<MoveResponse> {
    let CheckedMove {
        rows,
        rebase,
        replacement,
    } = check_move(conn, op, options, max_hops, max_nodes, locked).await?;
    let LockedMove {
        source,
        destination,
    } = locked;

    // Before the delete, which removes the replaced file's entries (`ON DELETE CASCADE`).
    let move_ctx = match &replacement {
        Some(new) if new.keeps_acl() => {
            keep_replaced_acl(conn, op, &source.physical, new.moved, new.replaced).await?
        }
        _ => op.ctx.clone(),
    };
    let replaced = match &replacement {
        Some(Replacement {
            replaced, locked, ..
        }) => {
            let deleted =
                delete_file_rows(conn, op.tenant, &op.ctx, replaced, &destination.physical).await?;
            Some(ReplacedFile {
                node: replaced,
                locked,
                deleted,
            })
        }
        None => None,
    };
    let written = apply_rebase(conn, op.tenant, &rebase, &op.ctx.principal).await?;
    reject_link_inside_its_target(conn, op.tenant, destination).await?;
    let changes = record_moves(conn, op.tenant, &move_ctx, &rows, &rebase).await?;
    let history = MoveHistory {
        source,
        destination,
        rows: &rows,
        rebase: &rebase,
        written: &written,
        changes: &changes,
        replaced: replaced.as_ref(),
    };
    record_move_history(conn, op.tenant, &history).await?;
    let response = MoveResponse {
        from: source.requested.clone(),
        to: destination.requested.clone(),
        moved: rows.len() as u64,
    };
    remember_move(
        conn,
        op.tenant,
        &op.ctx,
        &response,
        settings.idempotency_retention,
    )
    .await?;
    Ok(response)
}

/// Gives `moved` the entries of `replaced`, so that a save by rename does not change who can
/// read or write the path. When `moved` had its own ACL, which this replaces, that change is
/// audited at `source`, its path before the move. Returns the context of the `move` row.
async fn keep_replaced_acl(
    conn: &mut PgConnection,
    op: &Operation,
    source: &FsPath,
    moved: &NodeRow,
    replaced: &NodeRow,
) -> AppResult<RequestContext> {
    copy_entries(
        conn,
        op.tenant,
        replaced.id.as_carrier(),
        moved.id.as_carrier(),
    )
    .await?;
    if moved.is_carrier() {
        audit_entries_replaced(conn, op.tenant, &op.ctx, moved.id, source).await?;
    }
    op.ctx.with_audit_fields(&KeptAclFields {
        acl_kept_from: replaced.id,
    })
}

/// The context of a `move` row whose file took over a replaced file's ACL.
#[derive(Serialize)]
struct KeptAclFields {
    acl_kept_from: NodeId,
}

impl AuditFields for KeptAclFields {}

/// The file a move replaced, as it was row-locked and deleted.
struct ReplacedFile<'a> {
    node: &'a NodeRow,
    locked: &'a LockedFile,
    deleted: DeletedRows,
}

/// A move as its history step needs it, once every row is written and audited.
struct MoveHistory<'a> {
    source: &'a Resolved,
    destination: &'a Resolved,
    rows: &'a [SubtreeRow],
    rebase: &'a Rebase<'a>,
    /// Each moved row's newest version, read under its row lock.
    written: &'a HashMap<NodeId, WrittenRow>,
    /// Each moved node's `move` change.
    changes: &'a HashMap<NodeId, ChangeId>,
    replaced: Option<&'a ReplacedFile<'a>>,
}

/// A move version to record: the moved file (its index in the subtree rows), the policy it
/// takes, and whether it ends at its start (a move out).
struct PlannedMove {
    row: usize,
    policy: HistoryPolicy,
    ends_at_start: bool,
}

/// The history statements of a move (spec 5), after its node writes and change rows, in the
/// lock order: the folder locks, then one statement for the versions (a move version per
/// moved file whose source or destination is versioned now, with a copy of its content from
/// its row, which the move holds, and a replaced file's delete version), one for the end of
/// the newest version of each moved file versioned on neither side and of a replaced file's
/// outside history, one for the folders on both sides, and last the queueing of the replaced
/// file's chunk ids. Each path's policy is evaluated with the anchors the move takes along.
async fn record_move_history(
    conn: &mut PgConnection,
    tenant: TenantId,
    history: &MoveHistory<'_>,
) -> AppResult<()> {
    let MoveHistory {
        source,
        destination,
        rows,
        rebase,
        written,
        changes,
        replaced,
    } = *history;
    let before = source.policies.with(subtree_anchors(rows, None));
    let after = destination.policies.with(subtree_anchors(
        rows,
        Some((rebase.source, rebase.destination)),
    ));
    let new_paths: Vec<FsPath> = rows
        .iter()
        .map(|row| row.path.rebase(rebase.source, rebase.destination))
        .collect();

    let planned: Vec<PlannedMove> = rows
        .iter()
        .zip(&new_paths)
        .enumerate()
        .filter(|(_, (row, _))| row.kind == NodeKind::File)
        .filter_map(|(index, (row, new_path))| {
            let (policy, ends_at_start) = match (after.at(new_path), before.at(&row.path)) {
                (Some(policy), _) => (policy, false),
                (None, Some(policy)) => (policy, true),
                (None, None) => return None,
            };
            Some(PlannedMove {
                row: index,
                policy,
                ends_at_start,
            })
        })
        .collect();
    let mut history = HistoryWrites::default();
    // A file versioned on neither side whose newest version is still current (history was
    // turned off since): its state no longer holds at its path, so that version ends here.
    for (row, new_path) in rows.iter().zip(&new_paths) {
        if row.kind != NodeKind::File
            || after.at(new_path).is_some()
            || before.at(&row.path).is_some()
        {
            continue;
        }
        let newest = written
            .get(&row.id)
            .ok_or_else(|| AppError::internal("a moved file was not written"))?
            .history_change_id;
        let ending = *changes
            .get(&row.id)
            .ok_or_else(|| AppError::internal("a moved file has no change"))?;
        history.end(row.id, newest, ending);
    }
    history.versions.reserve(planned.len() + 1);
    for plan in &planned {
        let row = &rows[plan.row];
        let moved = written
            .get(&row.id)
            .ok_or_else(|| AppError::internal("a moved file was not written"))?;
        let change_id = *changes
            .get(&row.id)
            .ok_or_else(|| AppError::internal("a moved file has no change"))?;
        history.versions.push(NewVersion {
            change_id,
            node_id: row.id,
            path: &new_paths[plan.row],
            kind: VersionKind::Move,
            hash: row.content_hash,
            size: row.size_bytes,
            policy: &plan.policy,
            ends_at_start: plan.ends_at_start,
            previous: moved.history_change_id,
        });
    }
    if let Some(replaced) = replaced {
        history.delete(
            replaced.deleted.change_id,
            replaced.node.id,
            &destination.physical,
            destination.history.as_ref(),
            replaced.locked.history_change_id,
        );
    }

    let mut folders = AffectedFolders::default();
    let old_paths: Vec<&FsPath> = rows
        .iter()
        .map(|row| &row.path)
        .chain([&source.physical])
        .collect();
    folders.add(&before, &old_paths);
    let moved_paths: Vec<&FsPath> = new_paths.iter().chain([&destination.physical]).collect();
    folders.add(&after, &moved_paths);
    if let Some(replaced) = replaced {
        folders
            .add_removed_links(conn, tenant, &replaced.deleted.link_paths())
            .await?;
    }
    let folders = folders.into_vec();

    lock_folders(conn, tenant, &folders).await?;
    history.record(conn, tenant).await?;
    let removed = removed_anchors(rows);
    if let Some(last) = changes
        .values()
        .copied()
        .chain(replaced.map(|replaced| replaced.deleted.change_id))
        .max()
    {
        update_folders(conn, tenant, last, &folders, FolderEnds::Chain(&removed)).await?;
    }
    let dropped = replaced
        .and_then(|replaced| replaced.locked.chunk_ids.as_deref())
        .unwrap_or_default();
    queue_dropped(conn, tenant, dropped).await
}

/// The file the move replaces, row-locked: only a visible file, under `overwrite`, when the
/// source is a file too, and with write access to it. The destination precondition is checked
/// either way.
async fn replaced_destination<'r>(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    source: &'r Resolved,
    destination: &'r Resolved,
    found: Destination<'r>,
    options: MoveOptions,
) -> AppResult<Option<Replacement<'r>>> {
    let to = &destination.requested;
    let moved_file = source
        .node
        .as_ref()
        .filter(|node| node.kind == NodeKind::File);
    match (found, moved_file) {
        (Destination::Free, _) => {
            options
                .target_precondition
                .check_destination(None)
                .map_err(|error| error.at(to))?;
            Ok(None)
        }
        (Destination::File(file), Some(moved)) if options.overwrite => {
            access.check(conn, destination, Need::Write).await?;
            let locked = locked_file(conn, access.tenant, file.id).await?;
            options
                .target_precondition
                .check_destination(Some((file.id, locked.version)))
                .map_err(|error| error.at(to))?;
            Ok(Some(Replacement {
                moved,
                replaced: file,
                locked,
            }))
        }
        (Destination::File(_) | Destination::Occupied, _) => Err(AppError::already_exists(to)),
    }
}

/// The carrier that governs the destination's folder. `destination.carrier_id` is that one
/// unless the replaced file has its own ACL.
async fn destination_folder_carrier(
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
    use mindmount_proto::error::ErrorCode;
    use mindmount_proto::ids::NodeId;
    use mindmount_proto::path::MAX_SEGMENT_BYTES;
    use uuid::Uuid;

    use super::*;
    use crate::store::node::HistoryFlag;

    fn row(path: FsPath) -> SubtreeRow {
        SubtreeRow {
            id: NodeId::new(Uuid::nil()),
            path,
            kind: NodeKind::File,
            carrier_id: CarrierId::new(Uuid::nil()),
            content_hash: None,
            size_bytes: None,
            history: HistoryFlag::Inherit {
                since: None,
                until: None,
            },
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

    #[test]
    fn a_rebase_may_reach_the_depth_limit_but_not_pass_it() {
        let deep =
            |depth: usize| FsPath::parse(&format!("/{}", vec!["d"; depth].join("/"))).unwrap();
        // "/d" -> "/d/d" adds one segment to every moved path.
        let (source, destination) = (deep(1), deep(2));
        let at_limit = row(deep(MAX_PATH_DEPTH - 1));
        let over = row(deep(MAX_PATH_DEPTH));
        assert!(check_rebased_lengths(&[at_limit], &source, &destination).is_ok());
        let error = check_rebased_lengths(&[over], &source, &destination).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidPath);
    }
}
