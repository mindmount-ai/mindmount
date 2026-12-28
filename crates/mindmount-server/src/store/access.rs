use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use mindmount_proto::ids::CarrierId;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use sqlx::PgConnection;

use super::acl::parent_carrier;
use super::listing::has_readable_descendant;
use super::node::{LinkTarget, NodeRow};
use super::resolver::Resolved;
use super::subtree::SubtreeRow;
use super::write::{NodeBelow, node_below};
use crate::auth::Caller;
use crate::error::{AppError, AppResult, DbContext, Obstruction};
use crate::store::ids::TenantId;

/// The link limit for resolving a physical path: every link on the way is already followed.
const NO_LINK_HOPS: u8 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Perm {
    pub read: bool,
    pub write: bool,
}

impl Perm {
    /// What the ACL entries `read` and `write` grant, capped by the token's scopes: a token
    /// without `fs:read` reads nothing whatever the ACL says. A caller that bypasses the ACL
    /// (`fs:admin`) has both, since the entries do not apply to it.
    pub(crate) fn capped_by_scopes(caller: &Caller, read: bool, write: bool) -> Self {
        let bypass = caller.bypasses_acl();
        Self {
            read: bypass || (read && caller.scopes.read),
            write: bypass || (write && caller.scopes.write),
        }
    }
}

/// The carriers a caller may read: the one input of every ACL filter.
#[derive(Debug, Clone)]
pub enum Readable {
    /// No filter: the caller bypasses the ACL (`fs:admin`).
    All,
    /// Only these carriers; empty when the caller may read nothing (no `fs:read`).
    Only(CarrierIds),
}

impl Readable {
    pub fn allows(&self, carrier: CarrierId) -> bool {
        match self {
            Self::All => true,
            Self::Only(ids) => ids.contains(carrier),
        }
    }

    /// The bind value of a `$n::uuid[] IS NULL OR acl_node_id = ANY($n)` filter, where SQL
    /// `NULL` stands for `All`. This is the one place that convention is written: a
    /// `sql_filter().unwrap_or_default()` would turn "every carrier" into "none".
    pub fn sql_filter(&self) -> Option<&[CarrierId]> {
        match self {
            Self::All => None,
            Self::Only(ids) => Some(ids.as_slice()),
        }
    }
}

/// Carrier ids, sorted once so that membership is a binary search: a caller with per-file
/// ACLs can read 100k carriers, and `list_changes` checks up to three per row. The field is
/// private, so every list is sorted.
#[derive(Debug, Clone)]
pub struct CarrierIds(Arc<[CarrierId]>);

impl CarrierIds {
    pub fn as_slice(&self) -> &[CarrierId] {
        &self.0
    }

    fn contains(&self, carrier: CarrierId) -> bool {
        self.0.binary_search(&carrier).is_ok()
    }
}

impl From<Vec<CarrierId>> for CarrierIds {
    fn from(mut ids: Vec<CarrierId>) -> Self {
        ids.sort_unstable();
        ids.dedup();
        Self(Arc::from(ids))
    }
}

pub const OUTSIDE_PATHS: &str = "path is outside the token's allowed paths";

/// Entries that apply to the caller: their user, any of their groups, or the whole tenant.
pub(crate) fn principal_match(user_param: usize, groups_param: usize) -> String {
    format!(
        "((principal_type = 'user' AND principal_id = ${user_param}) \
         OR (principal_type = 'group' AND principal_id = ANY(${groups_param})) \
         OR (principal_type = 'tenant' AND principal_id = '*'))"
    )
}

/// ACL entries on one carrier, combined across matching principals, capped by token scopes.
async fn carrier_perm(
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
    carrier_id: CarrierId,
) -> AppResult<Perm> {
    if caller.bypasses_acl() {
        return Ok(Perm {
            read: true,
            write: true,
        });
    }
    let (read, write): (bool, bool) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT coalesce(bool_or(can_read), false), coalesce(bool_or(can_write), false)
         FROM acl_entries WHERE tenant_id = $1 AND acl_node_id = $2 AND {}",
        principal_match(3, 4)
    )))
    .bind(tenant)
    .bind(carrier_id)
    .bind(&caller.principal)
    .bind(&caller.groups)
    .fetch_one(&mut *conn)
    .await
    .db("carrier_perm")?;
    Ok(Perm::capped_by_scopes(caller, read, write))
}

/// `carrier_perm` for many carriers in one query; a carrier with no matching entry gets no
/// access.
async fn carrier_perms(
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
    carrier_ids: &[CarrierId],
) -> AppResult<HashMap<CarrierId, Perm>> {
    if caller.bypasses_acl() {
        let all = Perm {
            read: true,
            write: true,
        };
        return Ok(carrier_ids.iter().map(|id| (*id, all)).collect());
    }
    let rows: Vec<(CarrierId, bool, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT acl_node_id, bool_or(can_read), bool_or(can_write)
         FROM acl_entries WHERE tenant_id = $1 AND acl_node_id = ANY($2) AND {}
         GROUP BY acl_node_id",
        principal_match(3, 4)
    )))
    .bind(tenant)
    .bind(carrier_ids)
    .bind(&caller.principal)
    .bind(&caller.groups)
    .fetch_all(&mut *conn)
    .await
    .db("carrier_perms")?;
    let granted: HashMap<CarrierId, (bool, bool)> = rows
        .into_iter()
        .map(|(id, read, write)| (id, (read, write)))
        .collect();
    Ok(carrier_ids
        .iter()
        .map(|id| {
            let (read, write) = granted.get(id).copied().unwrap_or_default();
            (*id, Perm::capped_by_scopes(caller, read, write))
        })
        .collect())
}

/// Every path must sit inside some allowed prefix. An empty restriction allows nothing.
pub fn paths_allow(caller: &Caller, paths: &[&FsPath]) -> bool {
    let Some(allowed) = &caller.paths else {
        return true;
    };
    paths.iter().all(|path| {
        allowed
            .iter()
            .any(|prefix| path.is_same_or_descendant_of(prefix))
    })
}

/// The token's `paths` must cover the requested path. Handlers check this before resolving,
/// so that nothing stored on the way (a file, a link) can change the answer.
pub fn check_requested_path(caller: &Caller, requested: &FsPath) -> AppResult<()> {
    if !paths_allow(caller, &[requested]) {
        return Err(AppError::forbidden(OUTSIDE_PATHS));
    }
    Ok(())
}

/// `Access::check` for a single question, with no other check to share lookups with.
pub async fn check(
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
    resolved: &Resolved,
    need: Need,
) -> AppResult<Perm> {
    Access::new(tenant, caller)
        .check(conn, resolved, need)
        .await
}

/// What one request already looked up about the caller's access, so that each carrier's
/// permission and the readable-carrier set are queried at most once.
#[derive(Debug, Default)]
struct PermCache {
    perms: HashMap<CarrierId, Perm>,
    /// `readable_carrier_ids`, once looked up.
    readable: Option<Readable>,
}

impl PermCache {
    async fn perm(
        &mut self,
        conn: &mut PgConnection,
        tenant: TenantId,
        caller: &Caller,
        carrier_id: CarrierId,
    ) -> AppResult<Perm> {
        if let Some(perm) = self.perms.get(&carrier_id) {
            return Ok(*perm);
        }
        let perm = carrier_perm(conn, tenant, caller, carrier_id).await?;
        self.perms.insert(carrier_id, perm);
        Ok(perm)
    }

    /// Looks up, in one query, every carrier in `carrier_ids` not cached yet.
    async fn load(
        &mut self,
        conn: &mut PgConnection,
        tenant: TenantId,
        caller: &Caller,
        carrier_ids: &[CarrierId],
    ) -> AppResult<()> {
        let mut missing: Vec<CarrierId> = carrier_ids
            .iter()
            .copied()
            .filter(|id| !self.perms.contains_key(id))
            .collect();
        missing.sort_unstable();
        missing.dedup();
        if missing.is_empty() {
            return Ok(());
        }
        let perms = carrier_perms(conn, tenant, caller, &missing).await?;
        self.perms.extend(perms);
        Ok(())
    }

    async fn readable(
        &mut self,
        conn: &mut PgConnection,
        tenant: TenantId,
        caller: &Caller,
    ) -> AppResult<Readable> {
        if let Some(readable) = &self.readable {
            return Ok(readable.clone());
        }
        let readable = readable_carrier_ids(conn, tenant, caller).await?;
        self.readable = Some(readable.clone());
        Ok(readable)
    }
}

/// One caller's access to one tenant, for the permission checks of one transaction. Every
/// lookup is cached for its lifetime, so it must not outlive a write to the ACL entries it
/// may have read.
pub(crate) struct Access<'a> {
    pub tenant: TenantId,
    pub caller: &'a Caller,
    perms: PermCache,
}

fn file_node(resolved: &Resolved) -> Option<&NodeRow> {
    resolved
        .node
        .as_ref()
        .filter(|node| node.kind == NodeKind::File)
}

impl<'a> Access<'a> {
    pub fn new(tenant: TenantId, caller: &'a Caller) -> Self {
        Self {
            tenant,
            caller,
            perms: PermCache::default(),
        }
    }

    /// The caller's permission on one carrier: its ACL entries capped by the token's scopes.
    pub async fn perm(
        &mut self,
        conn: &mut PgConnection,
        carrier_id: CarrierId,
    ) -> AppResult<Perm> {
        self.perms
            .perm(conn, self.tenant, self.caller, carrier_id)
            .await
    }

    /// Caches the caller's permission on each of `carrier_ids` with one query, so that the
    /// checks of many items that follow ask the database nothing more about them.
    pub async fn load_perms(
        &mut self,
        conn: &mut PgConnection,
        carrier_ids: &[CarrierId],
    ) -> AppResult<()> {
        self.perms
            .load(conn, self.tenant, self.caller, carrier_ids)
            .await
    }

    pub async fn can_read(
        &mut self,
        conn: &mut PgConnection,
        carrier_id: CarrierId,
    ) -> AppResult<bool> {
        Ok(self.perm(conn, carrier_id).await?.read)
    }

    /// The carriers the caller may read.
    pub async fn readable(&mut self, conn: &mut PgConnection) -> AppResult<Readable> {
        self.perms.readable(conn, self.tenant, self.caller).await
    }

    /// Whether the route to a path may be used at all: the token's `paths` cover the
    /// requested and the physical path, and every link on the way is readable. Run it before
    /// any "something below is readable" fallback, so that the fallback never makes a hidden
    /// link usable. Errors name the requested path, never the physical one.
    ///
    /// The order matters: a hidden link whose target lies outside `paths` must answer
    /// `not_found`, so the physical path is only checked once the links are known readable.
    pub async fn check_route(
        &mut self,
        conn: &mut PgConnection,
        resolved: &Resolved,
    ) -> AppResult<()> {
        check_requested_path(self.caller, &resolved.requested)?;
        for link in &resolved.traversed_links {
            if !self.can_read(conn, link.link_carrier).await? {
                return Err(AppError::not_found(&resolved.requested));
            }
        }
        if !paths_allow(self.caller, &[&resolved.physical]) {
            return Err(AppError::forbidden(OUTSIDE_PATHS));
        }
        Ok(())
    }

    /// `check_route`, then read (and for `Need::Write`, write) access on the node's carrier.
    pub async fn check(
        &mut self,
        conn: &mut PgConnection,
        resolved: &Resolved,
        need: Need,
    ) -> AppResult<Perm> {
        self.check_route(conn, resolved).await?;
        self.check_carrier(conn, resolved, need).await
    }

    /// The carrier part of `check`, for callers that checked the route already.
    pub async fn check_carrier(
        &mut self,
        conn: &mut PgConnection,
        resolved: &Resolved,
        need: Need,
    ) -> AppResult<Perm> {
        let perm = self.perm(conn, resolved.carrier_id).await?;
        carrier_allows(resolved, perm, need)?;
        Ok(perm)
    }

    /// A folder is visible when the caller can read its own node, or when something under it
    /// is readable (folders on the way to shared content). An anchor the caller cannot read
    /// is therefore visible exactly like an implicit folder. Returns `None` when the folder
    /// is not visible, and otherwise the caller's permission on the folder's carrier, with
    /// `read` (and so `write`) false when only the descendant fallback makes it visible:
    /// nothing about the folder's own node may then be shown.
    ///
    /// The route (token paths, links on the way) is checked first, with its errors
    /// propagated: the descendant fallback must never make a hidden link usable.
    pub async fn folder_visibility(
        &mut self,
        conn: &mut PgConnection,
        resolved: &Resolved,
    ) -> AppResult<Option<Perm>> {
        self.check_route(conn, resolved).await?;
        let perm = self.perm(conn, resolved.carrier_id).await?;
        let readable_below = self.readable_below_if_needed(conn, resolved, perm).await?;
        folder_perm(resolved, perm, readable_below)
    }

    /// Whether something readable lies below the path, looked up only when the folder rule
    /// needs it (`folder_needs_look_below`).
    async fn readable_below_if_needed(
        &mut self,
        conn: &mut PgConnection,
        resolved: &Resolved,
        perm: Perm,
    ) -> AppResult<Option<bool>> {
        if !folder_needs_look_below(resolved, perm) {
            return Ok(None);
        }
        let readable = self.readable(conn).await?;
        let below =
            has_readable_descendant(conn, self.tenant, &resolved.physical, &readable).await?;
        Ok(Some(below))
    }

    /// The shared rule for a path that may hold a file, a link or a folder: a file or link
    /// needs `need` on its own carrier (with `check`'s errors), anything else is a folder
    /// that must be visible.
    pub async fn classify_target<'r>(
        &mut self,
        conn: &mut PgConnection,
        resolved: &'r Resolved,
        need: Need,
    ) -> AppResult<Target<'r>> {
        self.check_route(conn, resolved).await?;
        let perm = self.perm(conn, resolved.carrier_id).await?;
        let readable_below = match entry_node(resolved) {
            Some(_) => None,
            None => self.readable_below_if_needed(conn, resolved, perm).await?,
        };
        decide_target(resolved, perm, readable_below, need)
    }

    /// The answer for a structural error caused by `obstruction`, decided in `check_route`'s
    /// order: `None` reveals the error. The obstructing node must also lie inside the token's
    /// paths, since the error tells that something is there.
    pub async fn obstruction_answer(
        &mut self,
        conn: &mut PgConnection,
        obstruction: &Obstruction,
    ) -> AppResult<Option<AppError>> {
        let outside_paths = || Some(obstruction.replaced_by(AppError::forbidden(OUTSIDE_PATHS)));
        if !paths_allow(self.caller, &[&obstruction.requested]) {
            return Ok(outside_paths());
        }
        for carrier_id in &obstruction.link_carriers {
            if !self.can_read(conn, *carrier_id).await? {
                return Ok(Some(obstruction.concealed()));
            }
        }
        if !paths_allow(self.caller, &[&obstruction.physical]) {
            return Ok(outside_paths());
        }
        if !paths_allow(self.caller, &[&obstruction.path])
            || !self.can_read(conn, obstruction.node_carrier).await?
        {
            return Ok(Some(obstruction.concealed()));
        }
        Ok(None)
    }

    /// Reads and deletes need a file at the path. Anything else is a folder to callers who
    /// can see one there (`folder_visibility`), and does not exist for everyone else. Errors
    /// name the requested path, never the physical one. Returns the file, borrowed from
    /// `resolved`, with the caller's permission on it.
    pub async fn check_existing_file<'r>(
        &mut self,
        conn: &mut PgConnection,
        resolved: &'r Resolved,
        need: Need,
    ) -> AppResult<(&'r NodeRow, Perm)> {
        let Some(file) = file_node(resolved) else {
            return Err(match self.folder_visibility(conn, resolved).await? {
                Some(_) => AppError::is_a_directory(&resolved.requested),
                None => AppError::not_found(&resolved.requested),
            });
        };
        let perm = self.check(conn, resolved, need).await?;
        Ok((file, perm))
    }

    /// Whether `node` may be shown as far as its link target goes: always for a file or a
    /// folder, and for a link only when its target is visible (`target_visible`).
    pub async fn can_see_target(
        &mut self,
        conn: &mut PgConnection,
        node: &NodeRow,
    ) -> AppResult<bool> {
        if node.kind != NodeKind::Link {
            return Ok(true);
        }
        let Some(target) = &node.target else {
            return Ok(false);
        };
        self.target_visible(conn, target).await
    }

    /// Whether a link to `target` may be shown, since its `link_target` names the target:
    /// the target must lie inside the token's paths and be readable, or, for a folder
    /// target, be visible through readable content below it, as `folder_visibility` shows a
    /// folder. `stat`, `list`, `lookup` and the search scopes all decide with this.
    pub async fn target_visible(
        &mut self,
        conn: &mut PgConnection,
        target: &LinkTarget,
    ) -> AppResult<bool> {
        if !paths_allow(self.caller, &[&target.path]) {
            return Ok(false);
        }
        let readable = self.readable(conn).await?;
        if readable.allows(target.carrier_id) {
            return Ok(true);
        }
        if target.kind != NodeKind::Dir {
            return Ok(false);
        }
        has_readable_descendant(conn, self.tenant, &target.path, &readable).await
    }

    /// `check_file_write` for a single path: looks up the node below a free path itself,
    /// where a batch looks them up for all its paths at once.
    pub async fn check_single_file_write(
        &mut self,
        conn: &mut PgConnection,
        resolved: &Resolved,
    ) -> AppResult<()> {
        let below = self.node_below_free_path(conn, resolved).await?;
        self.check_file_write(conn, resolved, below.as_ref()).await
    }

    /// For a free path, a node below it (`node_below`), as `check_file_write` takes it.
    async fn node_below_free_path(
        &mut self,
        conn: &mut PgConnection,
        resolved: &Resolved,
    ) -> AppResult<Option<NodeBelow>> {
        if resolved.node.is_some() {
            return Ok(None);
        }
        let readable = self.readable(conn).await?;
        node_below(conn, self.tenant, &resolved.physical, &readable).await
    }

    /// Writes need a file or a free path. A folder the caller can see is `is_a_directory`
    /// whatever their write access, as a read answers it; an anchor they cannot see is
    /// `not_found`. `below` is a node under a free path (`node_below_free_path`), if any;
    /// one the caller cannot see is left to `reject_nodes_below`.
    pub async fn check_file_write(
        &mut self,
        conn: &mut PgConnection,
        resolved: &Resolved,
        below: Option<&NodeBelow>,
    ) -> AppResult<()> {
        match &resolved.node {
            Some(node) if node.kind == NodeKind::File => {
                self.check(conn, resolved, Need::Write).await?;
                Ok(())
            }
            Some(_) => Err(match self.folder_visibility(conn, resolved).await? {
                Some(_) => AppError::is_a_directory(&resolved.requested),
                None => AppError::not_found(&resolved.requested),
            }),
            None => {
                self.check_route(conn, resolved).await?;
                let readable = self.readable(conn).await?;
                if below.is_some_and(|node| readable.allows(node.carrier_id)) {
                    return Err(AppError::is_a_directory(&resolved.requested));
                }
                self.check_carrier(conn, resolved, Need::Write).await?;
                Ok(())
            }
        }
    }

    /// Whether the caller may move or delete the subtree at the physical path `root`: write
    /// access on every carrier in it and, when it holds a file or folder with its own ACL, on
    /// the carrier that governs `root`'s parent (`check_write_above`).
    ///
    /// One lookup covers every depth: a carrier nested in another has a parent governed by a
    /// carrier of the subtree, which the first check covers. Only the outermost ones have a
    /// parent governed from outside, and `root`'s parent has the same carrier.
    pub async fn check_subtree_removable(
        &mut self,
        conn: &mut PgConnection,
        root: &FsPath,
        rows: &[SubtreeRow],
    ) -> AppResult<()> {
        self.check_subtree_writable(conn, rows).await?;
        if rows.iter().any(SubtreeRow::is_carrier) {
            self.check_write_above(conn, root).await?;
        }
        Ok(())
    }

    /// Whether the caller, who may write `file`, may also move or delete it: with its own ACL
    /// that needs write access above it (`check_write_above`). A file that inherits is governed
    /// by the same carrier as its folder, so there is nothing more to ask.
    pub async fn check_file_removable(
        &mut self,
        conn: &mut PgConnection,
        file: &NodeRow,
    ) -> AppResult<()> {
        if file.is_carrier() {
            self.check_write_above(conn, &file.path).await?;
        }
        Ok(())
    }

    /// Write access on the carrier that governs the parent of the physical path `path`. As in
    /// Unix, removing an entry changes the folder above it; without this, write access to a file
    /// or folder would be enough to take it away together with the ACL an admin gave it.
    async fn check_write_above(&mut self, conn: &mut PgConnection, path: &FsPath) -> AppResult<()> {
        if self.caller.bypasses_acl() {
            return Ok(());
        }
        let above = parent_carrier(conn, self.tenant, path, NO_LINK_HOPS).await?;
        self.check_removal_from(conn, above).await
    }

    /// `check_write_above` for a caller that already knows the carrier `above`.
    pub async fn check_removal_from(
        &mut self,
        conn: &mut PgConnection,
        above: CarrierId,
    ) -> AppResult<()> {
        if self.perm(conn, above).await?.write {
            return Ok(());
        }
        Err(AppError::forbidden(
            "moving or deleting a file or folder with its own ACL needs write access on the \
             folder above it",
        ))
    }

    /// All or nothing: the caller must be able to write every carrier the subtree's nodes
    /// use.
    async fn check_subtree_writable(
        &mut self,
        conn: &mut PgConnection,
        rows: &[SubtreeRow],
    ) -> AppResult<()> {
        let carriers: HashSet<CarrierId> = rows.iter().map(|row| row.carrier_id).collect();
        for carrier_id in carriers {
            if !self.perm(conn, carrier_id).await?.write {
                return Err(AppError::forbidden("part of the subtree is not writable"));
            }
        }
        Ok(())
    }

    /// The caller's permission on a link's target, or `None` when the link must stay hidden
    /// (`target_visible`). A folder target seen only through readable content below it
    /// grants nothing on its own node.
    pub async fn link_target_perm(
        &mut self,
        conn: &mut PgConnection,
        link: &NodeRow,
    ) -> AppResult<Option<Perm>> {
        let target = link
            .target
            .as_ref()
            .ok_or_else(|| AppError::internal("link without a target"))?;
        if !self.target_visible(conn, target).await? {
            return Ok(None);
        }
        let perm = self.perm(conn, target.carrier_id).await?;
        Ok(Some(Perm {
            read: perm.read,
            write: perm.read && perm.write,
        }))
    }
}

/// The file or link at the path, which `classify_target` answers as an entry.
fn entry_node(resolved: &Resolved) -> Option<&NodeRow> {
    resolved
        .node
        .as_ref()
        .filter(|node| node.kind != NodeKind::Dir)
}

/// The caller's permission on the path's carrier must allow `need`: no read is `not_found`
/// (the node stays hidden), read without the write a write needs is `forbidden`.
fn carrier_allows(resolved: &Resolved, perm: Perm, need: Need) -> AppResult<()> {
    if !perm.read {
        return Err(AppError::not_found(&resolved.requested));
    }
    if need == Need::Write && !perm.write {
        return Err(AppError::forbidden("no write access"));
    }
    Ok(())
}

/// Only a folder without a row the caller can read depends on what lies below it.
fn folder_needs_look_below(resolved: &Resolved, perm: Perm) -> bool {
    resolved.node.is_none() || !perm.read
}

/// The folder rule of `Access::folder_visibility`, on what was already looked up.
/// `readable_below` may be `None` only when `folder_needs_look_below` is false.
fn folder_perm(
    resolved: &Resolved,
    perm: Perm,
    readable_below: Option<bool>,
) -> AppResult<Option<Perm>> {
    if !folder_needs_look_below(resolved, perm) {
        return Ok(Some(perm));
    }
    let readable_below = readable_below
        .ok_or_else(|| AppError::internal("folder visibility decided without looking below"))?;
    Ok(readable_below.then_some(Perm {
        read: perm.read,
        write: perm.read && perm.write,
    }))
}

/// `Access::classify_target`'s decision, once the route is checked and the caller's
/// permission on the carrier (`perm`) and, where the folder rule needs it, whether something
/// readable lies below the path (`readable_below`) are known. Pure, so that a caller that
/// loaded them in one query decides exactly as `classify_target` does.
pub(crate) fn decide_target<'r>(
    resolved: &'r Resolved,
    perm: Perm,
    readable_below: Option<bool>,
    need: Need,
) -> AppResult<Target<'r>> {
    if let Some(node) = entry_node(resolved) {
        carrier_allows(resolved, perm, need)?;
        return Ok(Target::Entry(node, perm));
    }
    Ok(match folder_perm(resolved, perm, readable_below)? {
        Some(perm) => Target::Folder(perm),
        None => Target::Hidden,
    })
}

/// What a caller who named a path directly may learn is there.
pub enum Target<'a> {
    /// A file or link, with the needed access on its carrier.
    Entry(&'a NodeRow, Perm),
    /// A folder (an anchor or an implicit folder) the caller can see; see
    /// `Access::folder_visibility`.
    Folder(Perm),
    /// Nothing the caller can see.
    Hidden,
}

/// The carriers the principal (`$2`) and its groups (`$3`) may read in the tenant (`$1`).
pub fn readable_carriers_sql() -> String {
    format!(
        "SELECT DISTINCT acl_node_id FROM acl_entries WHERE tenant_id = $1 AND can_read AND {}",
        principal_match(2, 3)
    )
}

/// Carriers the caller may read, for `acl_node_id = ANY(..)` filters.
pub async fn readable_carrier_ids(
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
) -> AppResult<Readable> {
    if caller.bypasses_acl() {
        return Ok(Readable::All);
    }
    if !caller.scopes.read {
        return Ok(Readable::Only(CarrierIds::from(Vec::new())));
    }
    let ids: Vec<CarrierId> = sqlx::query_scalar(sqlx::AssertSqlSafe(readable_carriers_sql()))
        .bind(tenant)
        .bind(&caller.principal)
        .bind(&caller.groups)
        .fetch_all(&mut *conn)
        .await
        .db("readable_carrier_ids")?;
    Ok(Readable::Only(CarrierIds::from(ids)))
}

#[cfg(test)]
mod tests {
    use mindmount_proto::error::ErrorCode;
    use uuid::Uuid;

    use super::*;
    use crate::store::history_policy::ChainPolicies;
    use crate::store::node::test_node;

    const READ_WRITE: Perm = Perm {
        read: true,
        write: true,
    };
    const NONE: Perm = Perm {
        read: false,
        write: false,
    };

    fn resolved(path: &str, node: Option<NodeKind>) -> Resolved {
        let carrier_id = CarrierId::new_v4();
        Resolved {
            requested: FsPath::parse(path).unwrap(),
            physical: FsPath::parse(path).unwrap(),
            node: node.map(|kind| test_node(path, kind, carrier_id)),
            carrier_id,
            traversed_links: Vec::new(),
            policies: ChainPolicies::default(),
            history: None,
        }
    }

    #[test]
    fn a_file_needs_read_on_its_carrier() {
        let file = resolved("/f.md", Some(NodeKind::File));
        assert!(matches!(
            decide_target(&file, READ_WRITE, None, Need::Read),
            Ok(Target::Entry(_, READ_WRITE))
        ));
        let Err(hidden) = decide_target(&file, NONE, Some(true), Need::Read) else {
            panic!("an unreadable file is not found");
        };
        assert_eq!(hidden.code, ErrorCode::NotFound);
        let read_only = Perm {
            read: true,
            write: false,
        };
        let Err(refused) = decide_target(&file, read_only, None, Need::Write) else {
            panic!("a write needs write access");
        };
        assert_eq!(refused.code, ErrorCode::Forbidden);
    }

    #[test]
    fn a_readable_folder_row_needs_no_look_below() {
        let anchor = resolved("/team", Some(NodeKind::Dir));
        assert!(!folder_needs_look_below(&anchor, READ_WRITE));
        assert!(matches!(
            decide_target(&anchor, READ_WRITE, None, Need::Read),
            Ok(Target::Folder(READ_WRITE))
        ));
    }

    #[test]
    fn a_missing_path_is_a_folder_only_with_something_readable_below() {
        let missing = resolved("/docs/x", None);
        assert!(folder_needs_look_below(&missing, READ_WRITE));
        assert!(matches!(
            decide_target(&missing, READ_WRITE, Some(true), Need::Read),
            Ok(Target::Folder(READ_WRITE))
        ));
        assert!(matches!(
            decide_target(&missing, READ_WRITE, Some(false), Need::Read),
            Ok(Target::Hidden)
        ));
        assert!(
            decide_target(&missing, READ_WRITE, None, Need::Read).is_err(),
            "never decided without the look below"
        );
    }

    #[test]
    fn an_unreadable_anchor_shows_as_an_implicit_folder_without_write() {
        let anchor = resolved("/locked", Some(NodeKind::Dir));
        let write_only = Perm {
            read: false,
            write: true,
        };
        assert!(matches!(
            decide_target(&anchor, write_only, Some(true), Need::Read),
            Ok(Target::Folder(NONE))
        ));
        assert!(matches!(
            decide_target(&anchor, write_only, Some(false), Need::Read),
            Ok(Target::Hidden)
        ));
    }

    /// The ids come from `SELECT DISTINCT` in no particular order; membership must not depend
    /// on it.
    #[test]
    fn allows_finds_every_carrier_of_an_unsorted_list() {
        let unsorted: Vec<CarrierId> = (0..64_u128)
            .rev()
            .map(|n| CarrierId::new(Uuid::from_u128(n * 7 % 64)))
            .collect();
        let readable = Readable::Only(CarrierIds::from(unsorted.clone()));
        for carrier in &unsorted {
            assert!(readable.allows(*carrier), "{carrier}");
        }
        assert!(!readable.allows(CarrierId::new(Uuid::from_u128(64))));
        assert!(!Readable::Only(CarrierIds::from(Vec::new())).allows(unsorted[0]));
        assert!(Readable::All.allows(unsorted[0]));
    }
}
