use std::collections::{HashSet, VecDeque};
use std::time::Instant;

use agent_fs_proto::api::{TreeEntry, TreeResponse, TruncatedReason};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::NodeKind;
use sqlx::PgConnection;

use super::access::Access;
use super::budget::{BudgetOutcome, limit_statement_time, ran_out_of_time, search_deadline};
use super::listing::{ChildNode, VisibleChild, list_children, visible_children};
use super::search::open_search_root;
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::store::ids::TenantId;

/// A folder waiting to be listed: where its rows are, and the path it is shown at.
struct Folder {
    physical: FsPath,
    shown: FsPath,
    /// The depth of its children.
    level: u32,
}

/// One folder's visible children, and whether `per_dir` cut the listing.
struct FolderListing {
    children: Vec<VisibleChild>,
    cut: bool,
}

/// Walks the folder at `path` breadth-first, `depth` levels deep, each folder's children in
/// name order and at most `per_dir` of them, `limit` entries in all. Children are shown as
/// `list` shows them. A link is a leaf; the walk goes on into its target only when the link
/// is `traverse`, the target is a folder, and the walk has not been there yet.
pub async fn tree(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    path: &FsPath,
    depth: u32,
    per_dir: usize,
    limit: usize,
) -> AppResult<TreeResponse> {
    let limits = &state.config.limits;
    let deadline = search_deadline(&limits.search);
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let mut root =
        open_search_root(&mut tx, tenant, caller, path, limits.links.max_link_hops).await?;

    let mut entries = Vec::new();
    let mut more = Vec::new();
    let mut reason = None;
    let mut visited = HashSet::from([root.resolved.physical.clone()]);
    let mut queue = VecDeque::from([Folder {
        physical: root.resolved.physical.clone(),
        shown: path.clone(),
        level: 1,
    }]);

    'walk: while let Some(folder) = queue.pop_front() {
        let listing = list_folder(&mut tx, &mut root.access, &folder, per_dir, deadline).await?;
        let Some(listing) = listing else {
            reason = Some(TruncatedReason::Time);
            break;
        };
        if listing.cut {
            more.push(folder.shown.clone());
        }
        for child in listing.children {
            if entries.len() == limit {
                reason = Some(TruncatedReason::Limit);
                break 'walk;
            }
            // A virtual path reached through links can outgrow the path limit; it cannot be
            // named, so it is not shown.
            let Ok(shown) = folder.shown.join(&child.name) else {
                continue;
            };
            let physical = folder
                .physical
                .join(&child.name)
                .map_err(|error| AppError::internal_from("parsing a stored path", error))?;
            let (entry, next) = visit_child(&folder, child, shown, physical, depth, &mut visited);
            entries.push(entry);
            queue.extend(next);
        }
    }
    tx.rollback().await?;
    Ok(TreeResponse::new(entries, more, reason))
}

/// One child of `folder` as the tree shows it, and the folder the walk goes into for it, if
/// any: a folder above `depth`, or a `traverse` link's folder target not visited yet.
fn visit_child(
    folder: &Folder,
    child: VisibleChild,
    shown: FsPath,
    physical: FsPath,
    depth: u32,
    visited: &mut HashSet<FsPath>,
) -> (TreeEntry, Option<Folder>) {
    let entry = |kind, implicit, link_target, size_bytes| TreeEntry {
        path: shown.clone(),
        kind,
        implicit,
        depth: folder.level,
        link_target,
        size_bytes,
    };
    let descend = folder.level < depth;
    let (shown_entry, next) = match child.node {
        ChildNode::Implicit { .. } => (entry(NodeKind::Dir, true, None, None), Some(physical)),
        ChildNode::Node(row) => (
            entry(row.kind, false, None, row.size_bytes),
            (row.kind == NodeKind::Dir).then_some(physical),
        ),
        ChildNode::Link { row, target } => {
            let shown_entry = entry(NodeKind::Link, false, Some(target.path.clone()), None);
            let traversable = row.traverse == Some(true) && target.kind == NodeKind::Dir;
            let next = (traversable && descend && visited.insert(target.path.clone()))
                .then_some(target.path);
            (shown_entry, next)
        }
    };
    let next = next.filter(|_| descend).map(|physical| Folder {
        physical,
        shown,
        level: folder.level + 1,
    });
    (shown_entry, next)
}

/// The folder's listing within the time budget: `None` once it has run out.
async fn list_folder(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    folder: &Folder,
    per_dir: usize,
    deadline: Instant,
) -> AppResult<Option<FolderListing>> {
    if limit_statement_time(conn, deadline).await? == BudgetOutcome::Exceeded {
        return Ok(None);
    }
    match visible_listing(conn, access, &folder.physical, per_dir).await {
        Ok(listing) => Ok(Some(listing)),
        Err(error) if ran_out_of_time(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn visible_listing(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    folder: &FsPath,
    per_dir: usize,
) -> AppResult<FolderListing> {
    let readable = access.readable(conn).await?;
    let mut children = list_children(
        conn,
        access.tenant,
        folder,
        readable.as_deref(),
        None,
        per_dir,
    )
    .await?;
    let cut = children.len() > per_dir;
    children.truncate(per_dir);
    let children = visible_children(conn, access, folder, &children).await?;
    Ok(FolderListing { children, cut })
}
