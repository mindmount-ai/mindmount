use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use agent_fs_proto::api::{TreeEntry, TreeResponse, TruncatedReason};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::NodeKind;
use sqlx::PgConnection;
use uuid::Uuid;

use super::listing::{ChildNode, VisibleChild, list_children, visible_children};
use super::search::{limit_statement_time, open_search_root, ran_out_of_time};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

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
    tenant: Uuid,
    caller: &Caller,
    path: &FsPath,
    depth: u32,
    per_dir: usize,
    limit: usize,
) -> AppResult<TreeResponse> {
    caller.require_read()?;
    let limits = &state.config.limits;
    let deadline = Instant::now() + Duration::from_millis(limits.search_time_budget_ms);
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let root = open_search_root(&mut tx, tenant, caller, path, limits.max_link_hops).await?;
    let readable = root.readable.as_deref();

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
        let listing = list_folder(
            &mut tx, tenant, caller, &folder, readable, per_dir, deadline,
        )
        .await?;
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
                .map_err(|_| AppError::internal("invalid stored path"))?;
            let entry = |kind, implicit, link_target, size_bytes| TreeEntry {
                path: shown.clone(),
                kind,
                implicit,
                depth: folder.level,
                link_target,
                size_bytes,
            };
            let descend = folder.level < depth;
            let next = match child.node {
                ChildNode::Implicit { .. } => {
                    entries.push(entry(NodeKind::Dir, true, None, None));
                    Some(physical)
                }
                ChildNode::Node(row) => {
                    entries.push(entry(row.kind(), false, None, row.size_bytes));
                    (row.kind == "dir").then_some(physical)
                }
                ChildNode::Link {
                    row,
                    target_path,
                    target_kind,
                    ..
                } => {
                    entries.push(entry(
                        NodeKind::Link,
                        false,
                        Some(target_path.clone()),
                        None,
                    ));
                    let traversable = row.traverse == Some(true) && target_kind == "dir";
                    (traversable && descend && visited.insert(target_path.clone()))
                        .then_some(target_path)
                }
            };
            if let Some(physical) = next.filter(|_| descend) {
                queue.push_back(Folder {
                    physical,
                    shown,
                    level: folder.level + 1,
                });
            }
        }
    }
    tx.rollback().await?;
    Ok(TreeResponse {
        entries,
        more,
        complete: reason.is_none(),
        truncated_reason: reason,
    })
}

/// The folder's listing within the time budget: `None` once it has run out.
async fn list_folder(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    folder: &Folder,
    readable: Option<&[Uuid]>,
    per_dir: usize,
    deadline: Instant,
) -> AppResult<Option<FolderListing>> {
    if !limit_statement_time(conn, deadline).await? {
        return Ok(None);
    }
    match visible_listing(conn, tenant, caller, &folder.physical, readable, per_dir).await {
        Ok(listing) => Ok(Some(listing)),
        Err(error) if ran_out_of_time(&error, deadline) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn visible_listing(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    folder: &FsPath,
    readable: Option<&[Uuid]>,
    per_dir: usize,
) -> AppResult<FolderListing> {
    let mut children = list_children(conn, tenant, folder, readable, None, per_dir).await?;
    let cut = children.len() > per_dir;
    children.truncate(per_dir);
    let children = visible_children(conn, tenant, caller, folder, &children, readable).await?;
    Ok(FolderListing { children, cut })
}
