use std::collections::{BTreeSet, HashMap};

use mindmount_proto::ids::CarrierId;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use sqlx::PgConnection;

use super::node::{NodeRow, SnapshotPolicy, fetch_nodes_at};
use crate::error::{AppError, AppResult, Obstruction};
use crate::store::ids::TenantId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowFinal {
    Yes,
    No,
}

/// A link the resolution followed on the way to the physical path.
#[derive(Debug, Clone)]
pub struct TraversedLink {
    /// The link's own physical path.
    pub link_path: FsPath,
    /// The link's carrier: the caller must be able to read it to use the route.
    pub link_carrier: CarrierId,
}

/// Where a requested path leads, read in the transaction that resolved it.
#[derive(Debug, Clone)]
pub struct Resolved {
    /// The path the caller asked for; errors name it, never `physical`.
    pub requested: FsPath,
    /// Where the path's row is or would be, once every link on the way is followed.
    pub physical: FsPath,
    /// The row at `physical`; `None` for a free path or an implicit folder.
    pub node: Option<NodeRow>,
    /// The carrier of the deepest existing node on `physical`'s chain (the node itself when
    /// it exists): its ACL governs the path, and a new node there inherits it.
    pub carrier_id: CarrierId,
    /// Whether a write at `physical` records a snapshot: the nearest anchor with a set policy
    /// decides, and it is false when no anchor sets one.
    pub keeps_snapshots: bool,
    /// The links followed on the way, in order.
    pub traversed_links: Vec<TraversedLink>,
}

impl Resolved {
    /// Names the node (its carrier and physical path) that makes a request on this route
    /// fail structurally, so callers who cannot see it get `not_found` instead.
    pub fn obstruction(&self, node_carrier: CarrierId, path: FsPath) -> Obstruction {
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
    node_carrier: CarrierId,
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

/// The rows at `paths`, keyed by path.
async fn rows_at(
    conn: &mut PgConnection,
    tenant: TenantId,
    paths: &[String],
) -> AppResult<HashMap<FsPath, NodeRow>> {
    let rows = fetch_nodes_at(conn, tenant, paths).await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.path.clone(), row))
        .collect())
}

async fn chain_rows(
    conn: &mut PgConnection,
    tenant: TenantId,
    path: &FsPath,
) -> AppResult<HashMap<FsPath, NodeRow>> {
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
    Done {
        carrier_id: CarrierId,
        keeps_snapshots: bool,
    },
}

/// One hop of resolution: follow the first link on the way down, reject file ancestors, and
/// otherwise pick the nearest carrier and snapshot policy. A file ancestor's error is
/// obstructed by that file, so callers who cannot see it get `not_found`.
fn evaluate_chain(
    requested: &FsPath,
    physical: &FsPath,
    traversed_links: &[TraversedLink],
    rows: &HashMap<FsPath, NodeRow>,
    follow_final: FollowFinal,
) -> AppResult<ChainOutcome> {
    let chain = physical.ancestors_and_self();
    let last = chain.len() - 1;
    for (depth, step) in chain.iter().enumerate() {
        let Some(row) = rows.get(step) else {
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
                        row.carrier_id,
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
                        link_carrier: row.carrier_id,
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
        .find_map(|step| rows.get(step))
        .ok_or_else(|| AppError::internal("tenant has no root anchor"))?;
    let keeps_snapshots = chain
        .iter()
        .rev()
        .filter_map(|step| rows.get(step))
        .find(|row| row.kind == NodeKind::Dir && row.snapshots != SnapshotPolicy::Inherit)
        .is_some_and(|row| row.snapshots == SnapshotPolicy::On);
    Ok(ChainOutcome::Done {
        carrier_id: deepest.carrier_id,
        keeps_snapshots,
    })
}

/// `resolve`'s first hop over the already-loaded rows of `requested`'s chain, for callers
/// that loaded them with more in one query. `None` when a link on the way must be followed:
/// the caller then runs `resolve`, which loads each hop.
pub fn resolve_loaded(
    requested: &FsPath,
    mut rows: HashMap<FsPath, NodeRow>,
    follow_final: FollowFinal,
) -> AppResult<Option<Resolved>> {
    match evaluate_chain(requested, requested, &[], &rows, follow_final)? {
        ChainOutcome::Follow { .. } => Ok(None),
        ChainOutcome::Done {
            carrier_id,
            keeps_snapshots,
        } => Ok(Some(Resolved {
            requested: requested.clone(),
            physical: requested.clone(),
            node: rows.remove(requested),
            carrier_id,
            keeps_snapshots,
            traversed_links: Vec::new(),
        })),
    }
}

/// One query per hop: load every ancestor row, follow the first link on the way down,
/// reject file ancestors, and pick the nearest carrier and snapshot policy.
pub async fn resolve(
    conn: &mut PgConnection,
    tenant: TenantId,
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
                keeps_snapshots,
            } => {
                return Ok(Resolved {
                    requested: requested.clone(),
                    node: rows.remove(&physical),
                    physical,
                    carrier_id,
                    keeps_snapshots,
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
/// Only items that cross a link fall back to `resolve`, which costs one query per hop. Each
/// item keeps its own outcome, for batches that report errors per item; the outer error is a
/// failure of the batch itself (a database error), never of one item.
pub async fn resolve_each(
    conn: &mut PgConnection,
    tenant: TenantId,
    paths: &[FsPath],
    max_hops: u8,
) -> AppResult<Vec<AppResult<Resolved>>> {
    let targets: Vec<(&FsPath, FollowFinal)> =
        paths.iter().map(|path| (path, FollowFinal::Yes)).collect();
    resolve_targets(conn, tenant, &targets, max_hops).await
}

/// `resolve_each` with a follow mode per path: one query for all the chains, and `resolve`
/// only for an item that crosses a link (one query per hop).
pub async fn resolve_targets(
    conn: &mut PgConnection,
    tenant: TenantId,
    targets: &[(&FsPath, FollowFinal)],
    max_hops: u8,
) -> AppResult<Vec<AppResult<Resolved>>> {
    let chains: BTreeSet<String> = targets
        .iter()
        .flat_map(|(path, _)| path.ancestors_and_self())
        .map(|step| step.as_str().to_owned())
        .collect();
    let chains: Vec<String> = chains.into_iter().collect();
    let rows = rows_at(conn, tenant, &chains).await?;

    let mut resolved = Vec::with_capacity(targets.len());
    for &(path, follow) in targets {
        let item = match evaluate_chain(path, path, &[], &rows, follow) {
            Ok(ChainOutcome::Done {
                carrier_id,
                keeps_snapshots,
            }) => Ok(Resolved {
                requested: path.clone(),
                physical: path.clone(),
                node: rows.get(path).cloned(),
                carrier_id,
                keeps_snapshots,
                traversed_links: Vec::new(),
            }),
            Ok(ChainOutcome::Follow { .. }) => {
                match resolve(conn, tenant, path, follow, max_hops).await {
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

#[cfg(test)]
mod tests {
    use mindmount_proto::error::ErrorCode;

    use super::*;
    use crate::store::node::{LinkTarget, test_node as node};

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn rows(nodes: Vec<NodeRow>) -> HashMap<FsPath, NodeRow> {
        nodes
            .into_iter()
            .map(|node| (node.path.clone(), node))
            .collect()
    }

    fn evaluate(
        path: &str,
        rows: &HashMap<FsPath, NodeRow>,
        follow_final: FollowFinal,
    ) -> AppResult<ChainOutcome> {
        evaluate_chain(&p(path), &p(path), &[], rows, follow_final)
    }

    #[test]
    fn a_file_on_the_way_is_not_a_directory_obstructed_by_that_file() {
        let root = CarrierId::new_v4();
        let rows = rows(vec![
            node("/", NodeKind::Dir, root, SnapshotPolicy::Inherit),
            node("/f.md", NodeKind::File, root, SnapshotPolicy::Inherit),
        ]);
        let Err(error) = evaluate("/f.md/x", &rows, FollowFinal::Yes) else {
            panic!("a file ancestor is refused");
        };
        assert_eq!(error.code, ErrorCode::NotADirectory);
        assert_eq!(error.obstruction.unwrap().path, p("/f.md"));
    }

    #[test]
    fn links_are_followed_on_the_way_and_at_the_end_only_when_asked() {
        let root = CarrierId::new_v4();
        let mut link = node("/l", NodeKind::Link, root, SnapshotPolicy::Inherit);
        link.target = Some(LinkTarget {
            path: p("/t"),
            carrier_id: root,
            kind: NodeKind::Dir,
        });
        let rows = rows(vec![
            node("/", NodeKind::Dir, root, SnapshotPolicy::Inherit),
            link,
        ]);

        let Ok(ChainOutcome::Follow { link, target }) = evaluate("/l/x", &rows, FollowFinal::No)
        else {
            panic!("a link on the way is followed");
        };
        assert_eq!((link.link_path, target), (p("/l"), p("/t")));
        assert!(matches!(
            evaluate("/l", &rows, FollowFinal::Yes),
            Ok(ChainOutcome::Follow { .. })
        ));
        assert!(matches!(
            evaluate("/l", &rows, FollowFinal::No),
            Ok(ChainOutcome::Done { .. })
        ));
    }

    #[test]
    fn the_nearest_carrier_and_the_nearest_set_snapshot_policy_win() {
        let (root, team) = (CarrierId::new_v4(), CarrierId::new_v4());
        let rows = rows(vec![
            node("/", NodeKind::Dir, root, SnapshotPolicy::Inherit),
            node("/team", NodeKind::Dir, team, SnapshotPolicy::On),
            node("/team/raw", NodeKind::Dir, team, SnapshotPolicy::Off),
        ]);
        let Ok(ChainOutcome::Done {
            carrier_id,
            keeps_snapshots,
        }) = evaluate("/team/a/b.md", &rows, FollowFinal::Yes)
        else {
            panic!("no link, no file: done");
        };
        assert_eq!((carrier_id, keeps_snapshots), (team, true));
        let Ok(ChainOutcome::Done {
            keeps_snapshots, ..
        }) = evaluate("/team/raw/c.md", &rows, FollowFinal::Yes)
        else {
            panic!("no link, no file: done");
        };
        assert!(!keeps_snapshots, "the nearest set policy is Off");
    }

    #[test]
    fn loaded_rows_with_a_link_on_the_way_are_left_to_resolve() {
        let root = CarrierId::new_v4();
        let mut link = node("/l", NodeKind::Link, root, SnapshotPolicy::Inherit);
        link.target = Some(LinkTarget {
            path: p("/t"),
            carrier_id: root,
            kind: NodeKind::Dir,
        });
        let rows = rows(vec![
            node("/", NodeKind::Dir, root, SnapshotPolicy::Inherit),
            link,
        ]);
        assert!(matches!(
            resolve_loaded(&p("/l/x"), rows, FollowFinal::No),
            Ok(None)
        ));
    }

    #[test]
    fn loaded_rows_give_the_same_resolved_as_one_hop() {
        let (root, team) = (CarrierId::new_v4(), CarrierId::new_v4());
        let rows = rows(vec![
            node("/", NodeKind::Dir, root, SnapshotPolicy::Inherit),
            node("/team", NodeKind::Dir, team, SnapshotPolicy::On),
            node("/team/f.md", NodeKind::File, team, SnapshotPolicy::Inherit),
        ]);
        let file = rows[&p("/team/f.md")].id;

        let resolved = resolve_loaded(&p("/team/f.md"), rows.clone(), FollowFinal::No)
            .unwrap()
            .expect("no link: resolved");
        assert_eq!(resolved.physical, p("/team/f.md"));
        assert_eq!(resolved.node.map(|node| node.id), Some(file));
        assert_eq!(
            (resolved.carrier_id, resolved.keeps_snapshots),
            (team, true)
        );

        let missing = resolve_loaded(&p("/team/new.md"), rows.clone(), FollowFinal::No)
            .unwrap()
            .expect("no link: resolved");
        assert_eq!(missing.physical, p("/team/new.md"));
        assert!(missing.node.is_none());
        assert_eq!((missing.carrier_id, missing.keeps_snapshots), (team, true));

        let Err(error) = resolve_loaded(&p("/team/f.md/x"), rows.clone(), FollowFinal::No) else {
            panic!("a file on the way is refused");
        };
        let Err(one_hop) = evaluate("/team/f.md/x", &rows, FollowFinal::No) else {
            panic!("a file on the way is refused");
        };
        assert_eq!(error.code, one_hop.code);
        assert_eq!(
            format!("{:?}", error.obstruction),
            format!("{:?}", one_hop.obstruction),
            "the same obstruction"
        );
    }
}
