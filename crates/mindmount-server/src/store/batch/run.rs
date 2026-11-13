//! `POST /v1/batch`: the request-shape checks and the run, one tenant transaction that answers
//! each item as its single-file route would.

use std::collections::{HashMap, HashSet};

use bytes::Bytes;
use mindmount_proto::api::{BatchDelete, BatchItem, BatchPut};
use mindmount_proto::limits::BATCH_MAX_ITEMS;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use sqlx::{Connection, PgConnection};

use super::bulk::run_in_bulk;
use super::first_nesting_ancestor;
use crate::app::AppState;
use crate::error::{AppError, AppResult};
use crate::ingest::{Ingested, Stored};
use crate::store::access::{Access, check_requested_path};
use crate::store::advisory_locks::lock_paths;
use crate::store::edit::validate_metadata;
use crate::store::external_key::validate_external_key;
use crate::store::files::delete_and_remember;
use crate::store::ids::{Sha256, TenantId};
use crate::store::locking::{LockTarget, Locked, with_locked_retry};
use crate::store::media::guess_media_type;
use crate::store::operation::Operation;
use crate::store::preconditions::Precondition;
use crate::store::resolver::{FollowFinal, Resolved, resolve_targets};
use crate::store::settings;
use crate::store::write::{
    WriteContent, WriteKind, WriteRequest, WriteSettings, write_and_remember,
};

/// The only `if_none_match` a put takes: the file must not exist.
const ANY_ETAG: &str = "*";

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
/// bulk under one savepoint (`run_in_bulk`), so a refused item is left out alone and
/// answered with its error.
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
    with_locked_retry(
        state,
        op.tenant,
        LockItems { targets: &targets },
        "the batch",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                let inline_max_bytes =
                    settings::effective(tx, op.tenant, &state.config.limits.tenant_defaults)
                        .await?
                        .inline_max_bytes;
                let results =
                    run_in_bulk(tx, state, op, items, resolved, bodies, inline_max_bytes).await?;
                Ok(BatchRun {
                    inline_max_bytes: inline_max_bytes as u64,
                    results,
                })
            })
        },
    )
    .await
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
/// The single-file code takes its row locks item by item, in list order, not in the one
/// sorted pass of the bulk run, so two batches (or a batch and a restore, a purge or a
/// history change) can deadlock here. An item's deadlock or serialization failure is
/// therefore the outer error, not the item's: it ends the batch, and `with_locked_retry`
/// runs the whole batch again in a fresh transaction.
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
                )
                .await
            }
        };
        let outcome = match outcome {
            Ok(done) => {
                savepoint.commit().await?;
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
        external_key: put.external_key.clone(),
        precondition,
        kind: WriteKind::Replace,
        reinsert_node: None,
    };
    let settings = WriteSettings::from_config(&state.config);
    let outcome = write_and_remember(conn, op, &write, resolved, &settings).await?;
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
) -> AppResult<ItemDone> {
    let precondition = if_match_precondition(delete.if_match.as_ref())?;
    let settings = WriteSettings::from_config(&state.config);
    delete_and_remember(conn, op, access, resolved, precondition, &settings).await?;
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
        stored: Stored::inline(body.to_vec()),
        sha256: Sha256::of(body),
        size: body.len() as u64,
        upload: None,
    }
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
    type Locked = Vec<AppResult<Resolved>>;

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
        Ok(Some(locked))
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
