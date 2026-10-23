use std::collections::HashMap;

use agent_fs_proto::path::FsPath;
use sqlx::PgConnection;
use uuid::Uuid;

use super::node::{NODE_COLUMNS, NODE_FROM, NodeRow};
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
    let rows: Vec<NodeRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND n.path = ANY($2)"
    )))
    .bind(tenant)
    .bind(&chain)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.path.clone(), row))
        .collect())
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

    'hop: for _ in 0..=max_hops {
        let rows = chain_rows(conn, tenant, &physical).await?;
        let chain = physical.ancestors_and_self();
        let last = chain.len() - 1;

        for (depth, step) in chain.iter().enumerate() {
            let Some(row) = rows.get(step.as_str()) else {
                continue;
            };
            let is_final = depth == last;
            match row.kind.as_str() {
                "file" if !is_final => {
                    return Err(AppError::not_a_directory(requested).obstructed_by(
                        route_obstruction(
                            requested,
                            &traversed_links,
                            &physical,
                            row.acl_node_id,
                            step.clone(),
                        ),
                    ));
                }
                "link" if !is_final || follow_final == FollowFinal::Yes => {
                    let target = row
                        .target_path
                        .as_deref()
                        .and_then(|t| FsPath::parse(t).ok())
                        .ok_or_else(|| AppError::not_found(requested))?;
                    traversed_links.push(TraversedLink {
                        link_path: step.clone(),
                        link_carrier: row.acl_node_id,
                    });
                    physical = physical.rebase(step, &target);
                    continue 'hop;
                }
                _ => {}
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
            .find(|row| row.kind == "dir" && row.snapshots.is_some())
            .and_then(|row| row.snapshots)
            .unwrap_or(false);
        return Ok(Resolved {
            requested: requested.clone(),
            carrier_id: deepest.acl_node_id,
            snapshots,
            node: rows.get(physical.as_str()).cloned(),
            physical,
            traversed_links,
        });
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
