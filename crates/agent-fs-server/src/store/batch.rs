use std::collections::{HashMap, HashSet};

use agent_fs_proto::api::{
    LookupRequest, ReadBatchItem, ReadBatchLine, ReadBatchRequest, ReadBatchSummary, WriteBatchItem,
};
use agent_fs_proto::error::ErrorCode;
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use super::access::{
    Need, Perm, PermCache, check_cached, check_carrier_cached, check_requested_path, check_route,
    check_route_cached, folder_visibility, obstruction_answer, paths_allow, readable_carrier_ids,
};
use super::acl::stored_path;
use super::audit::{
    ChangeOp, ChangeRecord, RequestContext, SnapshotRecord, record_changes, record_snapshot,
};
use super::edit::validate_metadata;
use super::files::{
    MAX_RESOLVE_ATTEMPTS, is_external_key_violation, validate_external_key, wait_before_attempt,
};
use super::locks::lock_paths;
use super::node::{NODE_COLUMNS, NODE_FROM, NodeRow};
use super::resolver::{FollowFinal, Resolved, resolve, resolve_batch, resolve_each};
use crate::app::AppState;
use crate::auth::Caller;
use crate::config::Limits;
use crate::error::{AppError, AppResult};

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
        validate_metadata(metadata, limits.metadata_header_max_bytes)?;
    }
    Ok(())
}

/// Request-shape checks that need no database: limits, duplicates, and nesting inside the
/// batch.
fn validate_items(items: &[WriteBatchItem], limits: &Limits, inline_max: usize) -> AppResult<()> {
    if items.is_empty() {
        return Err(AppError::invalid_request("items must not be empty"));
    }
    if items.len() > limits.write_batch_max_items {
        return Err(AppError::too_large(format!(
            "at most {} items per batch",
            limits.write_batch_max_items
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

    for attempt in 0..MAX_RESOLVE_ATTEMPTS {
        wait_before_attempt(attempt).await;
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(resolved) =
            resolve_and_lock_batch(&mut tx, tenant, &paths, limits.max_link_hops).await?
        else {
            tx.rollback().await?;
            continue;
        };
        let entries =
            write_locked_batch(&mut tx, tenant, caller, request, items, &resolved).await?;
        tx.commit().await?;
        return Ok(entries);
    }
    Err(AppError::unavailable(
        "paths kept changing during the batch; retry",
    ))
}

/// `resolve_and_lock` for many paths: exclusive locks on every physical path and shared
/// locks on their ancestors, in one sorted pass. `None` when a physical path changed.
async fn resolve_and_lock_batch(
    conn: &mut PgConnection,
    tenant: Uuid,
    paths: &[FsPath],
    max_hops: u8,
) -> AppResult<Option<Vec<Resolved>>> {
    let first = resolve_batch(conn, tenant, paths, max_hops).await?;
    let exclusive: Vec<FsPath> = first.iter().map(|r| r.physical.clone()).collect();
    let shared: Vec<FsPath> = exclusive.iter().flat_map(FsPath::ancestors).collect();
    lock_paths(conn, tenant, &exclusive, &shared).await?;
    let locked = resolve_batch(conn, tenant, paths, max_hops).await?;
    let unchanged = locked
        .iter()
        .zip(&first)
        .all(|(now, before)| now.physical == before.physical);
    Ok(unchanged.then_some(locked))
}

/// A node under a new item's path, preferring one the caller can read.
struct NodeBelow {
    carrier: Uuid,
    path: FsPath,
}

/// For each new physical path with nodes under it, one such node. Bounds are computed in
/// Rust and passed as columns: under row-level security an index condition must compare
/// against a parameter or column, never an expression like `p || '/'`.
async fn nodes_below(
    conn: &mut PgConnection,
    tenant: Uuid,
    new_paths: &[&FsPath],
    readable: Option<&[Uuid]>,
) -> AppResult<HashMap<String, NodeBelow>> {
    if new_paths.is_empty() {
        return Ok(HashMap::new());
    }
    let (lowers, uppers): (Vec<String>, Vec<String>) = new_paths
        .iter()
        .map(|path| path.descendant_bounds())
        .unzip();
    let raw: Vec<&str> = new_paths.iter().map(|path| path.as_str()).collect();
    let rows: Vec<(String, Uuid, String)> = sqlx::query_as(
        "SELECT u.p, d.acl_node_id, d.path
         FROM unnest($2::text[], $3::text[], $4::text[]) AS u(p, lo, hi)
         CROSS JOIN LATERAL (
             SELECT n.acl_node_id, n.path FROM nodes n
             WHERE n.tenant_id = $1 AND n.path > u.lo AND n.path < u.hi
             ORDER BY n.acl_node_id = ANY($5::uuid[]) DESC LIMIT 1
         ) d",
    )
    .bind(tenant)
    .bind(&raw)
    .bind(&lowers)
    .bind(&uppers)
    .bind(readable.unwrap_or_default())
    .fetch_all(&mut *conn)
    .await?;
    rows.into_iter()
        .map(|(new_path, carrier, path)| {
            let path =
                FsPath::parse(&path).map_err(|_| AppError::internal("invalid stored path"))?;
            Ok((new_path, NodeBelow { carrier, path }))
        })
        .collect()
}

/// Plan 1's `PUT` rules for one item, in the concealment order: the route, then a folder the
/// caller can see (`is_a_directory` whatever their write access), then write access, and
/// only then nodes the caller cannot see (an obstruction, concealed as `not_found`).
async fn check_item_write(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
    below: Option<&NodeBelow>,
    readable: Option<&[Uuid]>,
    cache: &mut PermCache,
) -> AppResult<()> {
    match &resolved.node {
        Some(node) if node.kind == "file" => {
            check_cached(conn, tenant, caller, resolved, Need::Write, cache).await?;
            Ok(())
        }
        Some(_) => {
            let visible = folder_visibility(conn, tenant, caller, resolved, readable).await?;
            Err(match visible {
                Some(_) => AppError::is_a_directory(&resolved.requested),
                None => AppError::not_found(&resolved.requested),
            })
        }
        None => {
            check_route_cached(conn, tenant, caller, resolved, cache).await?;
            let is_readable = |carrier: Uuid| readable.is_none_or(|ids| ids.contains(&carrier));
            if below.is_some_and(|node| is_readable(node.carrier)) {
                return Err(AppError::is_a_directory(&resolved.requested));
            }
            check_carrier_cached(conn, tenant, caller, resolved, Need::Write, cache).await?;
            match below {
                Some(node) => Err(AppError::is_a_directory(&resolved.requested)
                    .obstructed_by(resolved.obstruction(node.carrier, node.path.clone()))),
                None => Ok(()),
            }
        }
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
        self.item.media_type.clone().or_else(|| {
            mime_guess::from_path(self.item.path.name())
                .first()
                .map(|mime| mime.essence_str().to_owned())
        })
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

fn check_if_version(item: &WriteBatchItem, current: Option<i64>) -> AppResult<()> {
    match (item.if_version, current) {
        (Some(_), None) => Err(AppError::version_conflict("file does not exist")),
        (Some(expected), Some(current)) if expected != current => {
            Err(AppError::version_conflict("file changed since it was read"))
        }
        _ => Ok(()),
    }
}

async fn write_locked_batch(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    items: &[WriteBatchItem],
    resolved: &[Resolved],
) -> AppResult<Vec<EntryMeta>> {
    let readable = readable_carrier_ids(conn, tenant, caller).await?;
    let new_paths: Vec<&FsPath> = resolved
        .iter()
        .filter(|r| r.node.is_none())
        .map(|r| &r.physical)
        .collect();
    let below = nodes_below(conn, tenant, &new_paths, readable.as_deref()).await?;
    let mut cache = PermCache::default();
    for (index, r) in resolved.iter().enumerate() {
        let below = below.get(r.physical.as_str());
        check_item_write(
            conn,
            tenant,
            caller,
            r,
            below,
            readable.as_deref(),
            &mut cache,
        )
        .await
        .map_err(at(index))?;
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
            .and_then(|node| versions.get(&node.id).copied());
        check_if_version(item, current).map_err(at(index))?;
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
    let written = match apply_updates(&mut savepoint, tenant, request, &updates).await {
        Ok(()) => apply_inserts(&mut savepoint, tenant, request, &inserts).await,
        Err(error) => Err(error),
    };
    let inserted = match written {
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
        .map(|(p, id)| ChangeRecord {
            node_id: *id,
            op: if p.existing.is_some() {
                ChangeOp::Write
            } else {
                ChangeOp::Create
            },
            path: &p.resolved.physical,
            old_path: None,
            acl_node_id: nodes[id].acl_node_id,
            old_acl_node_id: None,
            content_sha256: Some(&p.sha),
            size_bytes: Some(p.size()),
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

/// Per-entry cost on top of the path and content bytes: the `meta` object and JSON framing.
const ENTRY_OVERHEAD_BYTES: usize = 256;
/// Files fetched per query while walking a prefix.
const PREFIX_PAGE: i64 = 200;

struct Budget {
    remaining_bytes: usize,
    remaining_entries: usize,
    complete: bool,
}

impl Budget {
    fn new(limits: &Limits, max_bytes: Option<usize>) -> Self {
        Self {
            remaining_bytes: max_bytes
                .unwrap_or(limits.read_batch_max_bytes)
                .min(limits.read_batch_max_bytes),
            remaining_entries: limits.batch_max_paths,
            complete: true,
        }
    }

    /// False once the next entry no longer fits, by bytes or by count; the batch then stops
    /// and reports incomplete. Empty and blob files still cost their path and the overhead,
    /// so a prefix over many of them cannot grow the response without bound.
    fn take(&mut self, path: &FsPath, content_bytes: usize) -> bool {
        let cost = ENTRY_OVERHEAD_BYTES + path.as_str().len() + content_bytes;
        if cost > self.remaining_bytes || self.remaining_entries == 0 {
            self.complete = false;
            return false;
        }
        self.remaining_bytes -= cost;
        self.remaining_entries -= 1;
        true
    }
}

/// Reads many files from one snapshot, by `paths` (each item answers for itself) or under a
/// `prefix`, followed by a summary line. The caller must hold `fs:read`.
pub async fn read_batch(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &ReadBatchRequest,
) -> AppResult<Vec<ReadBatchLine>> {
    let limits = &state.config.limits;
    let mut budget = Budget::new(limits, request.max_bytes);
    let mut lines = match (&request.paths, &request.prefix) {
        (Some(paths), None) => {
            if paths.len() > limits.batch_max_paths {
                return Err(AppError::too_large(format!(
                    "at most {} paths per read-batch",
                    limits.batch_max_paths
                )));
            }
            read_paths(state, tenant, caller, paths, &mut budget).await?
        }
        (None, Some(prefix)) => read_prefix(state, tenant, caller, prefix, &mut budget).await?,
        _ => {
            return Err(AppError::invalid_request(
                "set exactly one of paths or prefix",
            ));
        }
    };
    lines.push(ReadBatchLine::Summary(ReadBatchSummary {
        complete: budget.complete,
    }));
    Ok(lines)
}

fn failed_item(path: &FsPath, code: ErrorCode) -> ReadBatchLine {
    ReadBatchLine::Item(Box::new(ReadBatchItem {
        path: path.clone(),
        meta: None,
        content: None,
        error: Some(code),
    }))
}

/// The code an item reports for `error`. Item errors travel inside a 200 body, out of the
/// concealment middleware's reach, so an obstruction is decided here by the same rule. A
/// server error fails the whole batch.
async fn item_error_code(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    error: AppError,
) -> AppResult<ErrorCode> {
    if error.status().is_server_error() {
        return Err(error);
    }
    let Some(obstruction) = &error.obstruction else {
        return Ok(error.code);
    };
    Ok(obstruction_answer(conn, tenant, caller, obstruction)
        .await?
        .map_or(error.code, |answer| answer.code))
}

/// `check_existing_file` for reads, with carrier permissions cached across the batch: a
/// file the caller can read, else `is_a_directory` for a folder they can see, else
/// `not_found`.
async fn readable_file(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
    readable: Option<&[Uuid]>,
    cache: &mut PermCache,
) -> AppResult<(NodeRow, Perm)> {
    match &resolved.node {
        Some(node) if node.kind == "file" => {
            let perm = check_cached(conn, tenant, caller, resolved, Need::Read, cache).await?;
            Ok((node.clone(), perm))
        }
        _ => Err(
            match folder_visibility(conn, tenant, caller, resolved, readable).await? {
                Some(_) => AppError::is_a_directory(&resolved.requested),
                None => AppError::not_found(&resolved.requested),
            },
        ),
    }
}

/// One requested path's outcome once the token's paths cover it: a resolution error, or
/// the route and the file itself, each answered as the single-file read would.
async fn read_item(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: AppResult<Resolved>,
    readable: Option<&[Uuid]>,
    cache: &mut PermCache,
) -> AppResult<Result<(NodeRow, Perm), ErrorCode>> {
    let resolved = match resolved {
        Ok(resolved) => resolved,
        Err(error) => return Ok(Err(item_error_code(conn, tenant, caller, error).await?)),
    };
    match readable_file(conn, tenant, caller, &resolved, readable, cache).await {
        Ok(file) => Ok(Ok(file)),
        Err(error) => Ok(Err(item_error_code(conn, tenant, caller, error).await?)),
    }
}

/// Byte lengths of the inline contents among `ids`; blob files have none.
async fn inline_lengths(
    conn: &mut PgConnection,
    tenant: Uuid,
    ids: &[Uuid],
) -> AppResult<HashMap<Uuid, usize>> {
    let rows: Vec<(Uuid, i32)> = sqlx::query_as(
        "SELECT id, octet_length(content) FROM nodes
         WHERE tenant_id = $1 AND id = ANY($2) AND content IS NOT NULL",
    )
    .bind(tenant)
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, length)| (id, usize::try_from(length).unwrap_or(0)))
        .collect())
}

/// The inline contents among `ids`, fetched only for entries that fit the budget.
async fn inline_contents(
    conn: &mut PgConnection,
    tenant: Uuid,
    ids: &[Uuid],
) -> AppResult<HashMap<Uuid, String>> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, content FROM nodes
         WHERE tenant_id = $1 AND id = ANY($2) AND content IS NOT NULL",
    )
    .bind(tenant)
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Lines that fit the budget, with the inline contents filled in by one query for all of
/// them, so content is never fetched for an entry the budget leaves out.
#[derive(Default)]
struct Accepted {
    lines: Vec<ReadBatchLine>,
    /// Line index and node id of each entry whose inline content is still to be filled.
    pending: Vec<(usize, Uuid)>,
}

impl Accepted {
    fn push_entry(&mut self, shown: FsPath, node: &NodeRow, can_write: bool) {
        if node.blob_sha256.is_none() {
            self.pending.push((self.lines.len(), node.id));
        }
        self.lines.push(ReadBatchLine::Item(Box::new(ReadBatchItem {
            meta: Some(node.to_entry(&shown, can_write)),
            path: shown,
            content: None,
            error: None,
        })));
    }

    async fn into_lines(
        mut self,
        conn: &mut PgConnection,
        tenant: Uuid,
    ) -> AppResult<Vec<ReadBatchLine>> {
        let ids: Vec<Uuid> = self.pending.iter().map(|(_, id)| *id).collect();
        let contents = inline_contents(conn, tenant, &ids).await?;
        for (index, id) in self.pending {
            if let ReadBatchLine::Item(item) = &mut self.lines[index] {
                item.content = contents.get(&id).cloned();
            }
        }
        Ok(self.lines)
    }
}

async fn read_paths(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    paths: &[FsPath],
    budget: &mut Budget,
) -> AppResult<Vec<ReadBatchLine>> {
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve_each(&mut tx, tenant, paths, state.config.limits.max_link_hops).await?;
    let readable = readable_carrier_ids(&mut tx, tenant, caller).await?;
    let mut cache = PermCache::default();
    let mut outcomes = Vec::with_capacity(paths.len());
    for (path, resolved) in paths.iter().zip(resolved) {
        let outcome = match check_requested_path(caller, path) {
            Err(error) => Err(error.code),
            Ok(()) => {
                read_item(
                    &mut tx,
                    tenant,
                    caller,
                    resolved,
                    readable.as_deref(),
                    &mut cache,
                )
                .await?
            }
        };
        outcomes.push(outcome);
    }
    let file_ids: Vec<Uuid> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().ok().map(|(node, _)| node.id))
        .collect();
    let lengths = inline_lengths(&mut tx, tenant, &file_ids).await?;

    let mut accepted = Accepted::default();
    for (path, outcome) in paths.iter().zip(&outcomes) {
        match outcome {
            Err(code) => accepted.lines.push(failed_item(path, *code)),
            Ok((node, perm)) => {
                let content_bytes = lengths.get(&node.id).copied().unwrap_or(0);
                if !budget.take(path, content_bytes) {
                    break;
                }
                accepted.push_entry(path.clone(), node, perm.write);
            }
        }
    }
    let lines = accepted.into_lines(&mut tx, tenant).await?;
    tx.commit().await?;
    Ok(lines)
}

#[derive(sqlx::FromRow)]
struct PrefixRow {
    #[sqlx(flatten)]
    node: NodeRow,
    /// Byte length of the inline content; `None` for a blob file.
    content_bytes: Option<i32>,
}

/// Readable files under `prefix` in byte order, shown under the requested prefix. Links
/// below the prefix are not followed; those on the way to it must be readable.
async fn read_prefix(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    prefix: &FsPath,
    budget: &mut Budget,
) -> AppResult<Vec<ReadBatchLine>> {
    check_requested_path(caller, prefix)?;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(
        &mut tx,
        tenant,
        prefix,
        FollowFinal::Yes,
        state.config.limits.max_link_hops,
    )
    .await?;
    check_route(&mut tx, tenant, caller, &resolved).await?;
    let readable = readable_carrier_ids(&mut tx, tenant, caller).await?;
    let (lower, upper) = resolved.physical.descendant_bounds();
    let mut after = lower;
    let mut cache = PermCache::default();
    let mut lines = Vec::new();
    loop {
        let page: Vec<PrefixRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {NODE_COLUMNS}, octet_length(n.content) AS content_bytes FROM {NODE_FROM}
             WHERE n.tenant_id = $1 AND n.path > $2 AND n.path < $3 AND n.kind = 'file'
               AND ($4::uuid[] IS NULL OR n.acl_node_id = ANY($4))
             ORDER BY n.path LIMIT $5"
        )))
        .bind(tenant)
        .bind(&after)
        .bind(&upper)
        .bind(readable.as_deref())
        .bind(PREFIX_PAGE)
        .fetch_all(&mut *tx)
        .await?;
        let Some(last) = page.last() else { break };
        after = last.node.path.clone();
        let full_page = page.len() as i64 == PREFIX_PAGE;

        let mut accepted = Accepted::default();
        for row in &page {
            let shown = stored_path(&row.node.path)?.rebase(&resolved.physical, prefix);
            let content_bytes = row
                .content_bytes
                .map_or(0, |n| usize::try_from(n).unwrap_or(0));
            if !budget.take(&shown, content_bytes) {
                break;
            }
            let can_write = cache
                .perm(&mut tx, tenant, caller, row.node.acl_node_id)
                .await?
                .write;
            accepted.push_entry(shown, &row.node, can_write);
        }
        lines.extend(accepted.into_lines(&mut tx, tenant).await?);
        if !budget.complete || !full_page {
            break;
        }
    }
    tx.commit().await?;
    Ok(lines)
}

#[derive(sqlx::FromRow)]
struct LookupRow {
    #[sqlx(flatten)]
    node: NodeRow,
    /// Carrier of a link's target; `None` for other nodes.
    target_carrier: Option<Uuid>,
}

/// Nodes by id or external key, at their physical paths. A node is returned only when the
/// caller can read its carrier and the token's paths cover it; a link, only when the same
/// holds for its target.
pub async fn lookup(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &LookupRequest,
) -> AppResult<Vec<EntryMeta>> {
    let ids = request.node_ids.as_deref().unwrap_or_default();
    let keys = request.external_keys.as_deref().unwrap_or_default();
    let max = state.config.limits.batch_max_paths;
    if ids.len() + keys.len() > max {
        return Err(AppError::too_large(format!(
            "at most {max} ids and keys per lookup"
        )));
    }
    for key in keys {
        validate_external_key(key)?;
    }
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let readable = readable_carrier_ids(&mut tx, tenant, caller).await?;
    let rows: Vec<LookupRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {NODE_COLUMNS}, t.acl_node_id AS target_carrier FROM {NODE_FROM}
         WHERE n.tenant_id = $1 AND (n.id = ANY($2) OR n.external_key = ANY($3))
           AND ($4::uuid[] IS NULL OR n.acl_node_id = ANY($4))
         ORDER BY n.path"
    )))
    .bind(tenant)
    .bind(ids)
    .bind(keys)
    .bind(readable.as_deref())
    .fetch_all(&mut *tx)
    .await?;

    let is_readable = |carrier: Uuid| readable.as_deref().is_none_or(|ids| ids.contains(&carrier));
    let mut cache = PermCache::default();
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let path = stored_path(&row.node.path)?;
        if !paths_allow(caller, &[&path]) {
            continue;
        }
        if row.node.target_id.is_some() {
            let target_visible = match (row.target_carrier, row.node.target_path.as_deref()) {
                (Some(carrier), Some(target)) => {
                    is_readable(carrier) && paths_allow(caller, &[&stored_path(target)?])
                }
                _ => false,
            };
            if !target_visible {
                continue;
            }
        }
        let can_write = cache
            .perm(&mut tx, tenant, caller, row.node.acl_node_id)
            .await?
            .write;
        entries.push(row.node.to_entry(&path, can_write));
    }
    tx.commit().await?;
    Ok(entries)
}
