use std::collections::{HashMap, HashSet};

use agent_fs_proto::api::WriteBatchItem;
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::app::AppState;
use crate::auth::Caller;
use crate::config::Limits;
use crate::error::{AppError, AppResult};
use crate::store::access::Access;
use crate::store::audit::{
    ChangeRecord, RequestContext, SnapshotRecord, record_changes, record_snapshot,
};
use crate::store::edit::validate_metadata;
use crate::store::external_key::{is_external_key_violation, validate_external_key};
use crate::store::locking::{LockTarget, Locked, with_locked_retry};
use crate::store::locks::lock_paths;
use crate::store::media::guess_media_type;
use crate::store::node::{NODE_COLUMNS, NODE_FROM, NodeRow};
use crate::store::preconditions::Precondition;
use crate::store::resolver::{Resolved, resolve_batch};
use crate::store::write::{WriteKind, nodes_below, reject_nodes_below};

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
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    items: &[WriteBatchItem],
) -> AppResult<Vec<EntryMeta>> {
    let limits = &state.config.limits;
    let inline_max = state.settings(tenant).await?.inline_text_max_bytes;
    validate_items(items, limits, inline_max)?;
    let paths: Vec<FsPath> = items.iter().map(|item| item.path.clone()).collect();

    let lock = LockBatch { paths: &paths };
    with_locked_retry(
        state,
        tenant,
        lock,
        "the batch",
        |Locked { tx, resolved, .. }| {
            Box::pin(write_locked_batch(
                tx, tenant, caller, request, items, resolved,
            ))
        },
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
        tenant: Uuid,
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
    index: usize,
    item: &'a WriteBatchItem,
    resolved: &'a Resolved,
    sha: [u8; 32],
    existing: Option<Uuid>,
}

impl Prepared<'_> {
    fn size(&self) -> i64 {
        self.item.content.len() as i64
    }

    fn media_type(&self) -> Option<String> {
        self.item
            .media_type
            .clone()
            .or_else(|| guess_media_type(&self.item.path))
    }
}

async fn locked_versions(
    conn: &mut PgConnection,
    tenant: Uuid,
    resolved: &[Resolved],
) -> AppResult<HashMap<Uuid, i64>> {
    let ids: Vec<Uuid> = resolved
        .iter()
        .filter_map(|r| r.node.as_ref().map(|node| node.id))
        .collect();
    let rows: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT id, version FROM nodes WHERE tenant_id = $1 AND id = ANY($2) FOR UPDATE",
    )
    .bind(tenant)
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Path of the node holding each of the batch's external keys.
async fn key_holders(
    conn: &mut PgConnection,
    tenant: Uuid,
    items: &[WriteBatchItem],
) -> AppResult<HashMap<String, String>> {
    let keys: Vec<&str> = items
        .iter()
        .filter_map(|item| item.external_key.as_deref())
        .collect();
    if keys.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT external_key, path FROM nodes WHERE tenant_id = $1 AND external_key = ANY($2)",
    )
    .bind(tenant)
    .bind(&keys)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().collect())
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
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    items: &[WriteBatchItem],
    resolved: &[Resolved],
) -> AppResult<Vec<EntryMeta>> {
    let mut access = Access::new(tenant, caller);
    let readable = access.readable(conn).await?;
    let new_paths: Vec<&FsPath> = resolved
        .iter()
        .filter(|r| r.node.is_none())
        .map(|r| &r.physical)
        .collect();
    let below = nodes_below(conn, tenant, &new_paths, readable.as_deref()).await?;
    for (index, r) in resolved.iter().enumerate() {
        let below = below.get(r.physical.as_str());
        access
            .check_file_write(conn, r, below)
            .await
            .map_err(at(index))?;
        reject_nodes_below(r, below, readable.as_deref()).map_err(at(index))?;
    }
    reject_shared_physical(resolved)?;
    // Links can make two items nest physically although their requested paths do not
    // (`/alias/new` and `/target/new/child` with `/alias -> /target`).
    if let Some(index) = first_nesting_ancestor(resolved.iter().map(|r| &r.physical)) {
        return Err(AppError::is_a_directory(&resolved[index].requested).with_item_index(index));
    }

    let versions = locked_versions(conn, tenant, resolved).await?;
    for (index, (item, r)) in items.iter().zip(resolved).enumerate() {
        let current = r
            .node
            .as_ref()
            .and_then(|node| Some((node.id, *versions.get(&node.id)?)));
        item.if_version
            .map_or(Precondition::None, Precondition::IfVersion)
            .check(current)
            .map_err(at(index))?;
    }
    if let Some(conflict) = key_conflict(items, resolved, &key_holders(conn, tenant, items).await?)
    {
        return Err(conflict);
    }

    let prepared: Vec<Prepared> = items
        .iter()
        .zip(resolved)
        .enumerate()
        .map(|(index, (item, r))| Prepared {
            index,
            item,
            resolved: r,
            sha: Sha256::digest(item.content.as_bytes()).into(),
            existing: r.node.as_ref().map(|node| node.id),
        })
        .collect();
    let node_ids = write_nodes(conn, tenant, request, items, resolved, &prepared).await?;
    let nodes = fetch_nodes(conn, tenant, &node_ids).await?;
    record_batch(conn, tenant, request, &prepared, &node_ids, &nodes).await?;
    Ok(prepared
        .iter()
        .zip(&node_ids)
        .map(|(p, id)| nodes[id].to_entry(&p.item.path, true))
        .collect())
}

/// Updates and inserts in a savepoint, so that a key claimed by a concurrent write after the
/// precheck can be named: the unique index's error does not say which key it was (row-level
/// security hides the key from the error detail), so the holders are read again.
async fn write_nodes(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    items: &[WriteBatchItem],
    resolved: &[Resolved],
    prepared: &[Prepared<'_>],
) -> AppResult<Vec<Uuid>> {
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
        Err(error) => return Err(error.into()),
    };
    Ok(prepared
        .iter()
        .map(|p| {
            p.existing
                .unwrap_or_else(|| inserted[p.resolved.physical.as_str()])
        })
        .collect())
}

/// The updates, then the inserts (keyed by physical path to their new ids): what the savepoint
/// holds.
async fn apply_writes(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    updates: &[&Prepared<'_>],
    inserts: &[&Prepared<'_>],
) -> Result<HashMap<String, Uuid>, sqlx::Error> {
    apply_updates(conn, tenant, request, updates).await?;
    apply_inserts(conn, tenant, request, inserts).await
}

async fn apply_updates(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    updates: &[&Prepared<'_>],
) -> Result<(), sqlx::Error> {
    if updates.is_empty() {
        return Ok(());
    }
    let ids: Vec<Uuid> = updates.iter().filter_map(|p| p.existing).collect();
    let contents: Vec<&str> = updates.iter().map(|p| p.item.content.as_str()).collect();
    let shas: Vec<&[u8]> = updates.iter().map(|p| p.sha.as_slice()).collect();
    let sizes: Vec<i64> = updates.iter().map(|p| p.size()).collect();
    let media: Vec<Option<String>> = updates.iter().map(|p| p.media_type()).collect();
    let metadata: Vec<Option<&serde_json::Value>> =
        updates.iter().map(|p| p.item.metadata.as_ref()).collect();
    let keys: Vec<Option<&str>> = updates
        .iter()
        .map(|p| p.item.external_key.as_deref())
        .collect();
    sqlx::query(
        "UPDATE nodes n SET content = u.content, blob_sha256 = NULL, content_sha256 = u.sha,
                size_bytes = u.size, media_type = coalesce(u.media, n.media_type),
                metadata = coalesce(u.meta, n.metadata), external_key = coalesce(u.ekey, n.external_key),
                version = n.version + 1, modified_by = $9, modified_at = now()
         FROM unnest($2::uuid[], $3::text[], $4::bytea[], $5::bigint[], $6::text[], $7::jsonb[],
                     $8::text[]) AS u(id, content, sha, size, media, meta, ekey)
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
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Inserts every new file, keyed by physical path to its new id.
async fn apply_inserts(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    inserts: &[&Prepared<'_>],
) -> Result<HashMap<String, Uuid>, sqlx::Error> {
    if inserts.is_empty() {
        return Ok(HashMap::new());
    }
    let paths: Vec<&str> = inserts
        .iter()
        .map(|p| p.resolved.physical.as_str())
        .collect();
    let carriers: Vec<Uuid> = inserts.iter().map(|p| p.resolved.carrier_id).collect();
    let contents: Vec<&str> = inserts.iter().map(|p| p.item.content.as_str()).collect();
    let shas: Vec<&[u8]> = inserts.iter().map(|p| p.sha.as_slice()).collect();
    let sizes: Vec<i64> = inserts.iter().map(|p| p.size()).collect();
    let media: Vec<Option<String>> = inserts.iter().map(|p| p.media_type()).collect();
    let metadata: Vec<Option<&serde_json::Value>> =
        inserts.iter().map(|p| p.item.metadata.as_ref()).collect();
    let keys: Vec<Option<&str>> = inserts
        .iter()
        .map(|p| p.item.external_key.as_deref())
        .collect();
    let rows: Vec<(String, Uuid)> = sqlx::query_as(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, external_key, content, content_sha256,
                            size_bytes, media_type, metadata, created_by, modified_by)
         SELECT $1, u.path, 'file', u.acl, u.ekey, u.content, u.sha, u.size, u.media,
                coalesce(u.meta, '{}'::jsonb), $10, $10
         FROM unnest($2::text[], $3::uuid[], $4::text[], $5::bytea[], $6::bigint[], $7::text[],
                     $8::jsonb[], $9::text[]) AS u(path, acl, content, sha, size, media, meta, ekey)
         RETURNING path, id",
    )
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
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().collect())
}

async fn fetch_nodes(
    conn: &mut PgConnection,
    tenant: Uuid,
    ids: &[Uuid],
) -> AppResult<HashMap<Uuid, NodeRow>> {
    let rows: Vec<NodeRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND n.id = ANY($2)"
    )))
    .bind(tenant)
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().map(|node| (node.id, node)).collect())
}

/// One audit row per item in a single insert, and a snapshot for items under a snapshot
/// policy.
async fn record_batch(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    prepared: &[Prepared<'_>],
    node_ids: &[Uuid],
    nodes: &HashMap<Uuid, NodeRow>,
) -> AppResult<()> {
    let records: Vec<ChangeRecord> = prepared
        .iter()
        .zip(node_ids)
        .map(|(p, id)| {
            ChangeRecord::content(
                WriteKind::Replace.change_op(p.existing.is_none()),
                *id,
                &p.resolved.physical,
                nodes[id].acl_node_id,
                &p.sha,
                p.size(),
            )
        })
        .collect();
    let change_ids: HashMap<Uuid, i64> = record_changes(conn, tenant, request, &records)
        .await?
        .into_iter()
        .collect();
    for (p, id) in prepared.iter().zip(node_ids) {
        if !p.resolved.snapshots {
            continue;
        }
        record_snapshot(
            conn,
            tenant,
            &SnapshotRecord {
                change_id: change_ids[id],
                node_id: *id,
                acl_node_id: nodes[id].acl_node_id,
                content: Some(&p.item.content),
                blob_sha256: None,
                content_sha256: &p.sha,
                size_bytes: p.size(),
            },
        )
        .await
        .map_err(at(p.index))?;
    }
    Ok(())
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
