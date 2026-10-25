use std::collections::{HashMap, HashSet};

use agent_fs_proto::api::{
    LookupRequest, ReadBatchItem, ReadBatchLine, ReadBatchRequest, ReadBatchSummary,
    ReadBatchTarget, WriteBatchItem,
};
use agent_fs_proto::error::ErrorCode;
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use super::access::{
    Need, Perm, PermCache, check_requested_path, check_route, link_target_visible,
    obstruction_answer, paths_allow, readable_carrier_ids,
};
use super::acl::stored_path;
use super::audit::{
    ChangeOp, ChangeRecord, RequestContext, SnapshotRecord, record_changes, record_snapshot,
};
use super::edit::validate_metadata;
use super::files::{
    MAX_RESOLVE_ATTEMPTS, check_existing_file_cached, check_file_write_cached, guess_media_type,
    is_external_key_violation, nodes_below, reject_nodes_below, validate_external_key,
    wait_before_attempt,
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
    let mut cache = PermCache::default();
    let readable = cache.readable(conn, tenant, caller).await?;
    let new_paths: Vec<&FsPath> = resolved
        .iter()
        .filter(|r| r.node.is_none())
        .map(|r| &r.physical)
        .collect();
    let below = nodes_below(conn, tenant, &new_paths, readable.as_deref()).await?;
    for (index, r) in resolved.iter().enumerate() {
        let below = below.get(r.physical.as_str());
        check_file_write_cached(conn, tenant, caller, r, below, &mut cache)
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

/// Files fetched per query while walking a prefix.
const PREFIX_PAGE: i64 = 200;
/// The newline that ends every NDJSON line.
const LINE_TERMINATOR_BYTES: usize = 1;

/// Counts the bytes written to it, to size a line without building it.
#[derive(Default)]
struct ByteCount(usize);

impl std::io::Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The bytes `line` takes in the NDJSON response, newline included.
pub(crate) fn line_bytes<T: serde::Serialize>(line: &T) -> AppResult<usize> {
    let mut count = ByteCount::default();
    serde_json::to_writer(&mut count, line)
        .map_err(|error| AppError::internal(error.to_string()))?;
    Ok(count.0 + LINE_TERMINATOR_BYTES)
}

struct Budget {
    remaining_bytes: usize,
    remaining_lines: usize,
    complete: bool,
}

impl Budget {
    fn new(limits: &Limits, max_bytes: Option<usize>) -> Self {
        Self {
            remaining_bytes: max_bytes
                .unwrap_or(limits.read_batch_max_bytes)
                .min(limits.read_batch_max_bytes),
            remaining_lines: limits.batch_max_paths,
            complete: true,
        }
    }

    /// Stops the batch: the response reports itself incomplete.
    fn stop(&mut self) {
        self.complete = false;
    }

    /// Charges `line` at its serialized size. False once it no longer fits, by bytes or by
    /// count; the batch then stops. Empty and blob files still cost their whole line, so a
    /// prefix over many of them cannot grow the response without bound.
    fn take(&mut self, line: &ReadBatchLine) -> AppResult<bool> {
        let cost = line_bytes(line)?;
        if cost > self.remaining_bytes || self.remaining_lines == 0 {
            self.stop();
            return Ok(false);
        }
        self.remaining_bytes -= cost;
        self.remaining_lines -= 1;
        Ok(true)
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
    let target = request
        .target()
        .map_err(|error| AppError::invalid_request(error.to_string()))?;
    if matches!(target, ReadBatchTarget::Paths(_)) && pages_subtree(request) {
        return Err(AppError::invalid_request(
            "cursor and include_links_and_anchors need prefix mode",
        ));
    }
    let limits = &state.config.limits;
    let mut budget = Budget::new(limits, request.max_bytes);
    let mut lines = match target {
        ReadBatchTarget::Paths(paths) => {
            if paths.len() > limits.batch_max_paths {
                return Err(AppError::too_large(format!(
                    "at most {} paths per read-batch",
                    limits.batch_max_paths
                )));
            }
            read_paths(
                state,
                tenant,
                caller,
                paths,
                request.inline_max_bytes,
                &mut budget,
            )
            .await?
        }
        ReadBatchTarget::Prefix(prefix) => {
            read_prefix(state, tenant, caller, request, prefix, &mut budget).await?
        }
    };
    let next_cursor = match (target, budget.complete) {
        (ReadBatchTarget::Prefix(_), false) => match last_item_path(&lines) {
            Some(path) => Some(path),
            // A page that holds nothing cannot move the walk on. Readers from before paging
            // keep their empty, incomplete answer.
            None if pages_subtree(request) => {
                return Err(AppError::too_large(
                    "max_bytes is too small for the next entry",
                ));
            }
            None => None,
        },
        _ => None,
    };
    lines.push(ReadBatchLine::Summary(ReadBatchSummary {
        complete: budget.complete,
        next_cursor,
    }));
    Ok(lines)
}

/// Whether the request uses the resumable subtree read: a cursor, or links and anchors.
fn pages_subtree(request: &ReadBatchRequest) -> bool {
    request.cursor.is_some() || request.include_links_and_anchors
}

fn last_item_path(lines: &[ReadBatchLine]) -> Option<String> {
    lines.iter().rev().find_map(|line| match line {
        ReadBatchLine::Item(item) => Some(item.path.as_str().to_owned()),
        ReadBatchLine::Summary(_) => None,
    })
}

/// Whether inline content of `bytes` goes into the line under the request's cap.
fn inline_fits(bytes: usize, inline_max: Option<u64>) -> bool {
    inline_max.is_none_or(|max| bytes as u64 <= max)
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

/// One requested path's outcome once the token's paths cover it: a resolution error, or
/// the route and the file itself, each answered as the single-file read would.
async fn read_item(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: AppResult<Resolved>,
    cache: &mut PermCache,
) -> AppResult<Result<(NodeRow, Perm), ErrorCode>> {
    let resolved = match resolved {
        Ok(resolved) => resolved,
        Err(error) => return Ok(Err(item_error_code(conn, tenant, caller, error).await?)),
    };
    match check_existing_file_cached(conn, tenant, caller, &resolved, Need::Read, cache).await {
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

/// The inline contents among `ids`.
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

/// A line the batch would emit next, before its content is fetched.
enum Candidate<'a> {
    Failed(FsPath, ErrorCode),
    Entry {
        shown: FsPath,
        node: &'a NodeRow,
        can_write: bool,
        /// Byte length of the inline content; `None` for a blob file.
        content_bytes: Option<usize>,
    },
}

impl Candidate<'_> {
    /// No line is shorter than its raw path and content: JSON only adds framing and escapes.
    fn min_bytes(&self) -> usize {
        match self {
            Self::Failed(path, _) => path.as_str().len(),
            Self::Entry {
                shown,
                content_bytes,
                ..
            } => shown.as_str().len() + content_bytes.unwrap_or(0),
        }
    }

    fn inline_id(&self) -> Option<Uuid> {
        match self {
            Self::Entry {
                node,
                content_bytes: Some(_),
                ..
            } => Some(node.id),
            _ => None,
        }
    }

    fn into_line(self, contents: &mut HashMap<Uuid, String>) -> ReadBatchLine {
        match self {
            Self::Failed(path, code) => failed_item(&path, code),
            Self::Entry {
                shown,
                node,
                can_write,
                ..
            } => ReadBatchLine::Item(Box::new(ReadBatchItem {
                meta: Some(node.to_entry(&shown, can_write)),
                path: shown,
                content: contents.remove(&node.id),
                error: None,
            })),
        }
    }
}

/// The lines for `candidates`, in order, while each fits the budget at its serialized size.
/// Content is fetched, in one query, only for the candidates whose raw size still fits: the
/// lines past them cannot fit either.
async fn fill_lines(
    conn: &mut PgConnection,
    tenant: Uuid,
    candidates: Vec<Candidate<'_>>,
    budget: &mut Budget,
) -> AppResult<Vec<ReadBatchLine>> {
    let mut room = budget.remaining_bytes;
    let fitting = candidates
        .iter()
        .take_while(|candidate| match room.checked_sub(candidate.min_bytes()) {
            Some(left) => {
                room = left;
                true
            }
            None => false,
        })
        .count();
    let ids: Vec<Uuid> = candidates[..fitting]
        .iter()
        .filter_map(Candidate::inline_id)
        .collect();
    let mut contents = inline_contents(conn, tenant, &ids).await?;

    let total = candidates.len();
    let mut lines = Vec::with_capacity(fitting);
    for candidate in candidates.into_iter().take(fitting) {
        let line = candidate.into_line(&mut contents);
        if !budget.take(&line)? {
            return Ok(lines);
        }
        lines.push(line);
    }
    if fitting < total {
        budget.stop();
    }
    Ok(lines)
}

async fn read_paths(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    paths: &[FsPath],
    inline_max: Option<u64>,
    budget: &mut Budget,
) -> AppResult<Vec<ReadBatchLine>> {
    // The token's paths are checked before anything is resolved, so nothing stored on the
    // way can change an item's answer; only the allowed items are resolved.
    let allowed: Vec<Result<(), ErrorCode>> = paths
        .iter()
        .map(|path| check_requested_path(caller, path).map_err(|error| error.code))
        .collect();
    let to_resolve: Vec<FsPath> = paths
        .iter()
        .zip(&allowed)
        .filter(|(_, allowed)| allowed.is_ok())
        .map(|(path, _)| path.clone())
        .collect();
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let mut resolved = resolve_each(
        &mut tx,
        tenant,
        &to_resolve,
        state.config.limits.max_link_hops,
    )
    .await?
    .into_iter();
    let mut cache = PermCache::default();
    let mut outcomes = Vec::with_capacity(paths.len());
    for allowed in allowed {
        let outcome = match allowed {
            Err(code) => Err(code),
            Ok(()) => {
                let item = resolved
                    .next()
                    .ok_or_else(|| AppError::internal("no resolution for an allowed path"))?;
                read_item(&mut tx, tenant, caller, item, &mut cache).await?
            }
        };
        outcomes.push(outcome);
    }
    let file_ids: Vec<Uuid> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().ok().map(|(node, _)| node.id))
        .collect();
    let lengths = inline_lengths(&mut tx, tenant, &file_ids).await?;

    let candidates = paths
        .iter()
        .zip(&outcomes)
        .map(|(path, outcome)| match outcome {
            Err(code) => Candidate::Failed(path.clone(), *code),
            Ok((node, perm)) => Candidate::Entry {
                shown: path.clone(),
                node,
                can_write: perm.write,
                content_bytes: lengths
                    .get(&node.id)
                    .copied()
                    .filter(|bytes| inline_fits(*bytes, inline_max)),
            },
        })
        .collect();
    let lines = fill_lines(&mut tx, tenant, candidates, budget).await?;
    tx.commit().await?;
    Ok(lines)
}

#[derive(sqlx::FromRow)]
struct PrefixRow {
    #[sqlx(flatten)]
    node: NodeRow,
    /// Byte length of the inline content; `None` for a blob file and for other nodes.
    content_bytes: Option<i32>,
    /// Carrier of a link's target; `None` for other nodes.
    target_carrier: Option<Uuid>,
    /// Kind of a link's target; `None` for other nodes.
    target_kind: Option<String>,
}

/// The node kinds a prefix walk returns: files, or with `include_links_and_anchors` also
/// links and anchors.
const FILE_KINDS: [&str; 1] = ["file"];
const ALL_KINDS: [&str; 3] = ["file", "link", "dir"];

/// The physical path a prefix walk continues after: the cursor, which must be a path below
/// the requested `prefix`, moved onto the prefix's `physical` path.
fn walk_start(cursor: Option<&str>, prefix: &FsPath, physical: &FsPath) -> AppResult<String> {
    let Some(raw) = cursor else {
        return Ok(physical.descendant_bounds().0);
    };
    let cursor = FsPath::parse(raw).map_err(AppError::invalid_path)?;
    if cursor == *prefix || !cursor.is_same_or_descendant_of(prefix) {
        return Err(AppError::invalid_request(
            "cursor must be a path under the prefix",
        ));
    }
    Ok(cursor.rebase(prefix, physical).as_str().to_owned())
}

/// Whether the caller may see `row`: always for a file or an anchor (the walk only returns
/// readable ones), and for a link only when its target is visible.
async fn prefix_row_visible(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    row: &PrefixRow,
    readable: Option<&[Uuid]>,
) -> AppResult<bool> {
    if row.node.kind != "link" {
        return Ok(true);
    }
    let (Some(target_path), Some(carrier), Some(kind)) = (
        row.node.target_path.as_deref(),
        row.target_carrier,
        row.target_kind.as_deref(),
    ) else {
        return Ok(false);
    };
    link_target_visible(
        conn,
        tenant,
        caller,
        &stored_path(target_path)?,
        carrier,
        kind,
        readable,
    )
    .await
}

/// Readable files under `prefix` in byte order, shown under the requested prefix, from after
/// the request's `cursor`; with `include_links_and_anchors`, also the links whose target is
/// visible and the readable anchors. Links below the prefix are not followed; those on the
/// way to it must be readable.
async fn read_prefix(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &ReadBatchRequest,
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
    let mut after = walk_start(request.cursor.as_deref(), prefix, &resolved.physical)?;
    let (_, upper) = resolved.physical.descendant_bounds();
    let kinds: &[&str] = if request.include_links_and_anchors {
        &ALL_KINDS
    } else {
        &FILE_KINDS
    };
    let readable = readable_carrier_ids(&mut tx, tenant, caller).await?;
    let mut cache = PermCache::default();
    let mut lines = Vec::new();
    loop {
        let page: Vec<PrefixRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {NODE_COLUMNS}, octet_length(n.content) AS content_bytes,
                    t.acl_node_id AS target_carrier, t.kind AS target_kind
             FROM {NODE_FROM}
             WHERE n.tenant_id = $1 AND n.path > $2 AND n.path < $3 AND n.kind = ANY($6)
               AND ($4::uuid[] IS NULL OR n.acl_node_id = ANY($4))
             ORDER BY n.path LIMIT $5"
        )))
        .bind(tenant)
        .bind(&after)
        .bind(&upper)
        .bind(readable.as_deref())
        .bind(PREFIX_PAGE)
        .bind(kinds)
        .fetch_all(&mut *tx)
        .await?;
        let Some(last) = page.last() else { break };
        // Rows left out below (hidden links) still advance the walk; only a short page ends it.
        after = last.node.path.clone();
        let full_page = page.len() as i64 == PREFIX_PAGE;

        let mut candidates = Vec::with_capacity(page.len());
        for row in &page {
            if !prefix_row_visible(&mut tx, tenant, caller, row, readable.as_deref()).await? {
                continue;
            }
            let can_write = cache
                .perm(&mut tx, tenant, caller, row.node.acl_node_id)
                .await?
                .write;
            candidates.push(Candidate::Entry {
                shown: stored_path(&row.node.path)?.rebase(&resolved.physical, prefix),
                node: &row.node,
                can_write,
                content_bytes: row
                    .content_bytes
                    .map(|bytes| usize::try_from(bytes).unwrap_or(0))
                    .filter(|bytes| inline_fits(*bytes, request.inline_max_bytes)),
            });
        }
        lines.extend(fill_lines(&mut tx, tenant, candidates, budget).await?);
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
    /// Kind of a link's target; `None` for other nodes.
    target_kind: Option<String>,
}

/// Nodes by id or external key, at their physical paths. A node is returned only when the
/// caller can read its carrier and the token's paths cover it; a link, only when its target
/// is visible (`link_target_visible`).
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
        "SELECT {NODE_COLUMNS}, t.acl_node_id AS target_carrier, t.kind AS target_kind
         FROM {NODE_FROM}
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

    let mut cache = PermCache::default();
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let path = stored_path(&row.node.path)?;
        if !paths_allow(caller, &[&path]) {
            continue;
        }
        if row.node.target_id.is_some() {
            let (Some(carrier), Some(kind), Some(target)) = (
                row.target_carrier,
                row.target_kind.as_deref(),
                row.node.target_path.as_deref(),
            ) else {
                continue;
            };
            let visible = link_target_visible(
                &mut tx,
                tenant,
                caller,
                &stored_path(target)?,
                carrier,
                kind,
                readable.as_deref(),
            )
            .await?;
            if !visible {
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
