//! The bulk run of `POST /v1/batch` under its path locks: every item checked with a few
//! queries for all of them, then the items that passed written by a few `unnest` statements,
//! or one by one in the fresh attempt that follows when one of those statements failed.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use bytes::Bytes;
use mindmount_proto::api::{BatchDelete, BatchItem, BatchPut};
use mindmount_proto::ids::{CarrierId, ChangeId, NodeId, Version};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};
use sqlx::PgConnection;
use uuid::Uuid;

use super::prefetch::{LinkToFile, PrefetchInput, prefetch_rows};
use super::run::{ItemDone, WriteMode, if_match_precondition, put_precondition, run_one_by_one};
use crate::app::AppState;
use crate::error::{AppError, AppResult, DbContext};
use crate::ingest::Stored;
use crate::store::access::{Access, Need, Readable, check_requested_path};
use crate::store::audit::{
    ChangeRecord, SnapshotRecord, record_changes_and_keys, record_snapshots,
};
use crate::store::edit::validate_metadata;
use crate::store::external_key::validate_external_key;
use crate::store::files::LINK_AT_PATH_MESSAGE;
use crate::store::idempotency::{
    KeyRecord, KeyState, KeyedOperation, KeyedOutcome, RecordedKeys, Remembered, to_json,
};
use crate::store::ids::{Sha256, TenantId};
use crate::store::media::guess_media_type;
use crate::store::node::{FILE_RETURNING, NodeRow};
use crate::store::operation::Operation;
use crate::store::resolver::Resolved;
use crate::store::write::{NEW_FILE_COLUMNS, NodeBelow, WriteKind, reject_nodes_below};

/// The node holding each of the external keys in `$2`.
pub const KEY_HOLDERS_SQL: &str =
    "SELECT external_key, path FROM nodes WHERE tenant_id = $1 AND external_key = ANY($2)";

pub const DELETE_NODES_SQL: &str = "DELETE FROM nodes WHERE tenant_id = $1 AND id = ANY($2)";

/// The replaced files, as `upsert_node` updates one: inline content by the upload rule,
/// `None` attributes kept.
pub const UPDATE_FILES_SQL: &str = "UPDATE nodes n
 SET content_text = u.text, content_bytes = u.bytes, blob_sha256 = NULL,
     content_sha256 = u.sha, size_bytes = u.size, media_type = coalesce(u.media, n.media_type),
     metadata = coalesce(u.meta, n.metadata), external_key = coalesce(u.ekey, n.external_key),
     version = n.version + 1, modified_by = $10, modified_at = now()
 FROM unnest($2::uuid[], $3::text[], $4::bytea[], $5::bytea[], $6::bigint[], $7::text[],
             $8::jsonb[], $9::text[]) AS u(id, text, bytes, sha, size, media, meta, ekey)
 WHERE n.tenant_id = $1 AND n.id = u.id";

/// `UPDATE_FILES_SQL` returning the rows as written, the statement `update_files` runs.
pub fn update_files_returning_sql() -> String {
    format!("{UPDATE_FILES_SQL} RETURNING {FILE_RETURNING}")
}

/// The new files, returning the rows as written: the statement `insert_files` runs.
pub fn insert_files_returning_sql() -> String {
    format!(
        "INSERT INTO nodes AS n ({NEW_FILE_COLUMNS})
         SELECT $1, u.path, 'file', u.acl, u.ekey, u.text, u.bytes, NULL::bytea, u.sha, u.size,
                u.media, coalesce(u.meta, '{{}}'::jsonb), $11, $11
         FROM unnest($2::text[], $3::uuid[], $4::text[], $5::bytea[], $6::bytea[],
                     $7::bigint[], $8::text[], $9::jsonb[], $10::text[])
              AS u(path, acl, text, bytes, sha, size, media, meta, ekey)
         RETURNING {FILE_RETURNING}"
    )
}

/// What the batch's checks read once for all items, under the locks.
struct Prefetched {
    readable: Readable,
    /// For each new physical path with nodes under it, one such node (`nodes_below`).
    below: HashMap<String, NodeBelow>,
    versions: HashMap<NodeId, Version>,
    recorded: RecordedKeys,
    /// The links to the files the deletes reach.
    links: Vec<LinkToFile>,
}

impl Prefetched {
    /// The links the foreign-key cascade removes with `file`.
    fn links_to(&self, file: NodeId) -> Vec<LinkToFile> {
        self.links
            .iter()
            .filter(|link| link.target_id == file)
            .cloned()
            .collect()
    }
}

/// How a write in bulk ended.
pub(super) enum BulkWrite<T> {
    Written(T),
    /// A write statement failed: a race the checks could not see, such as an external key
    /// another writer took meanwhile. The transaction is aborted, so the caller rolls it back
    /// and runs the batch again with `WriteMode::OneByOne`.
    Failed(AppError),
}

/// Checks the items in bulk under locks the caller holds, then writes the ones that pass as
/// `mode` says: one result per item, in order. An item that failed to resolve keeps that
/// error.
#[allow(clippy::too_many_arguments)]
pub(super) async fn check_and_write(
    conn: &mut PgConnection,
    state: &AppState,
    op: &Operation,
    items: &[BatchItem],
    resolved: &[AppResult<Resolved>],
    bodies: &HashMap<String, Bytes>,
    inline_max_bytes: usize,
    mode: WriteMode,
) -> AppResult<BulkWrite<Vec<AppResult<ItemDone>>>> {
    let retention = state.config.jobs.idempotency_retention;
    let checks = ItemChecks {
        op,
        inline_max_bytes,
        metadata_max_bytes: state.config.limits.metadata.metadata_header_max_bytes,
        retention,
    };
    let checked = checks.check_all(conn, items, resolved, bodies).await?;
    let writes: Vec<&Checked> = checked
        .iter()
        .filter_map(|outcome| match outcome {
            Checking::Write(write) => Some(write),
            Checking::Answered(_) => None,
        })
        .collect();
    let written: Vec<AppResult<ItemDone>> = match mode {
        WriteMode::Bulk => match write_in_bulk(conn, op, &writes, retention).await {
            BulkWrite::Written(done) => done.into_iter().map(Ok).collect(),
            BulkWrite::Failed(error) => return Ok(BulkWrite::Failed(error)),
        },
        WriteMode::OneByOne => {
            let pending: Vec<(&BatchItem, AppResult<&Resolved>)> = writes
                .iter()
                .map(|write| (write.item(), Ok(write.resolved())))
                .collect();
            run_one_by_one(conn, state, op, &pending, bodies, inline_max_bytes).await?
        }
    };
    let mut written = written.into_iter();
    let answers = checked
        .into_iter()
        .map(|outcome| match outcome {
            Checking::Answered(answer) => Ok(answer),
            Checking::Write(_) => written
                .next()
                .ok_or_else(|| AppError::internal("a checked batch item has no result")),
        })
        .collect::<AppResult<_>>()?;
    Ok(BulkWrite::Written(answers))
}

/// Writes the checked items with a few statements for all of them, with no savepoint: a
/// failed statement aborts the whole transaction, which the caller rolls back and runs again
/// one by one, so a savepoint here would only cost two statements on every batch.
async fn write_in_bulk(
    conn: &mut PgConnection,
    op: &Operation,
    writes: &[&Checked<'_>],
    retention: Duration,
) -> BulkWrite<Vec<ItemDone>> {
    if writes.is_empty() {
        return BulkWrite::Written(Vec::new());
    }
    match write_checked(conn, op, writes, retention).await {
        Ok(done) => BulkWrite::Written(done),
        Err(error) => BulkWrite::Failed(error),
    }
}

/// Where its checks left an item.
enum Checking<'a> {
    /// Passed: it is written.
    Write(Checked<'a>),
    /// Answered without a write: its error, or the result recorded under its key.
    Answered(AppResult<ItemDone>),
}

/// An item that passed every check, with what its write needs.
enum Checked<'a> {
    Put(CheckedPut<'a>),
    Delete(CheckedDelete<'a>),
}

impl<'a> Checked<'a> {
    fn item(&self) -> &'a BatchItem {
        match self {
            Self::Put(put) => put.item,
            Self::Delete(delete) => delete.item,
        }
    }

    fn resolved(&self) -> &'a Resolved {
        match self {
            Self::Put(put) => put.resolved,
            Self::Delete(delete) => delete.resolved,
        }
    }
}

struct CheckedPut<'a> {
    item: &'a BatchItem,
    put: &'a BatchPut,
    resolved: &'a Resolved,
    body: &'a Bytes,
    /// Text or bytes, by the upload rule (`Stored::inline`).
    stored: Stored,
    sha: Sha256,
    size: i64,
    /// The file it replaces; `None` for a new file.
    existing: Option<NodeId>,
}

impl CheckedPut<'_> {
    fn media_type(&self) -> Option<String> {
        self.put
            .media_type
            .clone()
            .or_else(|| guess_media_type(&self.put.path))
    }

    fn text(&self) -> Option<&str> {
        match &self.stored {
            Stored::Text(text) => Some(text),
            Stored::Bytes(_) | Stored::Blob(_) => None,
        }
    }

    fn bytes(&self) -> Option<&[u8]> {
        match &self.stored {
            Stored::Bytes(bytes) => Some(bytes),
            Stored::Text(_) | Stored::Blob(_) => None,
        }
    }
}

struct CheckedDelete<'a> {
    item: &'a BatchItem,
    delete: &'a BatchDelete,
    resolved: &'a Resolved,
    node: &'a NodeRow,
    /// The links to the file, which the foreign-key cascade removes with it.
    links: Vec<LinkToFile>,
}

/// The rules every item is checked against.
struct ItemChecks<'o> {
    op: &'o Operation,
    inline_max_bytes: usize,
    metadata_max_bytes: usize,
    /// How long a recorded idempotency key is replayed.
    retention: Duration,
}

impl ItemChecks<'_> {
    /// Checks every item, in list order, with what `prefetch` read for all of them: an item
    /// is checked as if the items before it that passed were already written.
    async fn check_all<'a>(
        &self,
        conn: &mut PgConnection,
        items: &'a [BatchItem],
        resolved: &'a [AppResult<Resolved>],
        bodies: &'a HashMap<String, Bytes>,
    ) -> AppResult<Vec<Checking<'a>>> {
        // The token's paths come first, as on the single-file routes, so an item outside
        // them learns nothing from how its path resolved.
        let routed: Vec<AppResult<&Resolved>> = items
            .iter()
            .zip(resolved)
            .map(|(item, resolved)| {
                check_requested_path(&self.op.caller, item.path())?;
                resolved.as_ref().map_err(Clone::clone)
            })
            .collect();
        let mut access = self.op.access();
        let prefetched = self.prefetch(conn, &mut access, items, &routed).await?;
        let mut ledger = Ledger {
            holders: key_holders(conn, self.op.tenant, items).await?,
            claimed: HashSet::new(),
        };
        let mut checked = Vec::with_capacity(items.len());
        for (item, routed) in items.iter().zip(routed) {
            let outcome = match routed {
                Err(error) => Err(error),
                Ok(resolved) => {
                    let mut item_check = ItemCheck {
                        rules: self,
                        access: &mut access,
                        prefetched: &prefetched,
                        ledger: &mut ledger,
                    };
                    item_check.check(conn, item, resolved, bodies).await
                }
            };
            checked.push(match outcome {
                Ok(checking) => checking,
                Err(error) if error.is_system_failure() => return Err(error),
                Err(error) => Checking::Answered(Err(error)),
            });
        }
        Ok(checked)
    }

    /// Reads for all items: the caller's permissions on every carrier the items reach (and
    /// the links on the way) and the readable carriers, then in one statement
    /// (`BATCH_PREFETCH_SQL`) the nodes below new paths, the current versions (row-locked),
    /// the recorded keys and the links to the files the deletes reach.
    async fn prefetch(
        &self,
        conn: &mut PgConnection,
        access: &mut Access<'_>,
        items: &[BatchItem],
        routed: &[AppResult<&Resolved>],
    ) -> AppResult<Prefetched> {
        let reached: Vec<&Resolved> = routed
            .iter()
            .filter_map(|r| r.as_ref().ok().copied())
            .collect();
        let carriers: Vec<CarrierId> = reached
            .iter()
            .flat_map(|r| {
                std::iter::once(r.carrier_id)
                    .chain(r.traversed_links.iter().map(|link| link.link_carrier))
            })
            .collect();
        access.load_perms(conn, &carriers).await?;
        let readable = access.readable(conn).await?;
        let new_paths: Vec<&FsPath> = items
            .iter()
            .zip(routed)
            .filter_map(|(item, r)| match (item, r) {
                (BatchItem::Put(_), Ok(r)) if r.node.is_none() => Some(&r.physical),
                _ => None,
            })
            .collect();
        let lock_ids: Vec<NodeId> = reached.iter().filter_map(|r| file_id(r)).collect();
        let deleted_ids: Vec<NodeId> = items
            .iter()
            .zip(routed)
            .filter_map(|(item, r)| match (item, r) {
                (BatchItem::Delete(_), Ok(r)) => file_id(r),
                _ => None,
            })
            .collect();
        let keys: Vec<Uuid> = items.iter().filter_map(BatchItem::key).collect();
        let rows = prefetch_rows(
            conn,
            self.op.tenant,
            &PrefetchInput {
                new_paths: &new_paths,
                readable: &readable,
                lock_ids: &lock_ids,
                keys: &keys,
                retention: self.retention,
                deleted_ids: &deleted_ids,
            },
        )
        .await?;
        Ok(Prefetched {
            readable,
            below: rows.below,
            versions: rows.versions,
            recorded: rows.recorded,
            links: rows.links,
        })
    }
}

/// The external keys and idempotency keys as the items checked so far leave them, so that
/// a later item is checked as if the earlier ones were written.
struct Ledger {
    /// External key to the physical path of the node holding it.
    holders: HashMap<String, String>,
    /// Idempotency keys of items that will be written.
    claimed: HashSet<Uuid>,
}

impl Ledger {
    /// `ensure_external_key_free` for a put, then `remember`'s refusal of a taken key.
    fn check(
        &self,
        recorded: &RecordedKeys,
        actor: &str,
        key: Option<(Uuid, KeyedOperation<'_>)>,
        external_key: Option<(&str, &FsPath)>,
    ) -> AppResult<()> {
        if let Some((external_key, physical)) = external_key
            && self
                .holders
                .get(external_key)
                .is_some_and(|holder| holder != physical.as_str())
        {
            return Err(AppError::external_key_conflict(external_key));
        }
        if let Some((key, keyed)) = key {
            let taken = self.claimed.contains(&key)
                || matches!(recorded.state(key, actor, keyed)?, KeyState::Taken);
            if taken {
                return Err(AppError::version_conflict("idempotency key already used"));
            }
        }
        Ok(())
    }

    /// A put that will be written: it takes its external key, and a replaced file that held
    /// another one frees that.
    fn put(&mut self, key: Option<Uuid>, external_key: Option<&str>, resolved: &Resolved) {
        self.claimed.extend(key);
        let Some(external_key) = external_key else {
            return;
        };
        if let Some(previous) = resolved
            .node
            .as_ref()
            .and_then(|node| node.external_key.as_deref())
            .filter(|previous| *previous != external_key)
        {
            self.holders.remove(previous);
        }
        self.holders.insert(
            external_key.to_owned(),
            resolved.physical.as_str().to_owned(),
        );
    }

    /// A delete that will be written frees the file's external key.
    fn delete(&mut self, key: Option<Uuid>, node: &NodeRow) {
        self.claimed.extend(key);
        if let Some(external_key) = &node.external_key {
            self.holders.remove(external_key);
        }
    }
}

/// One item's checks, in the order its single-file route makes them.
struct ItemCheck<'c, 'o, 'acc> {
    rules: &'c ItemChecks<'o>,
    access: &'c mut Access<'acc>,
    prefetched: &'c Prefetched,
    ledger: &'c mut Ledger,
}

impl ItemCheck<'_, '_, '_> {
    async fn check<'a>(
        &mut self,
        conn: &mut PgConnection,
        item: &'a BatchItem,
        resolved: &'a Resolved,
        bodies: &'a HashMap<String, Bytes>,
    ) -> AppResult<Checking<'a>> {
        match item {
            BatchItem::Put(put) => {
                let body = bodies
                    .get(&put.body)
                    .ok_or_else(|| AppError::internal("a checked put has no body part"))?;
                self.put(conn, item, put, resolved, body).await
            }
            BatchItem::Delete(delete) => self.delete(conn, item, delete, resolved).await,
        }
    }

    /// `PUT`'s checks in its order: the headers, the route and write access, the inline limit
    /// (a batch never touches object storage), then the recorded key, the precondition, the
    /// nodes below a new path and the keys.
    async fn put<'a>(
        &mut self,
        conn: &mut PgConnection,
        item: &'a BatchItem,
        put: &'a BatchPut,
        resolved: &'a Resolved,
        body: &'a Bytes,
    ) -> AppResult<Checking<'a>> {
        let precondition = put_precondition(put)?;
        if let Some(key) = &put.external_key {
            validate_external_key(key)?;
        }
        if let Some(metadata) = &put.metadata {
            validate_metadata(metadata, self.rules.metadata_max_bytes)?;
        }
        let below = self.prefetched.below.get(resolved.physical.as_str());
        self.access.check_file_write(conn, resolved, below).await?;
        let inline_max_bytes = self.rules.inline_max_bytes;
        if body.len() > inline_max_bytes {
            return Err(AppError::too_large(format!(
                "item body exceeds the inline limit of {inline_max_bytes} bytes; use PUT"
            )));
        }
        let keyed = KeyedOperation::Put(&put.path);
        if let Some(done) = self.recorded_answer(put.key, keyed)? {
            return Ok(Checking::Answered(Ok(done)));
        }
        let existing = self.existing_file(resolved)?;
        // As `write_locked`: the precondition before the nodes below a new path.
        precondition.check(existing)?;
        reject_nodes_below(resolved, below, &self.prefetched.readable)?;
        let external_key = put.external_key.as_deref();
        self.ledger.check(
            &self.prefetched.recorded,
            &self.rules.op.ctx.actor,
            put.key.map(|key| (key, keyed)),
            external_key.map(|key| (key, &resolved.physical)),
        )?;
        self.ledger.put(put.key, external_key, resolved);
        let size = i64::try_from(body.len()).map_err(|_| {
            AppError::too_large("file size does not fit in a signed 64-bit integer")
        })?;
        Ok(Checking::Write(Checked::Put(CheckedPut {
            item,
            put,
            resolved,
            body,
            stored: Stored::inline(body.to_vec()),
            sha: Sha256::of(body),
            size,
            existing: existing.map(|(id, _)| id),
        })))
    }

    /// `DELETE`'s checks: a link at the path is refused, then the recorded key (replayed
    /// when the caller may still write there, as `recall` decides), the file and the
    /// caller's access to it, the precondition and the key.
    async fn delete<'a>(
        &mut self,
        conn: &mut PgConnection,
        item: &'a BatchItem,
        delete: &'a BatchDelete,
        resolved: &'a Resolved,
    ) -> AppResult<Checking<'a>> {
        let precondition = if_match_precondition(delete.if_match.as_ref())?;
        if resolved
            .node
            .as_ref()
            .is_some_and(|node| node.kind == NodeKind::Link)
        {
            self.access.check(conn, resolved, Need::Write).await?;
            return Err(AppError::invalid_request(LINK_AT_PATH_MESSAGE));
        }
        let keyed = KeyedOperation::Delete(&delete.path);
        if let Some(done) = self.recorded_answer(delete.key, keyed)? {
            match self.access.check(conn, resolved, Need::Write).await {
                Ok(_) => return Ok(Checking::Answered(Ok(done))),
                Err(error) if error.is_system_failure() => return Err(error),
                Err(_) => {}
            }
        }
        let (node, _) = self
            .access
            .check_existing_file(conn, resolved, Need::Write)
            .await?;
        let version = self.locked_version(node.id)?;
        precondition.check(Some((node.id, version)))?;
        self.ledger.check(
            &self.prefetched.recorded,
            &self.rules.op.ctx.actor,
            delete.key.map(|key| (key, keyed)),
            None,
        )?;
        self.ledger.delete(delete.key, node);
        Ok(Checking::Write(Checked::Delete(CheckedDelete {
            item,
            delete,
            resolved,
            node,
            links: self.prefetched.links_to(node.id),
        })))
    }

    /// The answer recorded under `key` for this same operation by this caller, if any.
    fn recorded_answer(
        &self,
        key: Option<Uuid>,
        keyed: KeyedOperation<'_>,
    ) -> AppResult<Option<ItemDone>> {
        let Some(key) = key else {
            return Ok(None);
        };
        match self
            .prefetched
            .recorded
            .state(key, &self.rules.op.ctx.actor, keyed)?
        {
            KeyState::Recorded(remembered) => replayed(remembered).map(Some),
            KeyState::Free | KeyState::Taken => Ok(None),
        }
    }

    /// The file a put replaces, with its locked version; `None` for a free path. Anything
    /// else at the path was refused by the access check.
    fn existing_file(&self, resolved: &Resolved) -> AppResult<Option<(NodeId, Version)>> {
        resolved
            .node
            .as_ref()
            .map(|node| Ok((node.id, self.locked_version(node.id)?)))
            .transpose()
    }

    fn locked_version(&self, id: NodeId) -> AppResult<Version> {
        self.prefetched
            .versions
            .get(&id)
            .copied()
            .ok_or_else(|| AppError::internal("a batch file has no locked version"))
    }
}

/// A recorded answer as the item first gave it.
fn replayed(remembered: Remembered) -> AppResult<ItemDone> {
    let entry = || -> AppResult<EntryMeta> {
        let body = remembered
            .body
            .clone()
            .ok_or_else(|| AppError::internal("recorded result has no body"))?;
        serde_json::from_value(body)
            .map_err(|error| AppError::internal_from("decoding a recorded result", error))
    };
    Ok(match remembered.outcome {
        KeyedOutcome::Created => ItemDone::Created(entry()?),
        KeyedOutcome::Updated => ItemDone::Replaced(entry()?),
        KeyedOutcome::Deleted => ItemDone::Deleted,
    })
}

/// The file at a resolved path, if a file is there.
fn file_id(resolved: &Resolved) -> Option<NodeId> {
    resolved
        .node
        .as_ref()
        .filter(|node| node.kind == NodeKind::File)
        .map(|node| node.id)
}

/// The physical path of the node holding each external key the puts name.
async fn key_holders(
    conn: &mut PgConnection,
    tenant: TenantId,
    items: &[BatchItem],
) -> AppResult<HashMap<String, String>> {
    let keys: Vec<&str> = items
        .iter()
        .filter_map(|item| match item {
            BatchItem::Put(put) => put.external_key.as_deref(),
            BatchItem::Delete(_) => None,
        })
        .collect();
    if keys.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, String)> = sqlx::query_as(KEY_HOLDERS_SQL)
        .bind(tenant)
        .bind(&keys)
        .fetch_all(&mut *conn)
        .await
        .db("key_holders")?;
    Ok(rows.into_iter().collect())
}

/// Step 3 of the run: the deletes, the updates, the inserts (which return their rows), then
/// one insert for the audit rows with the keys, and one for the snapshots. Each item is its
/// own change, as if sent alone.
async fn write_checked(
    conn: &mut PgConnection,
    op: &Operation,
    writes: &[&Checked<'_>],
    retention: Duration,
) -> AppResult<Vec<ItemDone>> {
    let tenant = op.tenant;
    let deletes: Vec<&CheckedDelete> = writes
        .iter()
        .filter_map(|write| match write {
            Checked::Delete(delete) => Some(delete),
            Checked::Put(_) => None,
        })
        .collect();
    let puts: Vec<&CheckedPut> = writes
        .iter()
        .filter_map(|write| match write {
            Checked::Put(put) => Some(put),
            Checked::Delete(_) => None,
        })
        .collect();
    delete_files(conn, tenant, &deletes).await?;
    let (updates, inserts): (Vec<&CheckedPut>, Vec<&CheckedPut>) =
        puts.iter().partition(|put| put.existing.is_some());
    let updated = update_files(conn, tenant, &op.ctx.actor, &updates).await?;
    let inserted = insert_files(conn, tenant, &op.ctx.actor, &inserts).await?;
    let inserted_ids: HashMap<String, NodeId> = inserted
        .iter()
        .map(|node| (node.path.as_str().to_owned(), node.id))
        .collect();
    let put_ids: Vec<NodeId> = puts
        .iter()
        .map(|put| match put.existing {
            Some(id) => Ok(id),
            None => inserted_ids
                .get(put.resolved.physical.as_str())
                .copied()
                .ok_or_else(|| AppError::internal("an inserted batch file has no id")),
        })
        .collect::<AppResult<_>>()?;
    let nodes: HashMap<NodeId, NodeRow> = updated
        .into_iter()
        .chain(inserted)
        .map(|node| (node.id, node))
        .collect();
    let written: HashMap<&str, (NodeId, &NodeRow)> = puts
        .iter()
        .zip(&put_ids)
        .map(|(put, id)| {
            let node = nodes
                .get(id)
                .ok_or_else(|| AppError::internal("a batch file is missing after its write"))?;
            Ok((put.resolved.physical.as_str(), (*id, node)))
        })
        .collect::<AppResult<_>>()?;

    let mut records = Vec::with_capacity(writes.len());
    let mut done = Vec::with_capacity(writes.len());
    for write in writes {
        match write {
            Checked::Put(put) => {
                let (id, node) = written_node(&written, put)?;
                let created = put.existing.is_none();
                records.push(ChangeRecord::content(
                    WriteKind::Replace.change_op(created),
                    id,
                    &put.resolved.physical,
                    node.carrier_id,
                    put.sha,
                    put.size,
                ));
                let entry = node.to_entry_after_change(&put.put.path);
                done.push(if created {
                    ItemDone::Created(entry)
                } else {
                    ItemDone::Replaced(entry)
                });
            }
            Checked::Delete(delete) => {
                let node = delete.node;
                records.push(ChangeRecord::delete(
                    node.id,
                    &delete.resolved.physical,
                    node.carrier_id,
                    node.content_sha256,
                    node.size_bytes,
                ));
                records.extend(
                    delete
                        .links
                        .iter()
                        .map(|link| ChangeRecord::unlink(link.id, &link.path, link.acl_node_id)),
                );
                done.push(ItemDone::Deleted);
            }
        }
    }
    let keys = item_keys(writes, &done)?;
    let change_ids: HashMap<NodeId, ChangeId> =
        record_changes_and_keys(conn, tenant, &op.ctx, &records, &keys, retention)
            .await?
            .into_iter()
            .collect();
    record_put_snapshots(conn, tenant, &puts, &written, &change_ids).await?;
    Ok(done)
}

fn written_node<'n>(
    written: &HashMap<&str, (NodeId, &'n NodeRow)>,
    put: &CheckedPut<'_>,
) -> AppResult<(NodeId, &'n NodeRow)> {
    written
        .get(put.resolved.physical.as_str())
        .copied()
        .ok_or_else(|| AppError::internal("a batch file is missing after its write"))
}

/// Deletes the files; the foreign-key cascade removes the links to them, which the checks
/// read beforehand (`CheckedDelete::links`).
async fn delete_files(
    conn: &mut PgConnection,
    tenant: TenantId,
    deletes: &[&CheckedDelete<'_>],
) -> AppResult<()> {
    if deletes.is_empty() {
        return Ok(());
    }
    let ids: Vec<NodeId> = deletes.iter().map(|delete| delete.node.id).collect();
    sqlx::query(DELETE_NODES_SQL)
        .bind(tenant)
        .bind(&ids)
        .execute(&mut *conn)
        .await
        .db("delete_files")?;
    Ok(())
}

async fn update_files(
    conn: &mut PgConnection,
    tenant: TenantId,
    actor: &str,
    updates: &[&CheckedPut<'_>],
) -> AppResult<Vec<NodeRow>> {
    if updates.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<NodeId> = updates.iter().filter_map(|put| put.existing).collect();
    let texts: Vec<Option<&str>> = updates.iter().map(|put| put.text()).collect();
    let bytes: Vec<Option<&[u8]>> = updates.iter().map(|put| put.bytes()).collect();
    let shas: Vec<Sha256> = updates.iter().map(|put| put.sha).collect();
    let sizes: Vec<i64> = updates.iter().map(|put| put.size).collect();
    let media: Vec<Option<String>> = updates.iter().map(|put| put.media_type()).collect();
    let metadata: Vec<Option<&serde_json::Value>> = updates
        .iter()
        .map(|put| put.put.metadata.as_ref())
        .collect();
    let keys: Vec<Option<&str>> = updates
        .iter()
        .map(|put| put.put.external_key.as_deref())
        .collect();
    sqlx::query_as(sqlx::AssertSqlSafe(update_files_returning_sql()))
        .bind(tenant)
        .bind(&ids)
        .bind(&texts)
        .bind(&bytes)
        .bind(&shas)
        .bind(&sizes)
        .bind(&media)
        .bind(&metadata)
        .bind(&keys)
        .bind(actor)
        .fetch_all(&mut *conn)
        .await
        .db("update_files")
}

/// Inserts every new file; returns the rows as written, in no order.
async fn insert_files(
    conn: &mut PgConnection,
    tenant: TenantId,
    actor: &str,
    inserts: &[&CheckedPut<'_>],
) -> AppResult<Vec<NodeRow>> {
    if inserts.is_empty() {
        return Ok(Vec::new());
    }
    let paths: Vec<&str> = inserts
        .iter()
        .map(|put| put.resolved.physical.as_str())
        .collect();
    let carriers: Vec<CarrierId> = inserts.iter().map(|put| put.resolved.carrier_id).collect();
    let texts: Vec<Option<&str>> = inserts.iter().map(|put| put.text()).collect();
    let bytes: Vec<Option<&[u8]>> = inserts.iter().map(|put| put.bytes()).collect();
    let shas: Vec<Sha256> = inserts.iter().map(|put| put.sha).collect();
    let sizes: Vec<i64> = inserts.iter().map(|put| put.size).collect();
    let media: Vec<Option<String>> = inserts.iter().map(|put| put.media_type()).collect();
    let metadata: Vec<Option<&serde_json::Value>> = inserts
        .iter()
        .map(|put| put.put.metadata.as_ref())
        .collect();
    let keys: Vec<Option<&str>> = inserts
        .iter()
        .map(|put| put.put.external_key.as_deref())
        .collect();
    sqlx::query_as(sqlx::AssertSqlSafe(insert_files_returning_sql()))
        .bind(tenant)
        .bind(&paths)
        .bind(&carriers)
        .bind(&texts)
        .bind(&bytes)
        .bind(&shas)
        .bind(&sizes)
        .bind(&media)
        .bind(&metadata)
        .bind(&keys)
        .bind(actor)
        .fetch_all(&mut *conn)
        .await
        .db("insert_files")
}

/// One insert for the snapshots of the puts under a snapshot setting.
async fn record_put_snapshots(
    conn: &mut PgConnection,
    tenant: TenantId,
    puts: &[&CheckedPut<'_>],
    written: &HashMap<&str, (NodeId, &NodeRow)>,
    change_ids: &HashMap<NodeId, ChangeId>,
) -> AppResult<()> {
    let mut snapshots = Vec::new();
    for put in puts.iter().filter(|put| put.resolved.keeps_snapshots) {
        let (id, node) = written_node(written, put)?;
        let change_id = *change_ids
            .get(&id)
            .ok_or_else(|| AppError::internal("a batch change has no id"))?;
        snapshots.push(SnapshotRecord {
            change_id,
            node_id: id,
            carrier_id: node.carrier_id,
            content: Some(put.body),
            blob_sha256: None,
            content_sha256: put.sha,
            size_bytes: put.size,
        });
    }
    record_snapshots(conn, tenant, &snapshots).await
}

/// The answers of the keyed items, as `remember` records each.
fn item_keys<'a>(writes: &[&'a Checked<'_>], done: &[ItemDone]) -> AppResult<Vec<KeyRecord<'a>>> {
    let mut records = Vec::new();
    for (write, done) in writes.iter().zip(done) {
        let Some(key) = write.item().key() else {
            continue;
        };
        let (keyed, outcome, body) = match (write, done) {
            (Checked::Put(put), ItemDone::Created(entry)) => (
                KeyedOperation::Put(&put.put.path),
                KeyedOutcome::Created,
                Some(to_json(entry)?),
            ),
            (Checked::Put(put), ItemDone::Replaced(entry)) => (
                KeyedOperation::Put(&put.put.path),
                KeyedOutcome::Updated,
                Some(to_json(entry)?),
            ),
            (Checked::Delete(delete), ItemDone::Deleted) => (
                KeyedOperation::Delete(&delete.delete.path),
                KeyedOutcome::Deleted,
                None,
            ),
            _ => {
                return Err(AppError::internal(
                    "a batch item's result does not match it",
                ));
            }
        };
        records.push(KeyRecord {
            key,
            keyed,
            outcome,
            body,
        });
    }
    Ok(records)
}
