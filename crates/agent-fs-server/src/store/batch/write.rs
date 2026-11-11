use std::collections::{HashMap, HashSet};
use std::time::Duration;

use agent_fs_proto::api::WriteBatchItem;
use agent_fs_proto::ids::{CarrierId, ChangeId, NodeId, Version};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;
use sqlx::{Connection, PgConnection};

use crate::app::AppState;
use crate::config::Limits;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::advisory_locks::lock_paths;
use crate::store::audit::{ChangeRecord, RequestContext, record_changes};
use crate::store::edit::validate_metadata;
use crate::store::external_key::{is_external_key_violation, validate_external_key};
use crate::store::ids::{Sha256, TenantId, VersionId};
use crate::store::locking::{LockTarget, Locked, with_locked_retry};
use crate::store::media::guess_media_type;
use crate::store::node::{NodeRow, fetch_nodes};
use crate::store::objects::{NewVersion, insert_versions, retire_current_versions};
use crate::store::operation::Operation;
use crate::store::preconditions::Precondition;
use crate::store::resolver::{Resolved, resolve_batch};
use crate::store::write::{NEW_FILE_COLUMNS, WriteKind, nodes_below, reject_nodes_below};

fn at(index: usize) -> impl Fn(AppError) -> AppError {
    move |error| error.with_item_index(index)
}

/// The lowest index whose path is an ancestor of another path in `paths`: writing a file
/// there would put a file above another node.
fn first_nesting_ancestor<'a>(paths: impl Iterator<Item = &'a FsPath> + Clone) -> Option<usize> {
    let ancestors: HashSet<FsPath> = paths.clone().flat_map(FsPath::ancestors).collect();
    paths.into_iter().position(|path| ancestors.contains(path))
}

fn validate_item(item: &WriteBatchItem, limits: &Limits, inline_max: usize) -> AppResult<()> {
    if item.path.is_root() {
        return Err(AppError::is_a_directory(&item.path));
    }
    if item.content.len() > inline_max {
        return Err(AppError::too_large(format!(
            "item content exceeds {inline_max} bytes; use PUT"
        )));
    }
    if item.content.contains('\0') {
        return Err(AppError::invalid_request(
            "item content must not contain NUL characters; use PUT",
        ));
    }
    if let Some(key) = &item.external_key {
        validate_external_key(key)?;
    }
    if let Some(metadata) = &item.metadata {
        validate_metadata(metadata, limits.metadata.metadata_header_max_bytes)?;
    }
    Ok(())
}

/// Request-shape checks that need no database: limits, duplicates, and nesting inside the
/// batch.
fn validate_items(items: &[WriteBatchItem], limits: &Limits, inline_max: usize) -> AppResult<()> {
    if items.is_empty() {
        return Err(AppError::invalid_request("items must not be empty"));
    }
    if items.len() > limits.batch.write_batch_max_items {
        return Err(AppError::too_large(format!(
            "at most {} items per batch",
            limits.batch.write_batch_max_items
        )));
    }
    let mut seen_paths = HashSet::new();
    let mut seen_keys = HashSet::new();
    for (index, item) in items.iter().enumerate() {
        validate_item(item, limits, inline_max).map_err(at(index))?;
        if !seen_paths.insert(&item.path) {
            return Err(AppError::invalid_request("duplicate path in batch").with_item_index(index));
        }
        if let Some(key) = &item.external_key
            && !seen_keys.insert(key)
        {
            return Err(
                AppError::invalid_request("duplicate external_key in batch").with_item_index(index)
            );
        }
    }
    if let Some(index) = first_nesting_ancestor(items.iter().map(|item| &item.path)) {
        return Err(AppError::is_a_directory(&items[index].path).with_item_index(index));
    }
    Ok(())
}

/// Writes every item, or none: one transaction, with every error naming the failing item.
/// The caller must hold `fs:write` and have run `check_requested_path` on every item.
pub async fn write_batch(
    state: &AppState,
    op: &Operation,
    items: &[WriteBatchItem],
) -> AppResult<Vec<EntryMeta>> {
    let limits = &state.config.limits;
    let inline_max = state.settings(op.tenant).await?.inline_text_max_bytes;
    validate_items(items, limits, inline_max)?;
    let paths: Vec<FsPath> = items.iter().map(|item| item.path.clone()).collect();
    let grace = state.config.jobs.object_delete_grace;

    let lock = LockBatch { paths: &paths };
    with_locked_retry(
        state,
        op.tenant,
        lock,
        "the batch",
        |Locked { tx, resolved, .. }| Box::pin(write_locked_batch(tx, op, items, resolved, grace)),
    )
    .await
}

/// Many paths: exclusive locks on every physical path and shared locks on their ancestors,
/// in one sorted pass.
struct LockBatch<'a> {
    paths: &'a [FsPath],
}

impl LockTarget for LockBatch<'_> {
    type Locked = Vec<Resolved>;

    async fn resolve_and_lock(
        &self,
        conn: &mut PgConnection,
        tenant: TenantId,
        max_hops: u8,
    ) -> AppResult<Option<Vec<Resolved>>> {
        let first = resolve_batch(conn, tenant, self.paths, max_hops).await?;
        let exclusive: Vec<FsPath> = first.iter().map(|r| r.physical.clone()).collect();
        let shared: Vec<FsPath> = exclusive.iter().flat_map(FsPath::ancestors).collect();
        lock_paths(conn, tenant, &exclusive, &shared).await?;
        let locked = resolve_batch(conn, tenant, self.paths, max_hops).await?;
        let unchanged = locked
            .iter()
            .zip(&first)
            .all(|(now, before)| now.physical == before.physical);
        Ok(unchanged.then_some(locked))
    }
}

/// Two items that reach the same file through links would write it twice.
fn reject_shared_physical(resolved: &[Resolved]) -> AppResult<()> {
    let mut seen = HashSet::new();
    for (index, r) in resolved.iter().enumerate() {
        if !seen.insert(&r.physical) {
            return Err(
                AppError::invalid_request("two items resolve to the same file")
                    .with_item_index(index),
            );
        }
    }
    Ok(())
}

struct Prepared<'a> {
    item: &'a WriteBatchItem,
    resolved: &'a Resolved,
    sha: Sha256,
    size: i64,
    existing: Option<NodeId>,
    /// The item's new current version, named by the node row before the version row exists.
    version_id: VersionId,
}

impl Prepared<'_> {
    fn media_type(&self) -> Option<String> {
        self.item
            .media_type
            .clone()
            .or_else(|| guess_media_type(&self.item.path))
    }
}

async fn locked_versions(
    conn: &mut PgConnection,
    tenant: TenantId,
    resolved: &[Resolved],
) -> AppResult<HashMap<NodeId, Version>> {
    let ids: Vec<NodeId> = resolved
        .iter()
        .filter_map(|r| r.node.as_ref().map(|node| node.id))
        .collect();
    let rows: Vec<(NodeId, Version)> = sqlx::query_as(
        "SELECT id, version FROM nodes WHERE tenant_id = $1 AND id = ANY($2) FOR UPDATE",
    )
    .bind(tenant)
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await
    .db("locked_versions")?;
    Ok(rows.into_iter().collect())
}

#[derive(sqlx::FromRow)]
struct KeyHolder {
    external_key: String,
    path: String,
}

/// Path of the node holding each of the batch's external keys.
async fn key_holders(
    conn: &mut PgConnection,
    tenant: TenantId,
    items: &[WriteBatchItem],
) -> AppResult<HashMap<String, String>> {
    let keys: Vec<&str> = items
        .iter()
        .filter_map(|item| item.external_key.as_deref())
        .collect();
    if keys.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<KeyHolder> = sqlx::query_as(
        "SELECT external_key, path FROM nodes WHERE tenant_id = $1 AND external_key = ANY($2)",
    )
    .bind(tenant)
    .bind(&keys)
    .fetch_all(&mut *conn)
    .await
    .db("key_holders")?;
    Ok(rows
        .into_iter()
        .map(|row| (row.external_key, row.path))
        .collect())
}

/// The first item whose key belongs to a node at another path.
fn key_conflict(
    items: &[WriteBatchItem],
    resolved: &[Resolved],
    holders: &HashMap<String, String>,
) -> Option<AppError> {
    items
        .iter()
        .zip(resolved)
        .enumerate()
        .find_map(|(index, (item, r))| {
            let key = item.external_key.as_deref()?;
            let holder = holders.get(key)?;
            (holder != r.physical.as_str())
                .then(|| AppError::external_key_conflict(key).with_item_index(index))
        })
}

async fn write_locked_batch(
    conn: &mut PgConnection,
    op: &Operation,
    items: &[WriteBatchItem],
    resolved: &[Resolved],
    grace: Duration,
) -> AppResult<Vec<EntryMeta>> {
    let mut access = op.access();
    let readable = access.readable(conn).await?;
    let new_paths: Vec<&FsPath> = resolved
        .iter()
        .filter(|r| r.node.is_none())
        .map(|r| &r.physical)
        .collect();
    let below = nodes_below(conn, op.tenant, &new_paths, &readable).await?;
    for (index, r) in resolved.iter().enumerate() {
        let below = below.get(r.physical.as_str());
        access
            .check_file_write(conn, r, below)
            .await
            .map_err(at(index))?;
        reject_nodes_below(r, below, &readable).map_err(at(index))?;
    }
    reject_shared_physical(resolved)?;
    // Links can make two items nest physically although their requested paths do not
    // (`/alias/new` and `/target/new/child` with `/alias -> /target`).
    if let Some(index) = first_nesting_ancestor(resolved.iter().map(|r| &r.physical)) {
        return Err(AppError::is_a_directory(&resolved[index].requested).with_item_index(index));
    }

    let versions = locked_versions(conn, op.tenant, resolved).await?;
    for (index, (item, r)) in items.iter().zip(resolved).enumerate() {
        let current = r
            .node
            .as_ref()
            .and_then(|node| Some((node.id, *versions.get(&node.id)?)));
        Precondition::if_version(item.if_version)
            .check(current)
            .map_err(at(index))?;
    }
    if let Some(conflict) =
        key_conflict(items, resolved, &key_holders(conn, op.tenant, items).await?)
    {
        return Err(conflict);
    }

    let prepared: Vec<Prepared> = items
        .iter()
        .zip(resolved)
        .enumerate()
        .map(|(index, (item, r))| {
            let size = i64::try_from(item.content.len())
                .map_err(|_| {
                    AppError::too_large("file size does not fit in a signed 64-bit integer")
                })
                .map_err(at(index))?;
            Ok(Prepared {
                item,
                resolved: r,
                sha: Sha256::of(item.content.as_bytes()),
                size,
                existing: r.node.as_ref().map(|node| node.id),
                version_id: VersionId::new_v4(),
            })
        })
        .collect::<AppResult<_>>()?;
    retire_replaced_versions(conn, op.tenant, &prepared, grace).await?;
    let node_ids = write_nodes(conn, op.tenant, &op.ctx, items, resolved, &prepared).await?;
    let nodes: HashMap<NodeId, NodeRow> = fetch_nodes(conn, op.tenant, &node_ids)
        .await?
        .into_iter()
        .map(|node| (node.id, node))
        .collect();
    record_batch(conn, op.tenant, &op.ctx, &prepared, &node_ids, &nodes).await?;
    prepared
        .iter()
        .zip(&node_ids)
        .map(|(p, id)| Ok(batch_row(&nodes, id)?.to_entry_after_change(&p.item.path)))
        .collect()
}

/// Keeps or deletes the current version of every file the batch overwrites, as its folder's
/// policy says; before the node rows change (`retire_current_versions`).
async fn retire_replaced_versions(
    conn: &mut PgConnection,
    tenant: TenantId,
    prepared: &[Prepared<'_>],
    grace: Duration,
) -> AppResult<()> {
    let (mut kept, mut dropped) = (Vec::new(), Vec::new());
    for p in prepared {
        let Some(id) = p.existing else { continue };
        if p.resolved.keeps_snapshots {
            kept.push(id);
        } else {
            dropped.push(id);
        }
    }
    retire_current_versions(conn, tenant, &kept, &dropped, grace).await
}

/// The row of a node this batch just wrote. A missing one is a database or RLS surprise: a
/// 500, not a panic.
fn batch_row<'n>(nodes: &'n HashMap<NodeId, NodeRow>, id: &NodeId) -> AppResult<&'n NodeRow> {
    nodes
        .get(id)
        .ok_or_else(|| AppError::internal("a batch node is missing after its write"))
}

/// Updates and inserts in a savepoint, so that a key claimed by a concurrent write after the
/// precheck can be named: the unique index's error does not say which key it was (row-level
/// security hides the key from the error detail), so the holders are read again.
async fn write_nodes(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    items: &[WriteBatchItem],
    resolved: &[Resolved],
    prepared: &[Prepared<'_>],
) -> AppResult<Vec<NodeId>> {
    let (updates, inserts): (Vec<&Prepared>, Vec<&Prepared>) =
        prepared.iter().partition(|p| p.existing.is_some());
    let mut savepoint = conn.begin().await?;
    let inserted = match apply_writes(&mut savepoint, tenant, request, &updates, &inserts).await {
        Ok(inserted) => {
            savepoint.commit().await?;
            inserted
        }
        Err(error) if is_external_key_violation(&error) => {
            savepoint.rollback().await?;
            let holders = key_holders(conn, tenant, items).await?;
            return Err(key_conflict(items, resolved, &holders).unwrap_or_else(|| {
                AppError::unavailable("an external key changed during the batch; retry")
            }));
        }
        Err(error) => return Err(AppError::from_db("apply_writes", error)),
    };
    prepared
        .iter()
        .map(|p| match p.existing {
            Some(id) => Ok(id),
            None => inserted
                .get(p.resolved.physical.as_str())
                .copied()
                .ok_or_else(|| AppError::internal("an inserted batch node has no id")),
        })
        .collect()
}

/// The updates, then the inserts (keyed by physical path to their new ids): what the savepoint
/// holds.
async fn apply_writes(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    updates: &[&Prepared<'_>],
    inserts: &[&Prepared<'_>],
) -> Result<HashMap<String, NodeId>, sqlx::Error> {
    apply_updates(conn, tenant, request, updates).await?;
    apply_inserts(conn, tenant, request, inserts).await
}

async fn apply_updates(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    updates: &[&Prepared<'_>],
) -> Result<(), sqlx::Error> {
    if updates.is_empty() {
        return Ok(());
    }
    let ids: Vec<NodeId> = updates.iter().filter_map(|p| p.existing).collect();
    let version_ids: Vec<VersionId> = updates.iter().map(|p| p.version_id).collect();
    let contents: Vec<&str> = updates.iter().map(|p| p.item.content.as_str()).collect();
    let shas: Vec<Sha256> = updates.iter().map(|p| p.sha).collect();
    let sizes: Vec<i64> = updates.iter().map(|p| p.size).collect();
    let media: Vec<Option<String>> = updates.iter().map(|p| p.media_type()).collect();
    let metadata: Vec<Option<&serde_json::Value>> =
        updates.iter().map(|p| p.item.metadata.as_ref()).collect();
    let keys: Vec<Option<&str>> = updates
        .iter()
        .map(|p| p.item.external_key.as_deref())
        .collect();
    sqlx::query(
        "UPDATE nodes n SET content = u.content, current_version_id = u.vid, content_sha256 = u.sha,
                size_bytes = u.size, media_type = coalesce(u.media, n.media_type),
                metadata = coalesce(u.meta, n.metadata), external_key = coalesce(u.ekey, n.external_key),
                version = n.version + 1, modified_by = $9, modified_at = now()
         FROM unnest($2::uuid[], $3::text[], $4::bytea[], $5::bigint[], $6::text[], $7::jsonb[],
                     $8::text[], $10::uuid[]) AS u(id, content, sha, size, media, meta, ekey, vid)
         WHERE n.tenant_id = $1 AND n.id = u.id",
    )
    .bind(tenant)
    .bind(&ids)
    .bind(&contents)
    .bind(&shas)
    .bind(&sizes)
    .bind(&media)
    .bind(&metadata)
    .bind(&keys)
    .bind(&request.actor)
    .bind(&version_ids)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Inserts every new file, keyed by physical path to its new id.
async fn apply_inserts(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    inserts: &[&Prepared<'_>],
) -> Result<HashMap<String, NodeId>, sqlx::Error> {
    if inserts.is_empty() {
        return Ok(HashMap::new());
    }
    let paths: Vec<&str> = inserts
        .iter()
        .map(|p| p.resolved.physical.as_str())
        .collect();
    let carriers: Vec<CarrierId> = inserts.iter().map(|p| p.resolved.carrier_id).collect();
    let version_ids: Vec<VersionId> = inserts.iter().map(|p| p.version_id).collect();
    let contents: Vec<&str> = inserts.iter().map(|p| p.item.content.as_str()).collect();
    let shas: Vec<Sha256> = inserts.iter().map(|p| p.sha).collect();
    let sizes: Vec<i64> = inserts.iter().map(|p| p.size).collect();
    let media: Vec<Option<String>> = inserts.iter().map(|p| p.media_type()).collect();
    let metadata: Vec<Option<&serde_json::Value>> =
        inserts.iter().map(|p| p.item.metadata.as_ref()).collect();
    let keys: Vec<Option<&str>> = inserts
        .iter()
        .map(|p| p.item.external_key.as_deref())
        .collect();
    let rows: Vec<(String, NodeId)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO nodes ({NEW_FILE_COLUMNS})
         SELECT $1, u.path, 'file', u.acl, u.ekey, u.content, u.vid, u.sha, u.size, u.media,
                coalesce(u.meta, '{{}}'::jsonb), $10, $10
         FROM unnest($2::text[], $3::uuid[], $4::text[], $5::bytea[], $6::bigint[], $7::text[],
                     $8::jsonb[], $9::text[], $11::uuid[])
              AS u(path, acl, content, sha, size, media, meta, ekey, vid)
         RETURNING path, id"
    )))
    .bind(tenant)
    .bind(&paths)
    .bind(&carriers)
    .bind(&contents)
    .bind(&shas)
    .bind(&sizes)
    .bind(&media)
    .bind(&metadata)
    .bind(&keys)
    .bind(&request.actor)
    .bind(&version_ids)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().collect())
}

/// One audit row per item in a single insert, and one insert for the items' new versions.
async fn record_batch(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    prepared: &[Prepared<'_>],
    node_ids: &[NodeId],
    nodes: &HashMap<NodeId, NodeRow>,
) -> AppResult<()> {
    let records: Vec<ChangeRecord> = prepared
        .iter()
        .zip(node_ids)
        .map(|(p, id)| {
            Ok(ChangeRecord::content(
                WriteKind::Replace.change_op(p.existing.is_none()),
                *id,
                &p.resolved.physical,
                batch_row(nodes, id)?.carrier_id,
                p.sha,
                p.size,
            ))
        })
        .collect::<AppResult<_>>()?;
    let change_ids: HashMap<NodeId, ChangeId> = record_changes(conn, tenant, request, &records)
        .await?
        .into_iter()
        .collect();
    let versions: Vec<NewVersion> = prepared
        .iter()
        .zip(node_ids)
        .map(|(p, id)| {
            let change_id = *change_ids
                .get(id)
                .ok_or_else(|| AppError::internal("a batch change has no id"))?;
            Ok(NewVersion {
                id: p.version_id,
                node_id: *id,
                change_id,
                carrier_id: batch_row(nodes, id)?.carrier_id,
                object_key: None,
                content_sha256: p.sha,
                size_bytes: p.size,
            })
        })
        .collect::<AppResult<_>>()?;
    insert_versions(conn, tenant, &versions).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_nesting_ancestor_is_the_lowest_index_above_another_path() {
        let cases: [(&[&str], Option<usize>); 4] = [
            (&["/a.md", "/b.md"], None),
            (&["/a/b.md", "/a"], Some(1)),
            (&["/x", "/a", "/a/b/c.md"], Some(1)),
            (&["/ab.md", "/a"], None),
        ];
        for (raw, expected) in cases {
            let paths: Vec<FsPath> = raw
                .iter()
                .map(|path| FsPath::parse(path).unwrap())
                .collect();
            assert_eq!(first_nesting_ancestor(paths.iter()), expected, "{raw:?}");
        }
    }
}
