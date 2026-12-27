//! `POST /v1/batch`: the request-shape checks and the run, one tenant transaction that answers
//! each item as its single-file route would.

use std::collections::{HashMap, HashSet};

use bytes::Bytes;
use mindmount_proto::api::{BatchDelete, BatchItem, BatchPut};
use mindmount_proto::limits::BATCH_MAX_ITEMS;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use super::bulk::check_and_write;
use super::first_nesting_ancestor;
use crate::app::AppState;
use crate::config::TenantDefaults;
use crate::db::Opening;
use crate::error::{AppError, AppResult};
use crate::ingest::{Ingested, Stored, content_hash_of};
use crate::store::access::{Access, check_requested_path};
use crate::store::advisory_locks::{lock_paths, lock_paths_reading_settings};
use crate::store::edit::validate_metadata;
use crate::store::external_key::validate_external_key;
use crate::store::files::delete_and_remember;
use crate::store::ids::TenantId;
use crate::store::locking::{LockTarget, Locked, TxEnd, with_locked_attempt};
use crate::store::media::guess_media_type;
use crate::store::object_queue::queue_dropped;
use crate::store::operation::Operation;
use crate::store::preconditions::Precondition;
use crate::store::resolver::{FollowFinal, Resolved, resolve_targets};
use crate::store::settings;
use crate::store::write::{
    WriteContent, WriteKind, WriteRequest, WriteSettings, write_and_remember,
};
use crate::tenancy::EffectiveSettings;

/// The only `if_none_match` a put takes: the file must not exist.
const ANY_ETAG: &str = "*";

/// A batch changes how it locks at most once and how it writes at most once, so it ends
/// within three attempts.
const MAX_BATCH_ATTEMPTS: usize = 3;

/// `too_large` for more items than one batch may carry; checked as soon as the item list is
/// read, before any body part.
pub fn check_item_count(count: usize) -> AppResult<()> {
    if count > BATCH_MAX_ITEMS {
        return Err(AppError::too_large(format!(
            "at most {BATCH_MAX_ITEMS} items per batch"
        )));
    }
    Ok(())
}

/// Refuses a batch whose shape is wrong, before any database work: the body parts against
/// the puts that name them, the preconditions, and the paths (the root, the same path twice,
/// a path at or above another item's). The item count (`check_item_count`) and the byte cap
/// are checked while the request is read.
pub fn check_batch_shape(items: &[BatchItem], bodies: &HashMap<String, Bytes>) -> AppResult<()> {
    if items.is_empty() {
        return Err(AppError::invalid_request("items must not be empty"));
    }
    let mut named = HashSet::new();
    let mut paths = HashSet::new();
    for (index, item) in items.iter().enumerate() {
        check_item_shape(item, bodies, &mut named).map_err(|error| error.with_item_index(index))?;
        if !paths.insert(item.path()) {
            return Err(
                AppError::invalid_request("the same path twice in a batch").with_item_index(index)
            );
        }
    }
    if let Some(unnamed) = bodies.keys().find(|name| !named.contains(name.as_str())) {
        return Err(AppError::invalid_request(format!(
            "no item names the part {unnamed:?}"
        )));
    }
    if let Some(index) = first_nesting_ancestor(items.iter().map(BatchItem::path)) {
        return Err(
            AppError::invalid_request("a batch path is at or above another item's path")
                .with_item_index(index),
        );
    }
    Ok(())
}

/// One item's shape; `named` collects the body parts the puts name.
fn check_item_shape<'a>(
    item: &'a BatchItem,
    bodies: &HashMap<String, Bytes>,
    named: &mut HashSet<&'a str>,
) -> AppResult<()> {
    if item.path().is_root() {
        return Err(AppError::invalid_request("a batch item cannot be the root"));
    }
    let BatchItem::Put(put) = item else {
        return Ok(());
    };
    if !bodies.contains_key(&put.body) {
        return Err(AppError::invalid_request(format!(
            "no part named {:?}",
            put.body
        )));
    }
    if !named.insert(&put.body) {
        return Err(AppError::invalid_request(format!(
            "two items name the part {:?}",
            put.body
        )));
    }
    match &put.if_none_match {
        Some(_) if put.if_match.is_some() => Err(AppError::invalid_request(
            "if_none_match and if_match cannot be combined",
        )),
        Some(value) if value != ANY_ETAG => Err(AppError::invalid_request(
            "a put accepts only if_none_match: \"*\"",
        )),
        _ => Ok(()),
    }
}

/// What an item did, as its single-file route answers it.
#[derive(Debug)]
pub enum ItemDone {
    Created(EntryMeta),
    Replaced(EntryMeta),
    Deleted,
}

/// A batch's answer: the tenant's inline limit as read in its transaction, and one result
/// per item, in request order.
pub struct BatchRun {
    pub inline_max_bytes: u64,
    pub results: Vec<AppResult<ItemDone>>,
}

/// Runs a batch that passed `check_batch_shape` in one tenant transaction: every path
/// locked in one sorted pass, every item checked in bulk, and the items that pass written in
/// bulk with no savepoint, so a refused item is left out alone and answered with its error.
///
/// The first attempt locks the requested paths before it resolves them, and resolves once
/// (`LockRequested`). An item that crosses a link may reach a physical path that attempt did
/// not lock, so the attempt rolls back and a fresh one resolves, locks the physical paths and
/// resolves again (`LockItems`), as every batch did before.
///
/// A write statement that fails (a race the checks could not see) aborts the transaction, so
/// the attempt rolls back and a fresh one runs the same checks and writes the items that pass
/// one by one, each under its own savepoint, its error its result. Its checks see what other
/// writers committed meanwhile: an idempotency key one of them recorded is recalled, as the
/// single-file routes recall it.
pub async fn run_batch(
    state: &AppState,
    op: &Operation,
    items: &[BatchItem],
    bodies: &HashMap<String, Bytes>,
) -> AppResult<BatchRun> {
    let targets: Vec<(&FsPath, FollowFinal)> = items
        .iter()
        .map(|item| (item.path(), follow_mode(item)))
        .collect();
    let batch = Batch {
        state,
        op,
        items,
        bodies,
        targets: &targets,
    };
    let (mut lock, mut write) = (LockMode::RequestedFirst, WriteMode::Bulk);
    for _ in 0..MAX_BATCH_ATTEMPTS {
        match batch.attempt(lock, write).await? {
            Attempt::Done(run) => return Ok(run),
            Attempt::LinkCrossed => lock = LockMode::ResolveTwice,
            Attempt::BulkFailed(error) => {
                tracing::info!(
                    error = %error.report(),
                    "a bulk write of a batch failed; writing its items one by one"
                );
                write = WriteMode::OneByOne;
            }
        }
    }
    Err(AppError::internal(
        "a batch changed how it runs more often than it can",
    ))
}

/// How an attempt of a batch locks its paths.
#[derive(Debug, Clone, Copy)]
enum LockMode {
    /// Lock the requested paths, then resolve once (`LockRequested`).
    RequestedFirst,
    /// Resolve, lock the physical paths, resolve again (`LockItems`).
    ResolveTwice,
}

/// How an attempt of a batch writes the items that passed their checks.
#[derive(Debug, Clone, Copy)]
pub(super) enum WriteMode {
    /// A few statements for all of them, with no savepoint.
    Bulk,
    /// Through the single-file code one by one, each under its own savepoint, after a bulk
    /// write failed.
    OneByOne,
}

/// How an attempt ended: with the batch's answer, or rolled back to run again another way.
enum Attempt {
    Done(BatchRun),
    /// An item crossed a link: run again with `LockMode::ResolveTwice`.
    LinkCrossed,
    /// A bulk write statement failed: run again with `WriteMode::OneByOne`.
    BulkFailed(AppError),
}

/// What every attempt of one batch runs with.
#[derive(Clone, Copy)]
struct Batch<'a> {
    state: &'a AppState,
    op: &'a Operation,
    items: &'a [BatchItem],
    bodies: &'a HashMap<String, Bytes>,
    targets: &'a [(&'a FsPath, FollowFinal)],
}

impl Batch<'_> {
    /// How each attempt's transaction plans its statements. A batch of puts runs its
    /// statements on generic plans, so they are not planned again on every call. A batch
    /// with a delete leaves the choice to Postgres: the foreign-key checks of a node delete
    /// run under the same setting, and a generic plan of the carrier check
    /// (`acl_node_id = $2`) estimates that a typical carrier carries the whole tenant, so it
    /// reads the tenant's partition for each deleted node (about 7 ms a node in a tenant of
    /// 20,000 nodes on one carrier). A custom plan reaches the carrier index.
    fn opening(&self) -> Opening {
        let deletes = self
            .items
            .iter()
            .any(|item| matches!(item, BatchItem::Delete(_)));
        if deletes {
            Opening::Plain
        } else {
            Opening::GenericPlans
        }
    }

    /// One attempt in its own transaction.
    async fn attempt(&self, lock: LockMode, write: WriteMode) -> AppResult<Attempt> {
        let targets = self.targets;
        let defaults = &self.state.config.limits.tenant_defaults;
        match lock {
            LockMode::RequestedFirst => {
                self.attempt_locking(LockRequested { targets, defaults }, write)
                    .await
            }
            LockMode::ResolveTwice => self.attempt_locking(LockItems { targets }, write).await,
        }
    }

    async fn attempt_locking(
        &self,
        target: impl LockTarget<Locked = BatchLocked>,
        write: WriteMode,
    ) -> AppResult<Attempt> {
        let batch = *self;
        let Self { state, op, .. } = batch;
        let defaults = &state.config.limits.tenant_defaults;
        with_locked_attempt(
            state,
            op.tenant,
            target,
            "the batch",
            batch.opening(),
            |Locked { tx, resolved, .. }| {
                Box::pin(async move {
                    if resolved.link_crossed {
                        return Ok(TxEnd::RollBack(Attempt::LinkCrossed));
                    }
                    let inline_max_bytes = match &resolved.settings {
                        Some(settings) => settings.inline_max_bytes,
                        None => {
                            settings::effective(tx, op.tenant, defaults)
                                .await?
                                .inline_max_bytes
                        }
                    };
                    batch
                        .run_resolved(tx, &resolved.items, inline_max_bytes, write)
                        .await
                })
            },
        )
        .await
    }

    /// Checks and writes the items once their paths are locked and resolved. A failed bulk
    /// write rolls the transaction back, which it has aborted.
    async fn run_resolved(
        self,
        tx: &mut PgConnection,
        resolved: &[AppResult<Resolved>],
        inline_max_bytes: usize,
        write: WriteMode,
    ) -> AppResult<TxEnd<Attempt>> {
        let Self {
            state,
            op,
            items,
            bodies,
            ..
        } = self;
        let written = check_and_write(
            tx,
            state,
            op,
            items,
            resolved,
            bodies,
            inline_max_bytes,
            write,
        )
        .await?;
        Ok(match written {
            Ok(results) => TxEnd::Commit(Attempt::Done(BatchRun {
                inline_max_bytes: inline_max_bytes as u64,
                results,
            })),
            Err(error) => TxEnd::RollBack(Attempt::BulkFailed(error)),
        })
    }
}

/// A put writes through a link at its path, as `PUT` does; a delete stops at it, as `DELETE`
/// does, and refuses it.
fn follow_mode(item: &BatchItem) -> FollowFinal {
    match item {
        BatchItem::Put(_) => FollowFinal::Yes,
        BatchItem::Delete(_) => FollowFinal::No,
    }
}

/// The fallback of the bulk run: runs each item through the single-file code under locks
/// the caller holds, in list order, each under its own savepoint, with its own idempotency
/// key: one result per item, an item's error its result. An item that failed to resolve
/// keeps that error. The outer error is a failure of the transaction itself, which ends the
/// batch.
///
/// The checks before this ran the prefetch statement, which already row-locked every file the
/// items reach. What the single-file code still takes item by item, in list order, not in the
/// one sorted pass of the bulk run, is its folder locks and version rows, so two
/// batches (or a batch and a restore, a purge or a history change) can deadlock here. An
/// item's deadlock or serialization failure is therefore the outer error, not the item's: it
/// ends the batch, and `with_locked_attempt` runs the whole batch again in a fresh
/// transaction.
pub(super) async fn run_one_by_one(
    conn: &mut PgConnection,
    state: &AppState,
    op: &Operation,
    pending: &[(&BatchItem, AppResult<&Resolved>)],
    bodies: &HashMap<String, Bytes>,
    inline_max_bytes: usize,
) -> AppResult<Vec<AppResult<ItemDone>>> {
    let mut access = op.access();
    let mut results = Vec::with_capacity(pending.len());
    // The chunk ids the committed items dropped, queued once after the last item.
    let mut dropped = Vec::new();
    for (item, resolved) in pending {
        // The token's paths come first, as on the single-file routes, so an item outside them
        // learns nothing from how its path resolved.
        if let Err(error) = check_requested_path(&op.caller, item.path()) {
            results.push(Err(error));
            continue;
        }
        let resolved = match resolved {
            Ok(resolved) => *resolved,
            Err(error) => {
                results.push(Err(error.clone()));
                continue;
            }
        };
        let item_op = op.clone().with_idempotency_key(item.key());
        let mut item_dropped = Vec::new();
        let mut savepoint = conn.begin().await?;
        let outcome = match item {
            BatchItem::Put(put) => {
                let body = bodies
                    .get(&put.body)
                    .ok_or_else(|| AppError::internal("a checked put has no body part"))?;
                run_put(
                    &mut savepoint,
                    state,
                    &item_op,
                    &mut access,
                    put,
                    body,
                    resolved,
                    inline_max_bytes,
                    &mut item_dropped,
                )
                .await
            }
            BatchItem::Delete(delete) => {
                run_delete(
                    &mut savepoint,
                    state,
                    &item_op,
                    &mut access,
                    delete,
                    resolved,
                    &mut item_dropped,
                )
                .await
            }
        };
        let outcome = match outcome {
            Ok(done) => {
                savepoint.commit().await?;
                dropped.append(&mut item_dropped);
                Ok(done)
            }
            Err(error) if error.is_transaction_conflict() => {
                savepoint.rollback().await?;
                return Err(error);
            }
            Err(error) => {
                savepoint.rollback().await?;
                Err(error)
            }
        };
        results.push(outcome);
    }
    queue_dropped(conn, op.tenant, &dropped).await?;
    Ok(results)
}

#[allow(clippy::too_many_arguments)]
async fn run_put(
    conn: &mut PgConnection,
    state: &AppState,
    op: &Operation,
    access: &mut Access<'_>,
    put: &BatchPut,
    body: &Bytes,
    resolved: &Resolved,
    inline_max_bytes: usize,
    dropped: &mut Vec<Uuid>,
) -> AppResult<ItemDone> {
    let precondition = put_precondition(put)?;
    if let Some(key) = &put.external_key {
        validate_external_key(key)?;
    }
    if let Some(metadata) = &put.metadata {
        validate_metadata(
            metadata,
            state.config.limits.metadata.metadata_header_max_bytes,
        )?;
    }
    access.check_single_file_write(conn, resolved).await?;
    // A batch never touches object storage: a body over the tenant's inline limit is this
    // item's own refusal, and the client sends it as a `PUT`.
    if body.len() > inline_max_bytes {
        return Err(AppError::too_large(format!(
            "item body exceeds the inline limit of {inline_max_bytes} bytes; use PUT"
        )));
    }
    let content = inline_content(body);
    let write = WriteRequest {
        path: &put.path,
        content: WriteContent::Ingested(&content),
        media_type: put
            .media_type
            .clone()
            .or_else(|| guess_media_type(&put.path)),
        metadata: put.metadata.clone(),
        executable: put.executable,
        external_key: put.external_key.clone(),
        precondition,
        kind: WriteKind::Replace,
        reinsert_node: None,
        with_manifest: false,
    };
    let settings = WriteSettings::from_config(&state.config);
    let outcome = write_and_remember(conn, op, &write, resolved, &settings, dropped).await?;
    let entry = outcome.entry(&put.path);
    Ok(if outcome.created {
        ItemDone::Created(entry)
    } else {
        ItemDone::Replaced(entry)
    })
}

async fn run_delete(
    conn: &mut PgConnection,
    state: &AppState,
    op: &Operation,
    access: &mut Access<'_>,
    delete: &BatchDelete,
    resolved: &Resolved,
    dropped: &mut Vec<Uuid>,
) -> AppResult<ItemDone> {
    let precondition = if_match_precondition(delete.if_match.as_ref())?;
    let settings = WriteSettings::from_config(&state.config);
    delete_and_remember(conn, op, access, resolved, precondition, &settings, dropped).await?;
    Ok(ItemDone::Deleted)
}

/// A put's precondition; `check_batch_shape` has refused `if_match` with `if_none_match`
/// and any `if_none_match` but `*`.
pub(super) fn put_precondition(put: &BatchPut) -> AppResult<Precondition> {
    if put.if_none_match.is_some() {
        return Ok(Precondition::CreateOnly);
    }
    if_match_precondition(put.if_match.as_ref())
}

/// An item's `if_match`, as the `If-Match` header of a write: exactly one current version.
pub(super) fn if_match_precondition(
    if_match: Option<&mindmount_proto::ids::ETag>,
) -> AppResult<Precondition> {
    let Some(tag) = if_match else {
        return Ok(Precondition::None);
    };
    let (node_id, version) = tag
        .current_version()
        .ok_or_else(|| AppError::invalid_request("malformed if_match"))?;
    Ok(Precondition::IfMatch { node_id, version })
}

/// A put body held in memory, stored in Postgres by the upload rule (`Stored::inline`).
fn inline_content(body: &Bytes) -> Ingested {
    Ingested {
        stored: Stored::inline_shared(body),
        hash: content_hash_of(body),
        size: body.len() as u64,
        upload: None,
    }
}

/// Every item's requested path locked exclusive and its folders shared, in one sorted pass
/// that also reads the tenant's settings, then every item resolved once. Without a link on
/// the way the requested paths are the physical paths, so the locks are the ones `LockItems`
/// takes and nothing can change them before the resolve.
struct LockRequested<'a> {
    targets: &'a [(&'a FsPath, FollowFinal)],
    defaults: &'a TenantDefaults,
}

/// What a batch's lock target locked and resolved.
struct BatchLocked {
    items: Vec<AppResult<Resolved>>,
    /// The tenant's settings when the lock read them (`LockRequested`); the body reads them
    /// otherwise.
    settings: Option<EffectiveSettings>,
    /// An item followed a link, so its physical path may be unlocked: the attempt must roll
    /// back and run as `LockItems`.
    link_crossed: bool,
}

impl LockTarget for LockRequested<'_> {
    type Locked = BatchLocked;

    /// Always `Some`: `None` would make `with_locked_attempt` retry this same target, and a
    /// crossed link would cross again on every retry. The body reads `link_crossed` instead.
    async fn resolve_and_lock(
        &self,
        conn: &mut PgConnection,
        tenant: TenantId,
        max_hops: u8,
    ) -> AppResult<Option<Self::Locked>> {
        let exclusive: Vec<FsPath> = self
            .targets
            .iter()
            .map(|(path, _)| (*path).clone())
            .collect();
        let shared: Vec<FsPath> = exclusive.iter().flat_map(FsPath::ancestors).collect();
        let stored = lock_paths_reading_settings(conn, tenant, &exclusive, &shared).await?;
        let settings = settings::effective_from_stored(stored, self.defaults)?;
        let items = resolve_targets(conn, tenant, self.targets, max_hops).await?;
        let link_crossed = items.iter().flatten().any(followed_a_link);
        Ok(Some(BatchLocked {
            items,
            settings: Some(settings),
            link_crossed,
        }))
    }
}

/// Whether resolving the item followed a link, final or on the way.
fn followed_a_link(resolved: &Resolved) -> bool {
    !resolved.traversed_links.is_empty() || resolved.physical != resolved.requested
}

/// Every item's path, each resolved with its own follow mode: exclusive locks on the
/// physical paths and shared locks on their folders, in one sorted pass. An item that fails
/// to resolve keeps its error and takes no lock.
struct LockItems<'a> {
    targets: &'a [(&'a FsPath, FollowFinal)],
}

/// The physical path each item reached, `None` for one that did not resolve.
fn physical_paths(resolved: &[AppResult<Resolved>]) -> Vec<Option<&FsPath>> {
    resolved
        .iter()
        .map(|item| item.as_ref().ok().map(|r| &r.physical))
        .collect()
}

impl LockTarget for LockItems<'_> {
    type Locked = BatchLocked;

    async fn resolve_and_lock(
        &self,
        conn: &mut PgConnection,
        tenant: TenantId,
        max_hops: u8,
    ) -> AppResult<Option<Self::Locked>> {
        let first = resolve_targets(conn, tenant, self.targets, max_hops).await?;
        let exclusive: Vec<FsPath> = physical_paths(&first)
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        let shared: Vec<FsPath> = exclusive.iter().flat_map(FsPath::ancestors).collect();
        lock_paths(conn, tenant, &exclusive, &shared).await?;
        let mut locked = resolve_targets(conn, tenant, self.targets, max_hops).await?;
        let unchanged = physical_paths(&locked) == physical_paths(&first);
        if !unchanged {
            return Ok(None);
        }
        refuse_link_clashes(&mut locked);
        Ok(Some(BatchLocked {
            items: locked,
            settings: None,
            link_crossed: false,
        }))
    }
}

/// Links can make two items reach one file, or nest physically, although their requested
/// paths do not (`/l` and `/a.md` with `/l -> /a.md`; `/a/x` and `/l/x/y.md` with
/// `/l -> /a`). Each item runs from the resolve made before any item ran, so the later item
/// of such a pair gets its own error and the earlier one runs alone.
fn refuse_link_clashes(resolved: &mut [AppResult<Resolved>]) {
    let mut reached: HashSet<FsPath> = HashSet::new();
    let mut above_reached: HashSet<FsPath> = HashSet::new();
    for item in resolved.iter_mut() {
        let Ok(r) = item else {
            continue;
        };
        let clash = if reached.contains(&r.physical) {
            Some(AppError::invalid_request(
                "two items resolve to the same file",
            ))
        } else if above_reached.contains(&r.physical)
            || r.physical.ancestors().iter().any(|a| reached.contains(a))
        {
            Some(AppError::is_a_directory(&r.requested))
        } else {
            None
        };
        match clash {
            Some(error) => *item = Err(error),
            None => {
                above_reached.extend(r.physical.ancestors());
                reached.insert(r.physical.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(path: &str, body: &str) -> BatchItem {
        BatchItem::Put(BatchPut {
            path: FsPath::parse(path).unwrap(),
            body: body.to_owned(),
            if_match: None,
            if_none_match: None,
            key: None,
            media_type: None,
            metadata: None,
            executable: None,
            external_key: None,
        })
    }

    fn bodies(names: &[&str]) -> HashMap<String, Bytes> {
        names
            .iter()
            .map(|name| ((*name).to_owned(), Bytes::from_static(b"x")))
            .collect()
    }

    #[test]
    fn two_puts_cannot_share_a_part() {
        let items = [put("/a.md", "x"), put("/b.md", "x")];
        let error = check_batch_shape(&items, &bodies(&["x"])).unwrap_err();
        assert_eq!(error.item_index, Some(1), "{error}");
    }
}
