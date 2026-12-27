use std::collections::HashSet;

use mindmount_proto::api::{AclEntry, AclResponse, PrincipalType, ReadableIdsResponse};
use mindmount_proto::ids::{CarrierId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use serde::Serialize;
use sqlx::PgConnection;

use super::access::{Access, Readable, readable_carrier_ids};
use super::anchors::{AnchorChange, AnchorRecord, audit_policy};
use super::audit::{AuditFields, CarrierChange, ChangeRecord, RequestContext, record_change};
use super::folder_versions::{affected_folders, lock_and_update_folders};
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::{NodeRow, fetch_node};
use super::resolver::{FollowFinal, Resolved, resolve};
use crate::app::AppState;
use crate::auth::{Caller, MAX_NAME_BYTES};
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::store::operation::Operation;

const TENANT_PRINCIPAL_ID: &str = "*";
/// Every read of a path under the carrier scans its entries; this keeps that scan small.
const MAX_ACL_ENTRIES: usize = 1_000;

pub fn validate_entries(entries: &[AclEntry]) -> AppResult<()> {
    if entries.len() > MAX_ACL_ENTRIES {
        return Err(AppError::too_large(format!(
            "at most {MAX_ACL_ENTRIES} entries per carrier"
        )));
    }
    let mut principals = HashSet::new();
    for entry in entries {
        if entry.principal_id.is_empty() {
            return Err(AppError::invalid_request("principal_id must not be empty"));
        }
        // Principal ids are part of the entries' primary key, whose btree rows have a size
        // limit.
        if entry.principal_id.len() > MAX_NAME_BYTES {
            return Err(AppError::invalid_request(format!(
                "principal_id must be at most {MAX_NAME_BYTES} bytes"
            )));
        }
        if entry.principal_id.contains('\0') {
            return Err(AppError::invalid_request(
                "principal_id must not contain NUL",
            ));
        }
        if entry.can_write && !entry.can_read {
            return Err(AppError::invalid_request("can_write requires can_read"));
        }
        if entry.principal_type == PrincipalType::Tenant
            && entry.principal_id != TENANT_PRINCIPAL_ID
        {
            return Err(AppError::invalid_request(
                "tenant entries must use principal_id \"*\"",
            ));
        }
        if !principals.insert((entry.principal_type, entry.principal_id.as_str())) {
            return Err(AppError::invalid_request(format!(
                "duplicate entry for {} {:?}",
                entry.principal_type, entry.principal_id
            )));
        }
    }
    Ok(())
}

/// A node made a carrier, and whether that created the anchor node (so the caller can audit
/// its creation).
pub struct CarrierMade {
    pub carrier_id: CarrierId,
    pub anchor_created: bool,
}

/// Turns `resolved.physical` into a carrier (creating a dir anchor when no node exists there)
/// and repoints the descendants that inherited from the previous carrier. Nested carriers'
/// subtrees point at the nested carrier, so the `acl_node_id = previous` condition leaves
/// them, and their overrides, untouched.
pub async fn make_carrier_locked(
    conn: &mut PgConnection,
    tenant: TenantId,
    resolved: &Resolved,
    principal: &str,
) -> AppResult<CarrierMade> {
    let (carrier_id, previous, anchor_created) = match &resolved.node {
        Some(node) if node.is_carrier() => {
            return Ok(CarrierMade {
                carrier_id: node.id.as_carrier(),
                anchor_created: false,
            });
        }
        Some(node) => {
            sqlx::query("UPDATE nodes SET acl_node_id = id WHERE tenant_id = $1 AND id = $2")
                .bind(tenant)
                .bind(node.id)
                .execute(&mut *conn)
                .await
                .db("make_carrier_locked")?;
            (node.id.as_carrier(), node.carrier_id, false)
        }
        None => {
            let anchor: NodeId = sqlx::query_scalar(
                "INSERT INTO nodes (tenant_id, id, path, kind, acl_node_id, created_by, modified_by)
                 VALUES ($1, $2, $3, 'dir', $2, $4, $4) RETURNING id",
            )
            .bind(tenant)
            .bind(NodeId::new_v4())
            .bind(resolved.physical.as_str())
            .bind(principal)
            .fetch_one(&mut *conn)
            .await.db("make_carrier_locked")?;
            (anchor.as_carrier(), resolved.carrier_id, true)
        }
    };
    repoint_descendants(conn, tenant, &resolved.physical, previous, carrier_id).await?;
    Ok(CarrierMade {
        carrier_id,
        anchor_created,
    })
}

/// Points the nodes under `root` that reference carrier `from` at carrier `to`.
async fn repoint_descendants(
    conn: &mut PgConnection,
    tenant: TenantId,
    root: &FsPath,
    from: CarrierId,
    to: CarrierId,
) -> AppResult<()> {
    let (lower, upper) = root.descendant_bounds();
    sqlx::query(
        "UPDATE nodes SET acl_node_id = $4
         WHERE tenant_id = $1 AND path > $2 AND path < $3 AND acl_node_id = $5",
    )
    .bind(tenant)
    .bind(lower)
    .bind(upper)
    .bind(to)
    .bind(from)
    .execute(&mut *conn)
    .await
    .db("repoint_descendants")?;
    Ok(())
}

/// The reverse of `make_carrier_locked`: `node` and the descendants that inherited from it
/// fall back to `parent_carrier`, and its entries are deleted. The node itself stays.
pub async fn unmake_carrier_locked(
    conn: &mut PgConnection,
    tenant: TenantId,
    node: &NodeRow,
    parent_carrier: CarrierId,
) -> AppResult<()> {
    repoint_descendants(
        conn,
        tenant,
        &node.path,
        node.id.as_carrier(),
        parent_carrier,
    )
    .await?;
    sqlx::query("UPDATE nodes SET acl_node_id = $3 WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(node.id)
        .bind(parent_carrier)
        .execute(&mut *conn)
        .await
        .db("unmake_carrier_locked")?;
    sqlx::query("DELETE FROM acl_entries WHERE tenant_id = $1 AND acl_node_id = $2")
        .bind(tenant)
        .bind(node.id)
        .execute(&mut *conn)
        .await
        .db("unmake_carrier_locked")?;
    Ok(())
}

/// The carrier `physical` would inherit from if it were not a carrier itself.
pub async fn parent_carrier(
    conn: &mut PgConnection,
    tenant: TenantId,
    physical: &FsPath,
    max_hops: u8,
) -> AppResult<CarrierId> {
    let parent = physical
        .parent()
        .ok_or_else(|| AppError::invalid_request("the root has no parent"))?;
    Ok(resolve(conn, tenant, &parent, FollowFinal::Yes, max_hops)
        .await?
        .carrier_id)
}

async fn replace_entries(
    conn: &mut PgConnection,
    tenant: TenantId,
    carrier_id: CarrierId,
    entries: &[AclEntry],
    principal: &str,
) -> AppResult<()> {
    sqlx::query("DELETE FROM acl_entries WHERE tenant_id = $1 AND acl_node_id = $2")
        .bind(tenant)
        .bind(carrier_id)
        .execute(&mut *conn)
        .await
        .db("replace_entries")?;
    let principal_types: Vec<&str> = entries
        .iter()
        .map(|entry| entry.principal_type.as_str())
        .collect();
    let principal_ids: Vec<&str> = entries
        .iter()
        .map(|entry| entry.principal_id.as_str())
        .collect();
    let can_read: Vec<bool> = entries.iter().map(|entry| entry.can_read).collect();
    let can_write: Vec<bool> = entries.iter().map(|entry| entry.can_write).collect();
    sqlx::query(
        "INSERT INTO acl_entries (tenant_id, acl_node_id, principal_type, principal_id,
                                  can_read, can_write, granted_by)
         SELECT $1, $2, e.principal_type, e.principal_id, e.can_read, e.can_write, $7
         FROM unnest($3::text[], $4::text[], $5::bool[], $6::bool[])
              AS e(principal_type, principal_id, can_read, can_write)",
    )
    .bind(tenant)
    .bind(carrier_id)
    .bind(&principal_types)
    .bind(&principal_ids)
    .bind(&can_read)
    .bind(&can_write)
    .bind(principal)
    .execute(&mut *conn)
    .await
    .db("replace_entries")?;
    Ok(())
}

/// Replaces `to`'s entries with a copy of `from`'s, `granted_by` and `created_at` included.
pub(crate) async fn copy_entries(
    conn: &mut PgConnection,
    tenant: TenantId,
    from: CarrierId,
    to: CarrierId,
) -> AppResult<()> {
    sqlx::query("DELETE FROM acl_entries WHERE tenant_id = $1 AND acl_node_id = $2")
        .bind(tenant)
        .bind(to)
        .execute(&mut *conn)
        .await
        .db("copy_entries")?;
    sqlx::query(
        "INSERT INTO acl_entries (tenant_id, acl_node_id, principal_type, principal_id,
                                  can_read, can_write, granted_by, created_at)
         SELECT tenant_id, $3, principal_type, principal_id, can_read, can_write, granted_by,
                created_at
         FROM acl_entries WHERE tenant_id = $1 AND acl_node_id = $2",
    )
    .bind(tenant)
    .bind(from)
    .bind(to)
    .execute(&mut *conn)
    .await
    .db("copy_entries")?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct AclEntryRow {
    principal_type: String,
    principal_id: String,
    can_read: bool,
    can_write: bool,
}

async fn load_entries(
    conn: &mut PgConnection,
    tenant: TenantId,
    carrier_id: CarrierId,
) -> AppResult<Vec<AclEntry>> {
    let rows: Vec<AclEntryRow> = sqlx::query_as(
        "SELECT principal_type, principal_id, can_read, can_write FROM acl_entries
         WHERE tenant_id = $1 AND acl_node_id = $2 ORDER BY principal_type, principal_id",
    )
    .bind(tenant)
    .bind(carrier_id)
    .fetch_all(&mut *conn)
    .await
    .db("load_entries")?;
    rows.into_iter()
        .map(|row| {
            Ok(AclEntry {
                principal_type: row
                    .principal_type
                    .parse::<PrincipalType>()
                    .map_err(|error| AppError::internal_from("loading an ACL entry", error))?,
                principal_id: row.principal_id,
                can_read: row.can_read,
                can_write: row.can_write,
            })
        })
        .collect()
}

/// The audit row records the new entries next to the caller's own context.
fn acl_audit_context(request: &RequestContext, entries: &[AclEntry]) -> AppResult<RequestContext> {
    request.with_audit_fields(&AclAuditFields {
        acl_entries: entries,
    })
}

/// An ACL row's own context fields.
#[derive(Serialize)]
struct AclAuditFields<'a> {
    acl_entries: &'a [AclEntry],
}

impl AuditFields for AclAuditFields<'_> {}

/// Replaces the explicit entries at `path`, making it a carrier first if it is not one.
/// The caller must hold `fs:admin` and have passed `check_requested_path`.
pub async fn set_acl(
    state: &AppState,
    op: &Operation,
    path: &FsPath,
    entries: &[AclEntry],
) -> AppResult<AclResponse> {
    validate_entries(entries)?;
    let target = LockPath {
        path,
        follow: FollowFinal::Yes,
    };
    with_locked_retry(
        state,
        op.tenant,
        target,
        "the ACL change",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                op.access().check_route(tx, resolved).await?;
                let CarrierMade {
                    carrier_id,
                    anchor_created,
                } = make_carrier_locked(tx, op.tenant, resolved, &op.ctx.principal).await?;
                if anchor_created {
                    let change_id = audit_policy(
                        tx,
                        op.tenant,
                        &op.ctx,
                        &AnchorRecord {
                            anchor_id: carrier_id.node(),
                            physical: &resolved.physical,
                            carrier_id,
                            old_carrier_id: None,
                        },
                        AnchorChange::CreatedForAcl,
                    )
                    .await?;
                    let folders = affected_folders(resolved, &[&resolved.physical]);
                    lock_and_update_folders(tx, op.tenant, change_id, &folders).await?;
                }
                replace_entries(tx, op.tenant, carrier_id, entries, &op.ctx.principal).await?;
                record_change(
                    tx,
                    op.tenant,
                    &acl_audit_context(&op.ctx, entries)?,
                    &ChangeRecord::acl(
                        carrier_id.node(),
                        &resolved.physical,
                        CarrierChange {
                            from: resolved.carrier_id,
                            to: carrier_id,
                        },
                    ),
                )
                .await?;
                Ok(AclResponse {
                    path: path.clone(),
                    carrier_path: resolved.physical.clone(),
                    carrier_id,
                    explicit: true,
                    entries: entries.to_vec(),
                })
            })
        },
    )
    .await
}

/// Stops `path` being a carrier: its nodes inherit from the parent carrier again, and an
/// anchor that exists only to carry the ACL is removed. The caller must hold `fs:admin` and
/// have passed `check_requested_path`.
pub async fn remove_acl(state: &AppState, op: &Operation, path: &FsPath) -> AppResult<()> {
    let max_hops = state.config.limits.links.max_link_hops;
    let target = LockPath {
        path,
        follow: FollowFinal::Yes,
    };
    with_locked_retry(
        state,
        op.tenant,
        target,
        "the ACL change",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                op.access().check_route(tx, resolved).await?;
                if resolved.physical.is_root() {
                    return Err(AppError::invalid_request("the root is always a carrier").at(path));
                }
                let node = resolved
                    .node
                    .as_ref()
                    .filter(|node| node.is_carrier())
                    .ok_or_else(|| {
                        AppError::invalid_request("path is not an ACL carrier").at(path)
                    })?;
                let parent = parent_carrier(tx, op.tenant, &resolved.physical, max_hops).await?;
                unmake_carrier_locked(tx, op.tenant, node, parent).await?;
                audit_carrier_removed(tx, op.tenant, &op.ctx, node, &resolved.physical, parent)
                    .await?;
                if remove_anchor_if_unused(tx, op.tenant, node).await? {
                    let change_id = audit_policy(
                        tx,
                        op.tenant,
                        &op.ctx,
                        &AnchorRecord {
                            anchor_id: node.id,
                            physical: &resolved.physical,
                            carrier_id: parent,
                            old_carrier_id: Some(node.carrier_id),
                        },
                        AnchorChange::Deleted,
                    )
                    .await?;
                    let folders = affected_folders(resolved, &[&resolved.physical]);
                    lock_and_update_folders(tx, op.tenant, change_id, &folders).await?;
                }
                Ok(())
            })
        },
    )
    .await
}

/// The `acl` audit row of `node`, which was no carrier and has just been given a copy of another
/// file's entries.
pub(crate) async fn audit_entries_copied(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    node: &NodeRow,
    physical: &FsPath,
) -> AppResult<()> {
    let carrier_id = node.id.as_carrier();
    let entries = load_entries(conn, tenant, carrier_id).await?;
    record_change(
        conn,
        tenant,
        &acl_audit_context(request, &entries)?,
        &ChangeRecord::acl(
            node.id,
            physical,
            CarrierChange {
                from: node.carrier_id,
                to: carrier_id,
            },
        ),
    )
    .await?;
    Ok(())
}

/// The `acl` audit row for `node` no longer being a carrier: its nodes inherit from
/// `parent` again.
pub(crate) async fn audit_carrier_removed(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    node: &NodeRow,
    physical: &FsPath,
    parent: CarrierId,
) -> AppResult<()> {
    record_change(
        conn,
        tenant,
        &acl_audit_context(request, &[])?,
        &ChangeRecord::acl(
            node.id,
            physical,
            CarrierChange {
                from: node.id.as_carrier(),
                to: parent,
            },
        ),
    )
    .await?;
    Ok(())
}

/// An anchor exists only to carry an ACL, be a link target, or set a history policy (whose
/// removal is `DELETE /v1/anchors`, which versions or ends what it governs), or to keep the
/// history start and end a point-in-time view checks. Returns whether it was removed.
async fn remove_anchor_if_unused(
    conn: &mut PgConnection,
    tenant: TenantId,
    node: &NodeRow,
) -> AppResult<bool> {
    if node.kind != NodeKind::Dir {
        return Ok(false);
    }
    let removed = sqlx::query(
        "DELETE FROM nodes WHERE tenant_id = $1 AND id = $2 AND history IS NULL
           AND history_since IS NULL AND history_until IS NULL
           AND NOT EXISTS (SELECT 1 FROM nodes WHERE tenant_id = $1 AND target_id = $2)",
    )
    .bind(tenant)
    .bind(node.id)
    .execute(&mut *conn)
    .await
    .db("remove_anchor_if_unused")?;
    Ok(removed.rows_affected() > 0)
}

/// The carriers the caller can read (`Readable::All` for every carrier) that matter inside the
/// token's `paths`: carriers on an allowed prefix or above it, which govern content under
/// it, and carriers below it.
pub async fn readable_carriers_within_paths(
    conn: &mut PgConnection,
    tenant: TenantId,
    readable: &Readable,
    allowed: &[FsPath],
) -> AppResult<Vec<CarrierId>> {
    let on_or_above: Vec<String> = allowed
        .iter()
        .flat_map(FsPath::ancestors_and_self)
        .map(|path| path.as_str().to_owned())
        .collect();
    let (lower, upper): (Vec<String>, Vec<String>) =
        allowed.iter().map(FsPath::descendant_bounds).unzip();
    sqlx::query_scalar(
        "SELECT id FROM nodes
         WHERE tenant_id = $1 AND path = ANY($2) AND id = acl_node_id
           AND ($5::uuid[] IS NULL OR id = ANY($5))
         UNION
         SELECT n.id FROM unnest($3::text[], $4::text[]) AS b(lower_bound, upper_bound)
         JOIN nodes n ON n.tenant_id = $1 AND n.path > b.lower_bound AND n.path < b.upper_bound
         WHERE n.id = n.acl_node_id AND ($5::uuid[] IS NULL OR n.id = ANY($5))",
    )
    .bind(tenant)
    .bind(&on_or_above)
    .bind(&lower)
    .bind(&upper)
    .bind(readable.sql_filter())
    .fetch_all(&mut *conn)
    .await
    .db("readable_carriers_within_paths")
}

/// The carriers `caller` can read, narrowed to the token's `paths` when it has them.
pub async fn get_readable_ids(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
) -> AppResult<ReadableIdsResponse> {
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let readable = readable_carrier_ids(&mut tx, tenant, caller).await?;
    let response = match (&caller.paths, readable) {
        (None, Readable::All) => ReadableIdsResponse {
            all: true,
            ids: Vec::new(),
            paths: None,
        },
        (None, Readable::Only(ids)) => ReadableIdsResponse {
            all: false,
            ids: ids.as_slice().to_vec(),
            paths: None,
        },
        (Some(allowed), readable) => ReadableIdsResponse {
            all: false,
            ids: readable_carriers_within_paths(&mut tx, tenant, &readable, allowed).await?,
            paths: Some(allowed.clone()),
        },
    };
    tx.commit().await?;
    Ok(response)
}

/// The entries that decide access to `path`: its own when it is a carrier, otherwise its
/// nearest carrier's. The caller must hold `fs:admin` and have passed `check_requested_path`.
pub async fn get_acl(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    path: &FsPath,
) -> AppResult<AclResponse> {
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(
        &mut tx,
        tenant,
        path,
        FollowFinal::Yes,
        state.config.limits.links.max_link_hops,
    )
    .await?;
    Access::new(tenant, caller)
        .check_route(&mut tx, &resolved)
        .await?;
    let carrier_node = fetch_node(&mut tx, tenant, resolved.carrier_id.node()).await?;
    let entries = load_entries(&mut tx, tenant, resolved.carrier_id).await?;
    tx.commit().await?;
    Ok(AclResponse {
        path: path.clone(),
        carrier_path: carrier_node.path,
        carrier_id: carrier_node.id.as_carrier(),
        explicit: resolved.node.is_some_and(|node| node.id == carrier_node.id),
        entries,
    })
}

#[cfg(test)]
mod tests {
    use mindmount_proto::error::ErrorCode;

    use super::*;

    fn entry(principal_type: PrincipalType, id: &str, can_read: bool, can_write: bool) -> AclEntry {
        AclEntry {
            principal_type,
            principal_id: id.to_owned(),
            can_read,
            can_write,
        }
    }

    fn reader(id: &str) -> AclEntry {
        entry(PrincipalType::User, id, true, false)
    }

    #[test]
    fn validate_entries_refusals() {
        let cases = [
            ("empty id", vec![reader("")], ErrorCode::InvalidRequest),
            (
                "id over the limit",
                vec![reader(&"p".repeat(MAX_NAME_BYTES + 1))],
                ErrorCode::InvalidRequest,
            ),
            (
                "NUL in the id",
                vec![reader("a\0b")],
                ErrorCode::InvalidRequest,
            ),
            (
                "write without read",
                vec![entry(PrincipalType::User, "a", false, true)],
                ErrorCode::InvalidRequest,
            ),
            (
                "a tenant entry other than *",
                vec![entry(PrincipalType::Tenant, "a", true, false)],
                ErrorCode::InvalidRequest,
            ),
            (
                "a duplicate",
                vec![reader("a"), reader("a")],
                ErrorCode::InvalidRequest,
            ),
            (
                "too many",
                (0..=MAX_ACL_ENTRIES)
                    .map(|i| reader(&i.to_string()))
                    .collect(),
                ErrorCode::TooLarge,
            ),
        ];
        for (case, entries, code) in cases {
            assert_eq!(validate_entries(&entries).unwrap_err().code, code, "{case}");
        }
    }

    #[test]
    fn validate_entries_accepts_the_limits() {
        let at_limit: Vec<AclEntry> = (0..MAX_ACL_ENTRIES)
            .map(|i| reader(&i.to_string()))
            .collect();
        assert!(validate_entries(&at_limit).is_ok());
        let longest_id = reader(&"p".repeat(MAX_NAME_BYTES));
        let everyone = entry(PrincipalType::Tenant, TENANT_PRINCIPAL_ID, true, true);
        assert!(validate_entries(&[longest_id, everyone]).is_ok());
    }
}
