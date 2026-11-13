//! Folder restore (spec 9, "Folder"): a folder written back to its point-in-time view in one
//! transaction, all or nothing. Inside folders versioned now, changed files are written back,
//! deleted and moved-out files return and files the view does not have are deleted (each has
//! a version, so nothing without one goes); in a folder not versioned now a file only returns
//! to a free path. A link, an anchor, a folder or a file that may not be replaced on a path
//! the view needs refuses the whole restore. Links and anchors are never touched. Content is
//! reused (a version's key gains a reference, or its inline bytes are copied), so no S3 call
//! runs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;
use std::time::Duration;

use mindmount_proto::api::{RestoreRequest, RestoreResponse};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{CarrierId, ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use sqlx::PgConnection;

use super::RestoreAuditFields;
use crate::app::AppState;
use crate::blobs::BlobKey;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::access::{Access, Readable, check_requested_path, paths_allow};
use crate::store::at::{self, ViewFile, no_history};
use crate::store::files::{DeletedFile, delete_file_locked};
use crate::store::folder_versions::{AffectedFolders, FolderEnds, lock_folders, update_folders};
use crate::store::history_policy::{ChainPolicies, PolicyAnchor};
use crate::store::ids::TenantId;
use crate::store::locking::{LockPath, Locked, with_locked_retry};
use crate::store::media::guess_media_type;
use crate::store::node::{LockedFile, NodeRow, has_descendants, select_nodes};
use crate::store::object_queue::lock_keys;
use crate::store::operation::Operation;
use crate::store::preconditions::Precondition;
use crate::store::resolver::{FollowFinal, Resolved};
use crate::store::sql_count;
use crate::store::subtree::in_subtree;
use crate::store::write::{
    Locks, WriteContent, WriteKind, WriteRequest, WriteSettings, write_locked,
};

/// What one folder restore may hold in its transaction.
#[derive(Debug, Clone, Copy)]
struct FolderLimits {
    /// Files written, returned and deleted (`limits.history.max_restore_files`).
    max_files: usize,
    /// Files in the view, and nodes under the folder now (`limits.max_subtree_nodes`).
    max_nodes: usize,
}

/// Restores the folder at `folder` (a link at the path is followed) to its point-in-time view
/// at moment `n`, under an exclusive path lock on the folder and shared ones on its
/// ancestors. `to`, `overwrite` and `if_match` are for a file (refused once a folder was
/// found there); `if_unchanged_since` refuses when any change under the folder came after it.
pub async fn restore_folder(
    state: &AppState,
    op: &Operation,
    folder: &FsPath,
    n: ChangeId,
    req: &RestoreRequest,
) -> AppResult<RestoreResponse> {
    let limits = FolderLimits {
        max_files: state.config.limits.history.max_restore_files,
        max_nodes: state.config.limits.listing.max_subtree_nodes,
    };
    let delete_grace = WriteSettings::from_config(&state.config).delete_grace;
    let target = LockPath {
        path: folder,
        follow: FollowFinal::Yes,
    };
    with_locked_retry(
        state,
        op.tenant,
        target,
        "the restore",
        |Locked { tx, resolved, .. }| {
            Box::pin(restore_locked(
                tx,
                op,
                resolved,
                n,
                req,
                limits,
                delete_grace,
            ))
        },
    )
    .await
}

/// The restore under the folder's path locks: the access and period checks, the view and the
/// folder now, the plan, then the locks in the lock order and the writes.
async fn restore_locked(
    conn: &mut PgConnection,
    op: &Operation,
    folder: &Resolved,
    n: ChangeId,
    req: &RestoreRequest,
    limits: FolderLimits,
    delete_grace: Duration,
) -> AppResult<RestoreResponse> {
    let tenant = op.tenant;
    let shown = &folder.requested;
    let mut access = op.access();
    access.check_route(conn, folder).await?;
    let readable = access.readable(conn).await?;
    // Nothing there now and no folder row then: nothing to restore, before any refusal of
    // the moment.
    let was_folder = at::folder_at(conn, tenant, &folder.physical, n).await?;
    // A file at the path now that no version answers for then is not a folder.
    let is_folder = match &folder.node {
        Some(node) => node.kind == NodeKind::Dir,
        None => has_descendants(conn, tenant, &folder.physical).await?,
    };
    if (!was_folder && !is_folder) || !at::folder_shown(conn, tenant, folder, &readable).await? {
        return Err(no_history(shown));
    }
    at::check_view_period(conn, tenant, folder, n, &readable).await?;
    let view = at::view_all(conn, tenant, folder, n, &readable, limits.max_nodes).await?;
    if view.is_empty() && !was_folder {
        return Err(no_history(shown));
    }
    if req.to.is_some() || req.overwrite || req.if_match.is_some() {
        return Err(AppError::invalid_request(
            "to, overwrite and if_match are for a file; a folder restore takes none of them",
        ));
    }
    if let Some(since) = req.if_unchanged_since
        && changed_since(conn, tenant, &folder.physical, since).await?
    {
        return Err(AppError::version_conflict(format!(
            "{shown} changed after change {since}"
        )));
    }
    let live = live_below(conn, tenant, folder, limits.max_nodes).await?;
    let (plan, taken) = Plan::new(op, folder, &view, &live, &readable)?;
    plan.check_writable(conn, op, &mut access).await?;
    taken.refuse()?;
    plan.check_size(limits.max_files)?;
    plan.run(conn, op, &readable, delete_grace).await
}

/// What the restore does, decided from the view and the folder now before any lock beyond
/// the path locks.
struct Plan<'a> {
    folder: &'a Resolved,
    /// The policies of the folder's chain and of the anchors under it.
    policies: ChainPolicies,
    /// Files the caller sees, in folders versioned now, at paths the view does not have.
    deletes: Vec<&'a NodeRow>,
    /// Files whose content differs from the view, in folders versioned now.
    writes: Vec<(&'a ViewFile, &'a NodeRow)>,
    /// Files whose path is free once the deletes ran, with the carrier there.
    returns: Vec<(&'a ViewFile, CarrierId)>,
}

impl<'a> Plan<'a> {
    /// Compares the view with the folder now, with the paths the view needs that are taken:
    /// those that hold a link, an anchor, a file it may not replace (in a folder not versioned
    /// now, or one the caller cannot see), that have an entry below them that stays, or that
    /// lie under a file or a link that stays. Any of them refuses the whole restore
    /// (`Taken::refuse`), after the write access check.
    fn new(
        op: &Operation,
        folder: &'a Resolved,
        view: &'a [ViewFile],
        live: &'a [NodeRow],
        readable: &Readable,
    ) -> AppResult<(Self, Taken)> {
        let anchors = live
            .iter()
            .filter(|node| node.kind == NodeKind::Dir && node.history.is_set())
            .map(|node| PolicyAnchor {
                path: node.path.clone(),
                id: node.id,
                flag: node.history,
            });
        let policies = folder.policies.with(anchors);
        let versioned = |path: &FsPath| policies.at(path).is_some();
        let sees = |node: &NodeRow| {
            readable.allows(node.carrier_id) && paths_allow(&op.caller, &[&node.path])
        };
        let by_path: BTreeMap<&str, &NodeRow> =
            live.iter().map(|node| (node.path.as_str(), node)).collect();
        let in_view: HashSet<&str> = view.iter().map(|file| file.path.as_str()).collect();

        let deletes: Vec<&NodeRow> = live
            .iter()
            .filter(|node| {
                node.kind == NodeKind::File
                    && !in_view.contains(node.path.as_str())
                    && versioned(&node.path)
                    && sees(node)
            })
            .collect();
        let deleted: HashSet<NodeId> = deletes.iter().map(|node| node.id).collect();
        let stays = |node: &&NodeRow| !deleted.contains(&node.id);

        let mut taken = Taken::default();
        if !view.is_empty()
            && let Some(node) = folder
                .node
                .as_ref()
                .filter(|node| node.kind != NodeKind::Dir)
        {
            taken.add(&folder.requested, sees(node));
        }
        let mut writes = Vec::new();
        let mut returns = Vec::new();
        for file in view {
            let shown = shown_at(folder, &file.path)?;
            if let Some(node) = by_path.get(file.path.as_str()) {
                match node.kind {
                    NodeKind::File if !sees(node) => taken.add(&shown, false),
                    NodeKind::File if node.content_sha256 == file.content_sha256 => {}
                    NodeKind::File if versioned(&file.path) => writes.push((file, *node)),
                    _ => taken.add(&shown, sees(node)),
                }
                continue;
            }
            let (lower, upper) = file.path.descendant_bounds();
            let below = by_path
                .range::<str, _>((
                    Bound::Excluded(lower.as_str()),
                    Bound::Excluded(upper.as_str()),
                ))
                .map(|(_, node)| *node)
                .find(stays);
            let above: Vec<&NodeRow> = file
                .path
                .ancestors()
                .iter()
                .filter(|path| **path != folder.physical)
                .filter_map(|path| by_path.get(path.as_str()).copied())
                .filter(stays)
                .collect();
            let blocking = below.or_else(|| {
                above
                    .iter()
                    .copied()
                    .find(|node| node.kind != NodeKind::Dir)
            });
            if let Some(node) = blocking {
                taken.add(&shown, sees(node));
                continue;
            }
            // `ancestors` runs from the root down, so the last anchor is the deepest.
            let carrier = above
                .last()
                .map_or(folder.carrier_id, |node| node.carrier_id);
            returns.push((file, carrier));
        }
        let plan = Self {
            folder,
            policies,
            deletes,
            writes,
            returns,
        };
        Ok((plan, taken))
    }

    fn touched(&self) -> usize {
        self.deletes.len() + self.writes.len() + self.returns.len()
    }

    /// At most `max_files` files written, returned and deleted.
    fn check_size(&self, max_files: usize) -> AppResult<()> {
        let touched = self.touched();
        if touched <= max_files {
            return Ok(());
        }
        Err(AppError::too_large(format!(
            "restoring {} would write, return or delete {touched} files, more than \
             {max_files}; restore each subfolder on its own",
            self.folder.requested
        )))
    }

    /// The caller must write every carrier the restore touches, and every path it writes
    /// must lie inside the token's paths.
    async fn check_writable(
        &self,
        conn: &mut PgConnection,
        op: &Operation,
        access: &mut Access<'_>,
    ) -> AppResult<()> {
        let mut carriers: HashSet<CarrierId> = HashSet::new();
        carriers.extend(self.deletes.iter().map(|node| node.carrier_id));
        carriers.extend(self.writes.iter().map(|(_, node)| node.carrier_id));
        carriers.extend(self.returns.iter().map(|(_, carrier)| *carrier));
        for carrier in carriers {
            let perm = access.perm(conn, carrier).await?;
            if !perm.read || !perm.write {
                return Err(AppError::forbidden("part of the folder is not writable"));
            }
        }
        for (file, _) in &self.returns {
            check_requested_path(&op.caller, &shown_at(self.folder, &file.path)?)?;
        }
        Ok(())
    }

    /// Locks, in the lock order, every row, version, folder and key the files need, then
    /// deletes, writes and returns them (none takes a lock again) and updates the folder
    /// rows once. A file to delete that a link targets refuses the restore: the delete would
    /// remove the link, and a restore never touches links.
    async fn run(
        self,
        conn: &mut PgConnection,
        op: &Operation,
        readable: &Readable,
        delete_grace: Duration,
    ) -> AppResult<RestoreResponse> {
        let tenant = op.tenant;
        let deleted: HashSet<NodeId> = self.deletes.iter().map(|node| node.id).collect();
        // The sources too, live ones elsewhere included: a save or move of a source holds its
        // row and its key lock and then changes its newest version, which this restore holds
        // `FOR SHARE` while it waits for the key lock (the file restore's deadlock).
        let mut row_ids: Vec<NodeId> = deleted.iter().copied().collect();
        for (file, node) in &self.writes {
            row_ids.extend([node.id, file.node_id]);
        }
        row_ids.extend(self.returns.iter().map(|(file, _)| file.node_id));
        row_ids.sort();
        row_ids.dedup();
        let rows = lock_rows(conn, tenant, &row_ids).await?;
        refuse_incoming_links(conn, op, &deleted, readable).await?;

        let sources: Vec<ChangeId> = self
            .writes
            .iter()
            .map(|(file, _)| file.change_id)
            .chain(self.returns.iter().map(|(file, _)| file.change_id))
            .collect();
        let reused = lock_source_versions(conn, tenant, &sources).await?;

        let mut affected = AffectedFolders::default();
        let created_or_removed: Vec<&FsPath> = self
            .deletes
            .iter()
            .map(|node| &node.path)
            .chain(self.returns.iter().map(|(file, _)| &file.path))
            .collect();
        affected.add(&self.policies, &created_or_removed);
        let folders = affected.into_vec();
        let folder_paths: Vec<&FsPath> = folders.iter().map(|folder| &folder.path).collect();
        lock_folders(conn, tenant, &folder_paths).await?;

        let replaced = self
            .deletes
            .iter()
            .map(|node| node.id)
            .chain(self.writes.iter().map(|(_, node)| node.id))
            .filter_map(|id| rows.get(&id).and_then(|row| row.object_key.as_ref()));
        let keys: Vec<&BlobKey> = reused.iter().chain(replaced).collect();
        lock_keys(conn, tenant, &keys).await?;

        let mut answer = RestoreResponse::default();
        let mut last_change: Option<ChangeId> = None;
        for node in &self.deletes {
            let resolved = self.resolved_at(&node.path, Some((*node).clone()), node.carrier_id)?;
            let locked = rows
                .get(&node.id)
                .ok_or_else(|| AppError::internal("a file the restore deletes was not locked"))?;
            let file = DeletedFile {
                node,
                resolved: &resolved,
                locked,
            };
            let change =
                delete_file_locked(conn, tenant, &op.ctx, &file, delete_grace, Locks::Held).await?;
            last_change = last_change.max(Some(change));
            answer.deleted.push(resolved.requested);
        }
        for (file, node) in &self.writes {
            let resolved = self.resolved_at(&file.path, Some((*node).clone()), node.carrier_id)?;
            let change = restore_one(conn, op, file, &resolved, None, delete_grace).await?;
            last_change = last_change.max(Some(change));
            answer.written.push(resolved.requested);
        }
        for (file, carrier) in &self.returns {
            let resolved = self.resolved_at(&file.path, None, *carrier)?;
            // A source gone now, or one this restore deleted (a file moved inside the
            // folder), comes back as itself; a live one elsewhere is copied.
            let undelete = !rows.contains_key(&file.node_id) || deleted.contains(&file.node_id);
            let reinsert = undelete.then_some(file.node_id);
            let change = restore_one(conn, op, file, &resolved, reinsert, delete_grace).await?;
            last_change = last_change.max(Some(change));
            answer.returned.push(resolved.requested);
        }
        if let Some(change) = last_change {
            update_folders(conn, tenant, change, &folders, FolderEnds::NONE_REMOVED).await?;
        }
        answer.written.sort();
        answer.returned.sort();
        answer.deleted.sort();
        Ok(answer)
    }

    /// The route to a file of the folder at `physical`, as a single-file write would resolve
    /// it, from what the restore read under its path locks.
    fn resolved_at(
        &self,
        physical: &FsPath,
        node: Option<NodeRow>,
        carrier_id: CarrierId,
    ) -> AppResult<Resolved> {
        Ok(Resolved {
            requested: shown_at(self.folder, physical)?,
            physical: physical.clone(),
            node,
            carrier_id,
            traversed_links: self.folder.traversed_links.clone(),
            history: self.policies.at(physical),
            policies: self.policies.clone(),
        })
    }
}

/// Writes `file`'s version back at `resolved` as a `restore` change naming its source, under
/// the locks the folder restore holds. Returns its change.
async fn restore_one(
    conn: &mut PgConnection,
    op: &Operation,
    file: &ViewFile,
    resolved: &Resolved,
    reinsert_node: Option<NodeId>,
    delete_grace: Duration,
) -> AppResult<ChangeId> {
    let fields = RestoreAuditFields {
        source_node_id: file.node_id,
        source_change_id: file.change_id,
    };
    let op = Operation {
        ctx: op.ctx.with_audit_fields(&fields)?,
        ..op.clone()
    };
    let write = WriteRequest {
        path: &resolved.requested,
        content: WriteContent::FromVersion(file.change_id),
        media_type: resolved
            .node
            .is_none()
            .then(|| guess_media_type(&resolved.physical))
            .flatten(),
        metadata: None,
        external_key: None,
        precondition: Precondition::None,
        kind: WriteKind::Restore,
        reinsert_node,
    };
    let outcome = write_locked(conn, &op, &write, resolved, delete_grace, Locks::Held).await?;
    Ok(outcome.change_id)
}

/// `physical`, a path under the folder, as the caller named the folder.
fn shown_at(folder: &Resolved, physical: &FsPath) -> AppResult<FsPath> {
    physical
        .try_rebase(&folder.physical, &folder.requested)
        .map_err(AppError::invalid_path)
}

/// The paths a folder restore needs that something takes, as the conflict names them.
#[derive(Default)]
struct Taken {
    /// Those whose occupant the caller sees.
    named: Vec<FsPath>,
    any: bool,
}

impl Taken {
    fn add(&mut self, path: &FsPath, visible: bool) {
        self.any = true;
        if visible {
            self.named.push(path.clone());
        }
    }

    /// `already_exists` when any path is taken, naming only the visible ones.
    fn refuse(mut self) -> AppResult<()> {
        if !self.any {
            return Ok(());
        }
        const ADVICE: &str = "restore a file elsewhere with `restore <file> --at … --to \
                              <path>`, or restore each subfolder on its own";
        self.named.sort();
        let message = if self.named.is_empty() {
            format!("the restore needs paths that are taken; {ADVICE}")
        } else {
            let names: Vec<&str> = self.named.iter().map(FsPath::as_str).collect();
            format!(
                "the restore needs paths that are taken: {}; {ADVICE}",
                names.join(", ")
            )
        };
        Err(AppError::new(ErrorCode::AlreadyExists, message))
    }
}

/// Every node strictly under the folder now, in path order; more than `max_nodes` is
/// `too_large`.
async fn live_below(
    conn: &mut PgConnection,
    tenant: TenantId,
    folder: &Resolved,
    max_nodes: usize,
) -> AppResult<Vec<NodeRow>> {
    let (lower, upper) = folder.physical.descendant_bounds();
    let rows: Vec<NodeRow> = sqlx::query_as(sqlx::AssertSqlSafe(select_nodes(
        "n.path > $2 AND n.path < $3 ORDER BY n.path LIMIT $4",
    )))
    .bind(tenant)
    .bind(lower)
    .bind(upper)
    .bind(sql_count(max_nodes.saturating_add(1)))
    .fetch_all(&mut *conn)
    .await
    .db("restore_live_below")?;
    if rows.len() > max_nodes {
        return Err(AppError::too_large(format!(
            "{} holds more than {max_nodes} entries; restore each subfolder on its own",
            folder.requested
        )));
    }
    Ok(rows)
}

/// The first change after `$5` at or under the folder, or away from it (a move out): a walk
/// of the change log from `$5` by id (the primary key), filtered by path, so its cost is
/// bounded by the tenant's changes since then.
pub const FOLDER_CHANGED_SINCE_SQL: &str = concat!(
    "SELECT id FROM changes WHERE tenant_id = $1 AND id > $5 AND (",
    in_subtree!("path"),
    " OR ",
    in_subtree!("old_path"),
    ") ORDER BY id LIMIT 1"
);

async fn changed_since(
    conn: &mut PgConnection,
    tenant: TenantId,
    folder: &FsPath,
    since: ChangeId,
) -> AppResult<bool> {
    let (lower, upper) = folder.descendant_bounds();
    let first: Option<ChangeId> = sqlx::query_scalar(FOLDER_CHANGED_SINCE_SQL)
        .bind(tenant)
        .bind(folder.as_str())
        .bind(lower)
        .bind(upper)
        .bind(since)
        .fetch_optional(&mut *conn)
        .await
        .db("restore_folder_changed_since")?;
    Ok(first.is_some())
}

/// A node row a folder restore locked.
#[derive(sqlx::FromRow)]
struct LockedRow {
    id: NodeId,
    #[sqlx(flatten)]
    file: LockedFile,
}

/// Locks the rows of the files a folder restore writes or deletes and of the sources of the
/// files it returns, `FOR UPDATE`, in node-id order, in one statement (the sort runs below the
/// lock, so the rows are locked in that order). A source with no row is gone.
const LOCK_ROWS_SQL: &str = "SELECT id, version, object_key, history_change_id FROM nodes
     WHERE tenant_id = $1 AND id = ANY($2) ORDER BY id FOR UPDATE";

async fn lock_rows(
    conn: &mut PgConnection,
    tenant: TenantId,
    ids: &[NodeId],
) -> AppResult<HashMap<NodeId, LockedFile>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<LockedRow> = sqlx::query_as(LOCK_ROWS_SQL)
        .bind(tenant)
        .bind(ids)
        .fetch_all(&mut *conn)
        .await
        .db("restore_lock_rows")?;
    Ok(rows.into_iter().map(|row| (row.id, row.file)).collect())
}

/// Locks the source versions `FOR SHARE`, in change order, in one statement, so expiry skips
/// them and purge waits while the restore adds references to their keys.
const LOCK_SOURCE_VERSIONS_SQL: &str = "SELECT change_id, object_key FROM versions
     WHERE tenant_id = $1 AND change_id = ANY($2) AND kind <> 'delete'
     ORDER BY change_id FOR SHARE";

/// The source versions' keys, once they are locked; a version gone meanwhile (expired or
/// purged) is `not_found`.
async fn lock_source_versions(
    conn: &mut PgConnection,
    tenant: TenantId,
    changes: &[ChangeId],
) -> AppResult<Vec<BlobKey>> {
    if changes.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(ChangeId, Option<BlobKey>)> = sqlx::query_as(LOCK_SOURCE_VERSIONS_SQL)
        .bind(tenant)
        .bind(changes)
        .fetch_all(&mut *conn)
        .await
        .db("restore_lock_source_versions")?;
    if rows.len() < changes.len() {
        return Err(AppError::new(
            ErrorCode::NotFound,
            "a version to restore is gone (its window passed or it was purged)",
        ));
    }
    Ok(rows.into_iter().filter_map(|(_, key)| key).collect())
}

/// The links that target `$2`, read after the targets' rows are locked (a new link takes
/// its target's row `FOR KEY SHARE`, so none can appear meanwhile).
const LINKS_TO_SQL: &str = "SELECT path, acl_node_id FROM nodes
     WHERE tenant_id = $1 AND target_id = ANY($2) ORDER BY path";

/// Refuses (`already_exists`) when a link targets a file the restore would delete, naming
/// only the links the caller sees.
async fn refuse_incoming_links(
    conn: &mut PgConnection,
    op: &Operation,
    files: &HashSet<NodeId>,
    readable: &Readable,
) -> AppResult<()> {
    if files.is_empty() {
        return Ok(());
    }
    let ids: Vec<NodeId> = files.iter().copied().collect();
    let links: Vec<(FsPath, CarrierId)> = sqlx::query_as(LINKS_TO_SQL)
        .bind(op.tenant)
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await
        .db("restore_links_to")?;
    if links.is_empty() {
        return Ok(());
    }
    const ADVICE: &str = "remove or retarget them first, or restore each subfolder on its own";
    let named: Vec<&str> = links
        .iter()
        .filter(|(path, carrier)| readable.allows(*carrier) && paths_allow(&op.caller, &[path]))
        .map(|(path, _)| path.as_str())
        .collect();
    let message = if named.is_empty() {
        format!("links target files the restore would delete; {ADVICE}")
    } else {
        format!(
            "links target files the restore would delete: {}; {ADVICE}",
            named.join(", ")
        )
    };
    Err(AppError::new(ErrorCode::AlreadyExists, message))
}
