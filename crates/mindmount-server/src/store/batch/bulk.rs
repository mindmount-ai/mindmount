//! The bulk run of `POST /v1/batch` under its path locks: every item checked with a few
//! queries for all of them, then the items that passed written by a few `unnest` statements
//! under one savepoint, and one by one only when one of those statements fails.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use mindmount_proto::api::{BatchDelete, BatchItem, BatchPut};
use mindmount_proto::ids::{CarrierId, ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind, VersionKind};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use super::run::{ItemDone, if_match_precondition, put_precondition, run_one_by_one};
use crate::app::AppState;
use crate::blobs::BlobKey;
use crate::error::{AppError, AppResult, DbContext};
use crate::ingest::Stored;
use crate::jobs::database_cutoff;
use crate::store::access::{Access, Need, Readable, check_requested_path};
use crate::store::audit::{ChangeRecord, record_changes};
use crate::store::edit::validate_metadata;
use crate::store::external_key::validate_external_key;
use crate::store::files::LINK_AT_PATH_MESSAGE;
use crate::store::folder_versions::{AffectedFolders, FolderEnds, lock_folders, update_folders};
use crate::store::history_policy::HistoryPolicy;
use crate::store::idempotency::{
    KeyRecord, KeyState, KeyedOperation, KeyedOutcome, RecordedKeys, Remembered, recall_keys,
    remember_keys, to_json,
};
use crate::store::ids::{Sha256, TenantId};
use crate::store::media::guess_media_type;
use crate::store::node::{LockedFile, NodeRow, fetch_nodes};
use crate::store::object_queue::release_keys;
use crate::store::operation::Operation;
use crate::store::resolver::Resolved;
use crate::store::versions::{
    Ending, MergeItem, NewVersion, end_newest_many, record_versions, try_merge_many,
};
use crate::store::write::{
    NEW_FILE_COLUMNS, NodeBelow, WriteKind, WriteSettings, nodes_below, reject_nodes_below,
};

/// The files a batch replaces or deletes, row-locked and read as `locked_file` reads one.
pub const LOCK_VERSIONS_SQL: &str = "SELECT id, version, object_key, history_change_id FROM nodes
 WHERE tenant_id = $1 AND id = ANY($2) FOR UPDATE";

/// The node holding each of the external keys in `$2`.
pub const KEY_HOLDERS_SQL: &str =
    "SELECT external_key, path FROM nodes WHERE tenant_id = $1 AND external_key = ANY($2)";

/// The links to the files in `$2`, which the foreign-key cascade removes with them.
pub const LINKS_TO_SQL: &str = "SELECT id, path, acl_node_id, target_id FROM nodes
 WHERE tenant_id = $1 AND target_id = ANY($2)";

pub const DELETE_NODES_SQL: &str = "DELETE FROM nodes WHERE tenant_id = $1 AND id = ANY($2)";

/// The replaced files, as `upsert_node` updates one: inline content by the upload rule,
/// `None` attributes kept.
pub const UPDATE_FILES_SQL: &str = "UPDATE nodes n
 SET content_text = u.text, content_bytes = u.bytes, object_key = NULL,
     content_sha256 = u.sha, size_bytes = u.size, media_type = coalesce(u.media, n.media_type),
     metadata = coalesce(u.meta, n.metadata), external_key = coalesce(u.ekey, n.external_key),
     version = n.version + 1, modified_by = $10, modified_at = now()
 FROM unnest($2::uuid[], $3::text[], $4::bytea[], $5::bytea[], $6::bigint[], $7::text[],
             $8::jsonb[], $9::text[]) AS u(id, text, bytes, sha, size, media, meta, ekey)
 WHERE n.tenant_id = $1 AND n.id = u.id";

/// What the batch's checks read once for all items, under the locks.
struct Prefetched {
    readable: Readable,
    /// For each new physical path with nodes under it, one such node (`nodes_below`).
    below: HashMap<String, NodeBelow>,
    locked: HashMap<NodeId, LockedFile>,
    recorded: RecordedKeys,
}

/// Runs the items in bulk under locks the caller holds: one result per item, in order. An
/// item that failed to resolve keeps that error.
pub(super) async fn run_in_bulk(
    conn: &mut PgConnection,
    state: &AppState,
    op: &Operation,
    items: &[BatchItem],
    resolved: &[AppResult<Resolved>],
    bodies: &HashMap<String, Bytes>,
    inline_max_bytes: usize,
) -> AppResult<Vec<AppResult<ItemDone>>> {
    let settings = WriteSettings::from_config(&state.config);
    let keys: Vec<Uuid> = items.iter().filter_map(BatchItem::key).collect();
    let cutoff = if keys.is_empty() {
        None
    } else {
        Some(database_cutoff(conn, settings.idempotency_retention).await?)
    };
    let checks = ItemChecks {
        op,
        inline_max_bytes,
        metadata_max_bytes: state.config.limits.metadata.metadata_header_max_bytes,
    };
    let checked = checks
        .check_all(conn, items, resolved, bodies, &keys, cutoff)
        .await?;
    let writes: Vec<&Checked> = checked
        .iter()
        .filter_map(|outcome| match outcome {
            Checking::Write(write) => Some(write),
            Checking::Answered(_) => None,
        })
        .collect();
    let bulk = BulkWrite {
        op,
        delete_grace: settings.delete_grace,
        cutoff,
    };
    let mut written = write_or_fall_back(conn, state, &bulk, &writes, bodies, inline_max_bytes)
        .await?
        .into_iter();
    checked
        .into_iter()
        .map(|outcome| match outcome {
            Checking::Answered(answer) => Ok(answer),
            Checking::Write(_) => written
                .next()
                .ok_or_else(|| AppError::internal("a checked batch item has no result")),
        })
        .collect()
}

/// What the bulk write of the checked items needs besides the items.
struct BulkWrite<'o> {
    op: &'o Operation,
    /// How long an object whose last reference the batch removes waits before it is deleted.
    delete_grace: Duration,
    /// The idempotency retention cutoff, read when an item carries a key.
    cutoff: Option<DateTime<Utc>>,
}

/// Writes the checked items under one savepoint. If a statement fails (a race the checks
/// could not see, such as an external key another writer took meanwhile), the savepoint is
/// rolled back and each item runs alone through the single-file code, its error its result.
/// A deadlock or a serialization failure ends the batch instead: `with_locked_retry` runs
/// the whole batch again in a fresh transaction.
async fn write_or_fall_back(
    conn: &mut PgConnection,
    state: &AppState,
    bulk: &BulkWrite<'_>,
    writes: &[&Checked<'_>],
    bodies: &HashMap<String, Bytes>,
    inline_max_bytes: usize,
) -> AppResult<Vec<AppResult<ItemDone>>> {
    if writes.is_empty() {
        return Ok(Vec::new());
    }
    let op = bulk.op;
    let mut savepoint = conn.begin().await?;
    match write_checked(&mut savepoint, bulk, writes).await {
        Ok(done) => {
            savepoint.commit().await?;
            Ok(done.into_iter().map(Ok).collect())
        }
        Err(error) if error.is_transaction_conflict() => {
            savepoint.rollback().await?;
            Err(error)
        }
        Err(error) => {
            savepoint.rollback().await?;
            tracing::info!(
                error = %error.report(),
                "a bulk write of a batch failed; writing its items one by one"
            );
            let pending: Vec<(&BatchItem, AppResult<&Resolved>)> = writes
                .iter()
                .map(|write| (write.item(), Ok(write.resolved())))
                .collect();
            run_one_by_one(conn, state, op, &pending, bodies, inline_max_bytes).await
        }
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
    /// Text or bytes, by the upload rule (`Stored::inline`).
    stored: Stored,
    sha: Sha256,
    size: i64,
    /// The file it replaces; `None` for a new file.
    existing: Option<NodeId>,
    /// The S3 object of the content it replaces, read under the row lock.
    replaced_key: Option<BlobKey>,
    /// The replaced file's newest version, read under the row lock.
    newest: Option<ChangeId>,
}

impl CheckedPut<'_> {
    /// The policy it is versioned under: a create, or a save with new content, in a folder
    /// versioned now.
    fn versioned(&self) -> Option<&HistoryPolicy> {
        let same_content = self
            .resolved
            .node
            .as_ref()
            .is_some_and(|old| old.content_sha256 == Some(self.sha));
        self.resolved
            .history
            .as_ref()
            .filter(|_| self.existing.is_none() || !same_content)
    }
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
    /// The S3 object of its content, read under the row lock.
    object_key: Option<BlobKey>,
    /// Its newest version, read under the row lock.
    newest: Option<ChangeId>,
}

/// The rules every item is checked against.
struct ItemChecks<'o> {
    op: &'o Operation,
    inline_max_bytes: usize,
    metadata_max_bytes: usize,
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
        keys: &[Uuid],
        cutoff: Option<DateTime<Utc>>,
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
        let prefetched = self
            .prefetch(conn, &mut access, items, &routed, keys, cutoff)
            .await?;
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

    /// One query each, for all items: the caller's permissions on every carrier the items
    /// reach (and the links on the way), the readable carriers, the nodes below new paths,
    /// the current versions (row-locked), and the recorded keys.
    async fn prefetch(
        &self,
        conn: &mut PgConnection,
        access: &mut Access<'_>,
        items: &[BatchItem],
        routed: &[AppResult<&Resolved>],
        keys: &[Uuid],
        cutoff: Option<DateTime<Utc>>,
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
        let below = nodes_below(conn, self.op.tenant, &new_paths, &readable).await?;
        let locked = locked_files(conn, self.op.tenant, &reached).await?;
        let recorded = match cutoff {
            Some(cutoff) => recall_keys(conn, self.op.tenant, keys, cutoff).await?,
            None => RecordedKeys::default(),
        };
        Ok(Prefetched {
            readable,
            below,
            locked,
            recorded,
        })
    }
}

impl Prefetched {
    /// The file a put replaces, as it was locked; `None` for a free path. Anything else at
    /// the path was refused by the access check.
    fn existing_file(&self, resolved: &Resolved) -> AppResult<Option<(NodeId, &LockedFile)>> {
        resolved
            .node
            .as_ref()
            .map(|node| Ok((node.id, self.locked_file(node.id)?)))
            .transpose()
    }

    fn locked_file(&self, id: NodeId) -> AppResult<&LockedFile> {
        self.locked
            .get(&id)
            .ok_or_else(|| AppError::internal("a batch file has no locked row"))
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
        let existing = self.prefetched.existing_file(resolved)?;
        // As `write_locked`: the precondition before the nodes below a new path.
        precondition.check(existing.map(|(id, locked)| (id, locked.version)))?;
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
            stored: Stored::inline(body.to_vec()),
            sha: Sha256::of(body),
            size,
            existing: existing.map(|(id, _)| id),
            replaced_key: existing.and_then(|(_, locked)| locked.object_key.clone()),
            newest: existing.and_then(|(_, locked)| locked.history_change_id),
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
        let locked = self.prefetched.locked_file(node.id)?;
        precondition.check(Some((node.id, locked.version)))?;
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
            object_key: locked.object_key.clone(),
            newest: locked.history_change_id,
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

/// A row of `LOCK_VERSIONS_SQL`.
#[derive(sqlx::FromRow)]
struct LockedFileRow {
    id: NodeId,
    #[sqlx(flatten)]
    file: LockedFile,
}

/// Every file the items reached, row-locked (`locked_file` for all of them at once).
async fn locked_files(
    conn: &mut PgConnection,
    tenant: TenantId,
    reached: &[&Resolved],
) -> AppResult<HashMap<NodeId, LockedFile>> {
    let ids: Vec<NodeId> = reached
        .iter()
        .filter_map(|r| r.node.as_ref())
        .filter(|node| node.kind == NodeKind::File)
        .map(|node| node.id)
        .collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<LockedFileRow> = sqlx::query_as(LOCK_VERSIONS_SQL)
        .bind(tenant)
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await
        .db("locked_files")?;
    Ok(rows.into_iter().map(|row| (row.id, row.file)).collect())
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

/// A link removed with the file it targets.
#[derive(sqlx::FromRow)]
struct LinkToFile {
    id: NodeId,
    path: FsPath,
    acl_node_id: CarrierId,
    target_id: NodeId,
}

/// Step 3 of the run: the deletes, the updates, the inserts, one insert for the audit rows,
/// the history statements (`record_batch_history`, which ends with the release of the S3
/// content the batch removed, one call for the batch), then one insert for the keys. Each
/// item is its own change, as if sent alone.
async fn write_checked(
    conn: &mut PgConnection,
    bulk: &BulkWrite<'_>,
    writes: &[&Checked<'_>],
) -> AppResult<Vec<ItemDone>> {
    let op = bulk.op;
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
    let links = delete_files(conn, tenant, &deletes).await?;
    let (updates, inserts): (Vec<&CheckedPut>, Vec<&CheckedPut>) =
        puts.iter().partition(|put| put.existing.is_some());
    update_files(conn, tenant, &op.ctx.actor, &updates).await?;
    let inserted = insert_files(conn, tenant, &op.ctx.actor, &inserts).await?;
    let put_ids: Vec<NodeId> = puts
        .iter()
        .map(|put| match put.existing {
            Some(id) => Ok(id),
            None => inserted
                .get(put.resolved.physical.as_str())
                .copied()
                .ok_or_else(|| AppError::internal("an inserted batch file has no id")),
        })
        .collect::<AppResult<_>>()?;
    let nodes: HashMap<NodeId, NodeRow> = fetch_nodes(conn, tenant, &put_ids)
        .await?
        .into_iter()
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
                    links
                        .iter()
                        .filter(|link| link.target_id == node.id)
                        .map(|link| ChangeRecord::unlink(link.id, &link.path, link.acl_node_id)),
                );
                done.push(ItemDone::Deleted);
            }
        }
    }
    let changes: HashMap<NodeId, ChangeId> = record_changes(conn, tenant, &op.ctx, &records)
        .await?
        .into_iter()
        .collect();
    let history = BatchHistory {
        puts: &puts,
        put_ids: &put_ids,
        deletes: &deletes,
        links: &links,
        changes: &changes,
    };
    record_batch_history(conn, bulk, &history).await?;
    remember_items(conn, op, writes, &done, bulk.cutoff).await?;
    Ok(done)
}

/// A batch as its history step needs it, once its rows are written and audited.
struct BatchHistory<'b, 'a> {
    puts: &'b [&'b CheckedPut<'a>],
    /// Each put's node, in the order of `puts`.
    put_ids: &'b [NodeId],
    deletes: &'b [&'b CheckedDelete<'a>],
    /// The links the deletes removed with their targets.
    links: &'b [LinkToFile],
    changes: &'b HashMap<NodeId, ChangeId>,
}

/// The history statements of a batch (spec 5), each item by the rules of its single request,
/// each statement run only when an item needs it: the folder locks, one merge statement for
/// the saves that may merge, one insert for the new versions (creates, saves that did not
/// merge, delete versions), one statement to end the newest version of the items not
/// versioned now, one for the folders a create or a delete starts or ends, and last one
/// release of the keys that lost a reference. A batch's content is inline, so it adds no key
/// reference and takes no key lock up front: the release locks its own keys.
async fn record_batch_history(
    conn: &mut PgConnection,
    bulk: &BulkWrite<'_>,
    history: &BatchHistory<'_, '_>,
) -> AppResult<()> {
    let op = bulk.op;
    let tenant = op.tenant;
    let BatchHistory {
        puts,
        put_ids,
        deletes,
        links,
        changes,
    } = *history;
    let change_of = |node: NodeId| {
        changes
            .get(&node)
            .copied()
            .ok_or_else(|| AppError::internal("a batch item has no change"))
    };

    let mut folders = AffectedFolders::default();
    for put in puts.iter().filter(|put| put.existing.is_none()) {
        folders.add(&put.resolved.policies, &[&put.resolved.physical]);
    }
    for delete in deletes {
        folders.add(&delete.resolved.policies, &[&delete.resolved.physical]);
    }
    let link_paths: Vec<&FsPath> = links.iter().map(|link| &link.path).collect();
    folders.add_removed_links(conn, tenant, &link_paths).await?;
    let folders = folders.into_vec();
    let folder_paths: Vec<&FsPath> = folders.iter().map(|folder| &folder.path).collect();
    lock_folders(conn, tenant, &folder_paths).await?;

    let merges: Vec<MergeItem<'_>> = puts
        .iter()
        .zip(put_ids)
        .filter(|(put, _)| put.versioned().is_some())
        .filter_map(|(put, id)| {
            Some(MergeItem {
                node: *id,
                newest: put.newest?,
                actor: &op.ctx.actor,
            })
        })
        .collect();
    let merged = try_merge_many(conn, tenant, &merges).await?;

    let mut versions = Vec::new();
    let mut endings = Vec::new();
    for (put, id) in puts.iter().zip(put_ids) {
        let change_id = change_of(*id)?;
        match put.versioned() {
            Some(_) if merged.contains_key(id) => {}
            Some(policy) => versions.push(NewVersion {
                change_id,
                node_id: *id,
                path: &put.resolved.physical,
                kind: match put.existing {
                    Some(_) => VersionKind::Save,
                    None => VersionKind::Create,
                },
                sha: Some(put.sha),
                size: Some(put.size),
                policy,
                ends_at_start: false,
                previous: put.newest,
            }),
            None if put.resolved.history.is_none() => endings.push(Ending {
                node: *id,
                newest: put.newest,
                ending: change_id,
            }),
            None => {}
        }
    }
    for delete in deletes {
        let id = delete.node.id;
        let change_id = change_of(id)?;
        match &delete.resolved.history {
            Some(policy) => versions.push(NewVersion {
                change_id,
                node_id: id,
                path: &delete.resolved.physical,
                kind: VersionKind::Delete,
                sha: None,
                size: None,
                policy,
                ends_at_start: true,
                previous: delete.newest,
            }),
            None => endings.push(Ending {
                node: id,
                newest: delete.newest,
                ending: change_id,
            }),
        }
    }
    record_versions(conn, tenant, &versions).await?;
    end_newest_many(conn, tenant, &endings).await?;
    if let Some(last) = changes.values().copied().max() {
        update_folders(conn, tenant, last, &folders, FolderEnds::NONE_REMOVED).await?;
    }

    let mut released: Vec<&BlobKey> = deletes
        .iter()
        .filter_map(|delete| delete.object_key.as_ref())
        .chain(puts.iter().filter_map(|put| put.replaced_key.as_ref()))
        .collect();
    for key in merged.values().flatten() {
        if !released.contains(&key) {
            released.push(key);
        }
    }
    release_keys(conn, tenant, &released, bulk.delete_grace).await?;
    Ok(())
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

/// Deletes the files and returns the links that targeted them, which the foreign-key cascade
/// removed with them.
async fn delete_files(
    conn: &mut PgConnection,
    tenant: TenantId,
    deletes: &[&CheckedDelete<'_>],
) -> AppResult<Vec<LinkToFile>> {
    if deletes.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<NodeId> = deletes.iter().map(|delete| delete.node.id).collect();
    let links: Vec<LinkToFile> = sqlx::query_as(LINKS_TO_SQL)
        .bind(tenant)
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await
        .db("links_to_files")?;
    sqlx::query(DELETE_NODES_SQL)
        .bind(tenant)
        .bind(&ids)
        .execute(&mut *conn)
        .await
        .db("delete_files")?;
    Ok(links)
}

async fn update_files(
    conn: &mut PgConnection,
    tenant: TenantId,
    actor: &str,
    updates: &[&CheckedPut<'_>],
) -> AppResult<()> {
    if updates.is_empty() {
        return Ok(());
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
    sqlx::query(UPDATE_FILES_SQL)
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
        .execute(&mut *conn)
        .await
        .db("update_files")?;
    Ok(())
}

/// Inserts every new file; returns its id by physical path.
async fn insert_files(
    conn: &mut PgConnection,
    tenant: TenantId,
    actor: &str,
    inserts: &[&CheckedPut<'_>],
) -> AppResult<HashMap<String, NodeId>> {
    if inserts.is_empty() {
        return Ok(HashMap::new());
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
    let rows: Vec<(String, NodeId)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO nodes ({NEW_FILE_COLUMNS})
         SELECT $1, u.path, 'file', u.acl, u.ekey, u.text, u.bytes, NULL::bytea, u.sha, u.size,
                u.media, coalesce(u.meta, '{{}}'::jsonb), $11, $11
         FROM unnest($2::text[], $3::uuid[], $4::text[], $5::bytea[], $6::bytea[],
                     $7::bigint[], $8::text[], $9::jsonb[], $10::text[])
              AS u(path, acl, text, bytes, sha, size, media, meta, ekey)
         RETURNING path, id"
    )))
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
    .db("insert_files")?;
    Ok(rows.into_iter().collect())
}

/// One insert for the answers of the keyed items, as `remember` records each.
async fn remember_items(
    conn: &mut PgConnection,
    op: &Operation,
    writes: &[&Checked<'_>],
    done: &[ItemDone],
    cutoff: Option<DateTime<Utc>>,
) -> AppResult<()> {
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
    if records.is_empty() {
        return Ok(());
    }
    let cutoff = cutoff.ok_or_else(|| AppError::internal("keyed items without a cutoff"))?;
    remember_keys(conn, op.tenant, &op.ctx, &records, cutoff).await
}
