use std::collections::{BTreeSet, HashMap};

use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::NodeKind;
use sqlx::PgConnection;
use uuid::Uuid;

use super::node::{NODE_COLUMNS, NODE_FROM, NodeRow, SnapshotPolicy};
use crate::error::{AppError, AppResult, Obstruction};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowFinal {
    Yes,
    No,
}

#[derive(Debug, Clone)]
pub struct TraversedLink {
    pub link_path: FsPath,
    pub link_carrier: Uuid,
}

#[derive(Debug, Clone)]
pub struct Resolved {
    pub requested: FsPath,
    pub physical: FsPath,
    pub node: Option<NodeRow>,
    pub carrier_id: Uuid,
    pub snapshots: bool,
    pub traversed_links: Vec<TraversedLink>,
}

impl Resolved {
    /// Names the node (its carrier and physical path) that makes a request on this route
    /// fail structurally, so callers who cannot see it get `not_found` instead.
    pub fn obstruction(&self, node_carrier: Uuid, path: FsPath) -> Obstruction {
        route_obstruction(
            &self.requested,
            &self.traversed_links,
            &self.physical,
            node_carrier,
            path,
        )
    }
}

fn route_obstruction(
    requested: &FsPath,
    traversed_links: &[TraversedLink],
    physical: &FsPath,
    node_carrier: Uuid,
    path: FsPath,
) -> Obstruction {
    Obstruction {
        requested: requested.clone(),
        link_carriers: traversed_links
            .iter()
            .map(|link| link.link_carrier)
            .collect(),
        physical: physical.clone(),
        node_carrier,
        path,
        item_index: None,
    }
}

/// The node rows at the paths in `$2`, with their link targets' paths.
pub fn chain_sql() -> String {
    format!("SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND n.path = ANY($2)")
}

/// The rows at `paths`, keyed by path.
async fn rows_at(
    conn: &mut PgConnection,
    tenant: Uuid,
    paths: &[String],
) -> AppResult<HashMap<String, NodeRow>> {
    let rows: Vec<NodeRow> = sqlx::query_as(sqlx::AssertSqlSafe(chain_sql()))
        .bind(tenant)
        .bind(paths)
        .fetch_all(&mut *conn)
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.path.clone(), row))
        .collect())
}

async fn chain_rows(
    conn: &mut PgConnection,
    tenant: Uuid,
    path: &FsPath,
) -> AppResult<HashMap<String, NodeRow>> {
    let chain: Vec<String> = path
        .ancestors_and_self()
        .iter()
        .map(|p| p.as_str().to_owned())
        .collect();
    rows_at(conn, tenant, &chain).await
}

/// The outcome of one hop over the already-loaded rows of a physical path's chain.
enum ChainOutcome {
    /// A link on the way (or at the end, when followed): continue at its target.
    Follow { link: TraversedLink, target: FsPath },
    /// The path's own row, if any, is the caller's to take from the rows.
    Done { carrier_id: Uuid, snapshots: bool },
}

/// One hop of resolution: follow the first link on the way down, reject file ancestors, and
/// otherwise pick the nearest carrier and snapshot policy. A file ancestor's error is
/// obstructed by that file, so callers who cannot see it get `not_found`.
fn evaluate_chain(
    requested: &FsPath,
    physical: &FsPath,
    traversed_links: &[TraversedLink],
    rows: &HashMap<String, NodeRow>,
    follow_final: FollowFinal,
) -> AppResult<ChainOutcome> {
    let chain = physical.ancestors_and_self();
    let last = chain.len() - 1;
    for (depth, step) in chain.iter().enumerate() {
        let Some(row) = rows.get(step.as_str()) else {
            continue;
        };
        let is_final = depth == last;
        match row.kind {
            NodeKind::File if !is_final => {
                return Err(
                    AppError::not_a_directory(requested).obstructed_by(route_obstruction(
                        requested,
                        traversed_links,
                        physical,
                        row.acl_node_id,
                        step.clone(),
                    )),
                );
            }
            NodeKind::Link if !is_final || follow_final == FollowFinal::Yes => {
                let target = row
                    .target
                    .as_ref()
                    .map(|target| target.path.clone())
                    .ok_or_else(|| AppError::not_found(requested))?;
                return Ok(ChainOutcome::Follow {
                    link: TraversedLink {
                        link_path: step.clone(),
                        link_carrier: row.acl_node_id,
                    },
                    target,
                });
            }
            NodeKind::File | NodeKind::Link | NodeKind::Dir => {}
        }
    }

    let deepest = chain
        .iter()
        .rev()
        .find_map(|step| rows.get(step.as_str()))
        .ok_or_else(|| AppError::internal("tenant has no root anchor"))?;
    let snapshots = chain
        .iter()
        .rev()
        .filter_map(|step| rows.get(step.as_str()))
        .find(|row| row.kind == NodeKind::Dir && row.snapshots != SnapshotPolicy::Inherit)
        .is_some_and(|row| row.snapshots == SnapshotPolicy::On);
    Ok(ChainOutcome::Done {
        carrier_id: deepest.acl_node_id,
        snapshots,
    })
}

/// One query per hop: load every ancestor row, follow the first link on the way down,
/// reject file ancestors, and pick the nearest carrier and snapshot policy.
pub async fn resolve(
    conn: &mut PgConnection,
    tenant: Uuid,
    requested: &FsPath,
    follow_final: FollowFinal,
    max_hops: u8,
) -> AppResult<Resolved> {
    let mut physical = requested.clone();
    let mut traversed_links: Vec<TraversedLink> = Vec::new();

    for _ in 0..=max_hops {
        let mut rows = chain_rows(conn, tenant, &physical).await?;
        match evaluate_chain(requested, &physical, &traversed_links, &rows, follow_final)? {
            ChainOutcome::Follow { link, target } => {
                physical = physical
                    .try_rebase(&link.link_path, &target)
                    .map_err(AppError::invalid_path)?;
                traversed_links.push(link);
            }
            ChainOutcome::Done {
                carrier_id,
                snapshots,
            } => {
                return Ok(Resolved {
                    requested: requested.clone(),
                    node: rows.remove(physical.as_str()),
                    physical,
                    carrier_id,
                    snapshots,
                    traversed_links,
                });
            }
        }
    }
    // The loop is reached through the first link, so it is revealed only to callers who
    // can see that link.
    let loop_error = AppError::link_loop(requested);
    Err(match traversed_links.first() {
        Some(first) => loop_error.obstructed_by(route_obstruction(
            requested,
            &traversed_links,
            &physical,
            first.link_carrier,
            first.link_path.clone(),
        )),
        None => loop_error,
    })
}

/// Resolves many paths, following a final link too, with one query for all their chains.
/// Only items that cross a link fall back to `resolve`, which costs one query per hop. An
/// error carries the failing item's index (its obstruction too).
pub async fn resolve_batch(
    conn: &mut PgConnection,
    tenant: Uuid,
    paths: &[FsPath],
    max_hops: u8,
) -> AppResult<Vec<Resolved>> {
    resolve_each(conn, tenant, paths, max_hops)
        .await?
        .into_iter()
        .enumerate()
        .map(|(index, item)| item.map_err(|error| error.with_item_index(index)))
        .collect()
}

/// `resolve_batch` with every item's outcome kept, for batches that report errors per item.
/// The outer error is a failure of the batch itself (a database error), never of one item.
pub async fn resolve_each(
    conn: &mut PgConnection,
    tenant: Uuid,
    paths: &[FsPath],
    max_hops: u8,
) -> AppResult<Vec<AppResult<Resolved>>> {
    let chains: BTreeSet<String> = paths
        .iter()
        .flat_map(FsPath::ancestors_and_self)
        .map(|step| step.as_str().to_owned())
        .collect();
    let chains: Vec<String> = chains.into_iter().collect();
    let rows = rows_at(conn, tenant, &chains).await?;

    let mut resolved = Vec::with_capacity(paths.len());
    for path in paths {
        let item = match evaluate_chain(path, path, &[], &rows, FollowFinal::Yes) {
            Ok(ChainOutcome::Done {
                carrier_id,
                snapshots,
            }) => Ok(Resolved {
                requested: path.clone(),
                physical: path.clone(),
                node: rows.get(path.as_str()).cloned(),
                carrier_id,
                snapshots,
                traversed_links: Vec::new(),
            }),
            Ok(ChainOutcome::Follow { .. }) => {
                match resolve(conn, tenant, path, FollowFinal::Yes, max_hops).await {
                    Err(error) if error.is_system_failure() => return Err(error),
                    outcome => outcome,
                }
            }
            Err(error) => Err(error),
        };
        resolved.push(item);
    }
    Ok(resolved)
}
