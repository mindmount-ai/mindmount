//! The history policy of a folder: inherited from the nearest anchor that sets one, and what
//! changes when an anchor's policy changes (spec 4).

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use mindmount_proto::api::HistorySetting;
use mindmount_proto::ids::{ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use sqlx::PgConnection;

use super::folder_versions::{FolderEnds, FolderPolicy, lock_folders, update_folders};
use super::node::{HistoryFlag, NodeRow};
use super::object_queue::lock_keys;
use super::resolver::Resolved;
use super::sql_count;
use super::subtree::SubtreeRow;
use crate::blobs::BlobKey;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;

/// How many days a version is kept once its state ended, when `PUT /v1/anchors` names none.
pub const DEFAULT_WINDOW_DAYS: u16 = 30;
/// The shortest and the longest window an anchor can set.
pub const WINDOW_DAYS: std::ops::RangeInclusive<u16> = 1..=365;

/// The policy a path is under while its history is on: the anchor that turned it on, its
/// window, and when history started there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryPolicy {
    pub anchor_id: NodeId,
    pub window_days: u16,
    pub since: DateTime<Utc>,
}

/// An anchor on a resolved path's chain that sets its own policy.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PolicyAnchor {
    pub path: FsPath,
    pub id: NodeId,
    #[sqlx(flatten)]
    pub flag: HistoryFlag,
}

impl PolicyAnchor {
    /// The anchor a node is when it is a folder that sets a policy of its own; `path` gives
    /// its path, built only then.
    pub fn of_folder(
        kind: NodeKind,
        id: NodeId,
        flag: HistoryFlag,
        path: impl FnOnce() -> FsPath,
    ) -> Option<Self> {
        (kind == NodeKind::Dir && flag.is_set()).then(|| Self {
            path: path(),
            id,
            flag,
        })
    }
}

/// The anchors on a path's chain that set a policy, from the root down. Every path on the
/// chain inherits from the nearest of them at or above it.
#[derive(Debug, Clone, Default)]
pub struct ChainPolicies(Vec<PolicyAnchor>);

impl ChainPolicies {
    /// The anchors among `rows` (the rows of `physical`'s chain) that set a policy. A chain
    /// with none, every resolve in a tree without history, builds no list of its paths.
    pub fn from_chain(rows: &HashMap<FsPath, NodeRow>, physical: &FsPath) -> Self {
        if !rows
            .values()
            .any(|row| row.kind == NodeKind::Dir && row.history.is_set())
        {
            return Self::default();
        }
        Self(
            physical
                .ancestors_and_self()
                .iter()
                .filter_map(|step| rows.get(step))
                .filter_map(|row| {
                    PolicyAnchor::of_folder(row.kind, row.id, row.history, || row.path.clone())
                })
                .collect(),
        )
    }

    /// Whether no anchor sets a policy: no path of the chain is versioned.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// These policies with `more` anchors added: anchors of other chains, or anchors that
    /// a move takes along. Kept in path order, so an anchor comes after every anchor above it.
    pub fn with(&self, more: impl IntoIterator<Item = PolicyAnchor>) -> Self {
        let mut anchors = self.0.clone();
        anchors.extend(more);
        anchors.sort_by(|a, b| a.path.cmp(&b.path));
        anchors.dedup_by(|a, b| a.path == b.path);
        Self(anchors)
    }

    /// The effective policy at `path`, a path on the chain: the nearest anchor at or above it
    /// that sets one, when that one is on.
    pub fn at(&self, path: &FsPath) -> Option<HistoryPolicy> {
        self.nearest(|anchor| path.is_same_or_descendant_of(&anchor.path))
    }

    /// The policy `path` would inherit if it set none: the nearest anchor strictly above it.
    pub fn inherited(&self, path: &FsPath) -> Option<HistoryPolicy> {
        self.nearest(|anchor| anchor.path != *path && path.is_same_or_descendant_of(&anchor.path))
    }

    fn nearest(&self, governs: impl Fn(&PolicyAnchor) -> bool) -> Option<HistoryPolicy> {
        let anchor = self.0.iter().rev().find(|anchor| governs(anchor))?;
        match anchor.flag {
            HistoryFlag::On { window_days, since } => Some(HistoryPolicy {
                anchor_id: anchor.id,
                window_days,
                since,
            }),
            HistoryFlag::Off { .. } | HistoryFlag::Inherit { .. } => None,
        }
    }
}

/// The anchors among `rows` (a subtree) that set a policy, at their paths moved from
/// `rebase.0` to `rebase.1` when given.
pub fn subtree_anchors(
    rows: &[SubtreeRow],
    rebase: Option<(&FsPath, &FsPath)>,
) -> Vec<PolicyAnchor> {
    rows.iter()
        .filter_map(|row| {
            PolicyAnchor::of_folder(row.kind, row.id, row.history, || match rebase {
                Some((from, to)) => row.path.rebase(from, to),
                None => row.path.clone(),
            })
        })
        .collect()
}

/// The anchors that set a policy among the paths `$2`.
pub const POLICIES_ABOVE_SQL: &str = "SELECT id, path, history, history_window_days,
            history_since, history_until
     FROM nodes WHERE tenant_id = $1 AND path = ANY($2) AND kind = 'dir' AND history IS NOT NULL";

/// The policies of the chains of `paths`, for paths no resolver walked: the links a delete
/// removes with their target. One statement; none for no path.
pub async fn policies_above(
    conn: &mut PgConnection,
    tenant: TenantId,
    paths: &[&FsPath],
) -> AppResult<ChainPolicies> {
    if paths.is_empty() {
        return Ok(ChainPolicies::default());
    }
    let mut chain: BTreeSet<&str> = BTreeSet::new();
    let ancestors: Vec<FsPath> = paths.iter().flat_map(|path| path.ancestors()).collect();
    chain.extend(ancestors.iter().map(FsPath::as_str));
    let anchors: Vec<PolicyAnchor> = sqlx::query_as(POLICIES_ABOVE_SQL)
        .bind(tenant)
        .bind(chain.into_iter().collect::<Vec<_>>())
        .fetch_all(&mut *conn)
        .await
        .db("policies_above")?;
    Ok(ChainPolicies::default().with(anchors))
}

/// What `PUT /v1/anchors` asks an anchor's own policy to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicySetting {
    Inherit,
    On { window_days: u16 },
    Off,
}

impl PolicySetting {
    /// The setting a request names; `window_days` outside the range or without `"on"` is
    /// refused.
    pub fn from_request(
        history: Option<HistorySetting>,
        window_days: Option<u16>,
    ) -> AppResult<Self> {
        match (history, window_days) {
            (Some(HistorySetting::On), window_days) => {
                let window_days = window_days.unwrap_or(DEFAULT_WINDOW_DAYS);
                if !WINDOW_DAYS.contains(&window_days) {
                    return Err(AppError::invalid_request(format!(
                        "window_days must be {} to {}",
                        WINDOW_DAYS.start(),
                        WINDOW_DAYS.end()
                    )));
                }
                Ok(Self::On { window_days })
            }
            (_, Some(_)) => Err(AppError::invalid_request(
                "window_days is allowed only with history \"on\"",
            )),
            (Some(HistorySetting::Off), None) => Ok(Self::Off),
            (None, None) => Ok(Self::Inherit),
        }
    }
}

/// A change of an anchor's policy: a new setting, or the anchor's removal (its paths then
/// inherit, as with `Inherit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyChange {
    Set(PolicySetting),
    Remove,
}

/// A history start or end column as a policy change leaves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stamp {
    Keep,
    /// The database clock: the change's transaction time.
    Now,
    Set(Option<DateTime<Utc>>),
}

impl Stamp {
    fn mode(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Now => "now",
            Self::Set(_) => "set",
        }
    }

    fn value(self) -> Option<DateTime<Utc>> {
        match self {
            Self::Set(value) => value,
            Self::Keep | Self::Now => None,
        }
    }
}

/// The history start (`since`) and end (`until`) the changed anchor gets, from the effective
/// policy of its paths before and after the change (spec 4). History starts now when it
/// was not on; an override of a policy that was already on copies the start it inherited;
/// history ends now when it was on and is not any more, and the anchor records the start it
/// had, so a view of an off folder under an on one before that start is refused rather than
/// answered in part. `until` is cleared at the next start,
/// and whenever the anchor itself is set on: an end left from an earlier off period of its
/// own would otherwise refuse views of a folder whose history is on.
pub(crate) fn anchor_stamps(
    before: Option<&HistoryPolicy>,
    after_on: bool,
    setting: PolicySetting,
) -> (Stamp, Stamp) {
    match (before, after_on) {
        (None, true) => (Stamp::Now, Stamp::Set(None)),
        (Some(before), false) => (Stamp::Set(Some(before.since)), Stamp::Now),
        (Some(before), true) if matches!(setting, PolicySetting::On { .. }) => {
            (Stamp::Set(Some(before.since)), Stamp::Set(None))
        }
        (Some(_), true) | (None, false) => (Stamp::Keep, Stamp::Keep),
    }
}

/// Writes the anchor's own policy columns; returns its history start.
async fn set_anchor_policy(
    conn: &mut PgConnection,
    tenant: TenantId,
    anchor: NodeId,
    setting: PolicySetting,
    (since, until): (Stamp, Stamp),
) -> AppResult<Option<DateTime<Utc>>> {
    let (history, window_days) = match setting {
        PolicySetting::Inherit => (None, None),
        PolicySetting::On { window_days } => (Some(true), Some(i32::from(window_days))),
        PolicySetting::Off => (Some(false), None),
    };
    sqlx::query_scalar(
        "UPDATE nodes SET history = $3, history_window_days = $4,
                history_since = CASE $5 WHEN 'keep' THEN history_since WHEN 'now' THEN now()
                                ELSE $6::timestamptz END,
                history_until = CASE $7 WHEN 'keep' THEN history_until WHEN 'now' THEN now()
                                ELSE $8::timestamptz END
         WHERE tenant_id = $1 AND id = $2 RETURNING history_since",
    )
    .bind(tenant)
    .bind(anchor)
    .bind(history)
    .bind(window_days)
    .bind(since.mode())
    .bind(since.value())
    .bind(until.mode())
    .bind(until.value())
    .fetch_one(&mut *conn)
    .await
    .db("set_anchor_policy")
}

/// A policy change as `apply_policy_change` applies it.
pub struct AppliedPolicyChange {
    pub change: PolicyChange,
    /// The anchor's `policy` change row.
    pub change_id: ChangeId,
    /// The folders above the anchor that its own creation or removal may start or end.
    pub entry_folders: Vec<FolderPolicy>,
    /// The most entries below the anchor that turning history on there may version.
    pub cap: usize,
}

/// Applies `change` to `anchor` (resolved as `resolved`, under its exclusive path lock, so no
/// write below it runs meanwhile), recorded as the change `change_id`: the anchor's policy
/// columns and history start and end; and, when its paths become versioned, a version for
/// every file there (resumed or a baseline) and the rows of the folders whose parent becomes
/// versioned, over at most `cap` entries; when its own window changes, the window and expiry
/// of every version and folder row it made. The folders above the anchor that its own
/// creation or removal may start or end are locked and updated with the rest. For a removal,
/// the anchor's row is already gone.
pub async fn apply_policy_change(
    conn: &mut PgConnection,
    tenant: TenantId,
    resolved: &Resolved,
    anchor: &NodeRow,
    applied: AppliedPolicyChange,
) -> AppResult<()> {
    let AppliedPolicyChange {
        change,
        change_id,
        entry_folders,
        cap,
    } = applied;
    let before = resolved.policies.at(&anchor.path);
    let inherited = resolved.policies.inherited(&anchor.path);
    let after = match change {
        PolicyChange::Set(setting) => {
            let after_on = match setting {
                PolicySetting::On { .. } => true,
                PolicySetting::Off => false,
                PolicySetting::Inherit => inherited.is_some(),
            };
            let stamps = anchor_stamps(before.as_ref(), after_on, setting);
            let since = set_anchor_policy(conn, tenant, anchor.id, setting, stamps).await?;
            match setting {
                PolicySetting::On { window_days } => Some(HistoryPolicy {
                    anchor_id: anchor.id,
                    window_days,
                    since: since.ok_or_else(|| AppError::internal("history on with no start"))?,
                }),
                PolicySetting::Off => None,
                PolicySetting::Inherit => inherited,
            }
        }
        PolicyChange::Remove => inherited,
    };

    let newly_versioned = match (before, after) {
        (None, Some(after)) => {
            Some(read_newly_versioned(conn, tenant, &anchor.path, after, cap).await?)
        }
        _ => None,
    };
    let region_folders: &[FolderPolicy] = newly_versioned
        .as_ref()
        .map_or(&[], |region| region.folders.as_slice());
    lock_folders(conn, tenant, entry_folders.iter().chain(region_folders)).await?;
    if let Some(region) = &newly_versioned {
        version_files(conn, tenant, region).await?;
    }
    update_folders(
        conn,
        tenant,
        change_id,
        &entry_folders,
        FolderEnds::NONE_REMOVED,
    )
    .await?;
    // The newly governed folders: rows left open from an earlier period end here, with no
    // record of who could read the folder when it emptied.
    update_folders(conn, tenant, change_id, region_folders, FolderEnds::Unknown).await?;
    match (before, after) {
        (Some(before), Some(after))
            if before.anchor_id == anchor.id
                && after.anchor_id == anchor.id
                && before.window_days != after.window_days =>
        {
            change_window(conn, tenant, anchor.id, after.window_days).await
        }
        _ => Ok(()),
    }
}

/// A node below the anchor, row-locked, as turning history on needs it.
#[derive(Debug, sqlx::FromRow)]
struct SubtreeNode {
    id: NodeId,
    path: FsPath,
    kind: NodeKind,
    sets_policy: bool,
    object_key: Option<BlobKey>,
    history_change_id: Option<ChangeId>,
    /// For a file, its newest change: a baseline is keyed by it.
    newest_change: Option<ChangeId>,
    newest_change_path: Option<FsPath>,
    newest_change_at: Option<DateTime<Utc>>,
}

/// Locks every node below `anchor` and reads it with, for a file, its newest change; at most
/// `limit` rows.
const LOCK_SUBTREE_SQL: &str = "SELECT n.id, n.path, n.kind, n.history IS NOT NULL AS sets_policy,
            n.object_key, n.history_change_id, c.id AS newest_change,
            c.path AS newest_change_path, c.created_at AS newest_change_at
     FROM nodes n
     LEFT JOIN LATERAL (
         SELECT c.id, c.path, c.created_at FROM changes c
         WHERE c.tenant_id = $1 AND c.node_id = n.id AND n.kind = 'file'
         ORDER BY c.id DESC LIMIT 1
     ) c ON true
     WHERE n.tenant_id = $1 AND n.path > $2 AND n.path < $3
     ORDER BY n.path LIMIT $4
     FOR UPDATE OF n";

/// The folders below the anchor that have an open row, maybe left from an earlier period.
const OPEN_FOLDERS_SQL: &str = "SELECT path FROM folder_versions
     WHERE tenant_id = $1 AND superseded_by IS NULL AND path > $2 AND path < $3";

/// The paths below an anchor whose policy is the anchor's: those not at or below a nested
/// anchor that sets its own.
pub(crate) struct Region<'a> {
    anchor: &'a FsPath,
    nested: Vec<&'a FsPath>,
}

impl<'a> Region<'a> {
    pub(crate) fn new(anchor: &'a FsPath, nested: Vec<&'a FsPath>) -> Self {
        Self { anchor, nested }
    }

    /// Whether `path` takes its policy from the anchor.
    pub(crate) fn governs(&self, path: &FsPath) -> bool {
        path.is_same_or_descendant_of(self.anchor)
            && !self
                .nested
                .iter()
                .any(|nested| path.is_same_or_descendant_of(nested))
    }

    /// The folders whose parent the region governs, among the strict ancestors (below the
    /// anchor) of `entries` and the folders in `open`: the folders that get rows when the
    /// region becomes versioned. An entry under a nested anchor still makes the nested
    /// anchor a candidate; the probe decides whether each one has an entry now.
    pub(crate) fn folders_of(
        &self,
        entries: impl IntoIterator<Item = &'a FsPath>,
        open: &'a [FsPath],
    ) -> BTreeSet<FsPath> {
        let mut folders = BTreeSet::new();
        for entry in entries {
            for folder in entry.ancestors() {
                if folder != *self.anchor && folder.is_same_or_descendant_of(self.anchor) {
                    folders.insert(folder);
                }
            }
        }
        folders.extend(open.iter().cloned());
        folders.retain(|folder| folder.parent().is_some_and(|parent| self.governs(&parent)));
        folders
    }
}

/// What turning history on below an anchor versions, read with its node rows locked.
struct NewlyVersioned {
    policy: HistoryPolicy,
    /// Files whose newest version nothing changed since: resumed.
    resumed: Vec<SubtreeNode>,
    /// Every other file: a baseline each.
    baselined: Vec<SubtreeNode>,
    /// The folders whose parent becomes versioned.
    folders: Vec<FolderPolicy>,
}

/// Locks every node below `anchor` and sorts out what turning history on there versions
/// (spec 4): every file the anchor's policy now governs, resumed when its pointer names a
/// version that nothing changed since, else a baseline; and the folders whose parent becomes
/// versioned (spec 5, "Folder versions"). Over `cap` entries below the anchor: `too_large`.
async fn read_newly_versioned(
    conn: &mut PgConnection,
    tenant: TenantId,
    anchor: &FsPath,
    policy: HistoryPolicy,
    cap: usize,
) -> AppResult<NewlyVersioned> {
    let (lower, upper) = anchor.descendant_bounds();
    let nodes: Vec<SubtreeNode> = sqlx::query_as(LOCK_SUBTREE_SQL)
        .bind(tenant)
        .bind(&lower)
        .bind(&upper)
        .bind(sql_count(cap.saturating_add(1)))
        .fetch_all(&mut *conn)
        .await
        .db("lock_subtree")?;
    if nodes.len() > cap {
        return Err(AppError::too_large(format!(
            "turning history on here would version more than {cap} entries; turn history on per subfolder"
        )));
    }
    let open: Vec<FsPath> = sqlx::query_scalar(OPEN_FOLDERS_SQL)
        .bind(tenant)
        .bind(&lower)
        .bind(&upper)
        .fetch_all(&mut *conn)
        .await
        .db("open_folders")?;

    let nested: Vec<&FsPath> = nodes
        .iter()
        .filter(|node| node.kind == NodeKind::Dir && node.sets_policy)
        .map(|node| &node.path)
        .collect();
    let region = Region::new(anchor, nested);
    let folders: Vec<FolderPolicy> = region
        .folders_of(nodes.iter().map(|node| &node.path), &open)
        .into_iter()
        .map(|path| FolderPolicy { path, policy })
        .collect();
    let governed: Vec<bool> = nodes
        .iter()
        .map(|node| node.kind == NodeKind::File && region.governs(&node.path))
        .collect();
    let (resumed, baselined) = nodes
        .into_iter()
        .zip(governed)
        .filter(|(_, governed)| *governed)
        .map(|(file, _)| file)
        .partition(|file| {
            file.history_change_id.is_some() && file.history_change_id == file.newest_change
        });
    Ok(NewlyVersioned {
        policy,
        resumed,
        baselined,
        folders,
    })
}

/// Resumes and baselines the files of `region`, under one lock of the keys the baselines
/// copy. The caller holds the node rows and the folder locks.
async fn version_files(
    conn: &mut PgConnection,
    tenant: TenantId,
    region: &NewlyVersioned,
) -> AppResult<()> {
    let keys: Vec<&BlobKey> = region
        .baselined
        .iter()
        .filter_map(|file| file.object_key.as_ref())
        .collect();
    lock_keys(conn, tenant, &keys).await?;
    resume(conn, tenant, &region.resumed, &region.policy).await?;
    insert_baselines(conn, tenant, &region.baselined, &region.policy).await
}

/// Makes each file's newest version current again under `policy`: nothing changed the
/// file since it was made, and it holds its own content.
async fn resume(
    conn: &mut PgConnection,
    tenant: TenantId,
    files: &[SubtreeNode],
    policy: &HistoryPolicy,
) -> AppResult<()> {
    if files.is_empty() {
        return Ok(());
    }
    let versions: Vec<ChangeId> = files
        .iter()
        .filter_map(|file| file.history_change_id)
        .collect();
    sqlx::query(
        "UPDATE versions SET superseded_by = NULL, expires_at = NULL, window_days = $3,
                policy_node_id = $4
         WHERE tenant_id = $1 AND change_id = ANY($2)",
    )
    .bind(tenant)
    .bind(&versions)
    .bind(i32::from(policy.window_days))
    .bind(policy.anchor_id)
    .execute(&mut *conn)
    .await
    .db("resume_versions")?;
    Ok(())
}

/// Inserts a baseline for each file, keyed by its newest change, with a copy of its inline
/// bytes or its key, ends a version its pointer names that is still current, then points
/// each file at its baseline. The caller holds the node rows and the locks of the keys.
async fn insert_baselines(
    conn: &mut PgConnection,
    tenant: TenantId,
    files: &[SubtreeNode],
    policy: &HistoryPolicy,
) -> AppResult<()> {
    if files.is_empty() {
        return Ok(());
    }
    let mut node_ids = Vec::with_capacity(files.len());
    let mut change_ids = Vec::with_capacity(files.len());
    let mut paths = Vec::with_capacity(files.len());
    let mut parent_paths = Vec::with_capacity(files.len());
    let mut changed_at = Vec::with_capacity(files.len());
    for file in files {
        let (Some(change), Some(path), Some(at)) = (
            file.newest_change,
            file.newest_change_path.as_ref(),
            file.newest_change_at,
        ) else {
            return Err(AppError::internal(format!(
                "the file {} has no change to key its baseline by",
                file.path
            )));
        };
        node_ids.push(file.id);
        change_ids.push(change);
        paths.push(path.as_str());
        parent_paths.push(parent_path(path));
        changed_at.push(at);
    }
    let inserted: i64 = sqlx::query_scalar(INSERT_BASELINES_SQL)
        .bind(tenant)
        .bind(&node_ids)
        .bind(&change_ids)
        .bind(&paths)
        .bind(&parent_paths)
        .bind(&changed_at)
        .bind(i32::from(policy.window_days))
        .bind(policy.anchor_id)
        .fetch_one(&mut *conn)
        .await
        .db("insert_baselines")?;
    if usize::try_from(inserted).ok() != Some(files.len()) {
        return Err(AppError::unavailable(
            "a file's content was released while history was turned on; retry",
        ));
    }
    sqlx::query(
        "UPDATE nodes n SET history_change_id = b.change_id
         FROM unnest($2::uuid[], $3::bigint[]) AS b(node_id, change_id)
         WHERE n.tenant_id = $1 AND n.id = b.node_id",
    )
    .bind(tenant)
    .bind(&node_ids)
    .bind(&change_ids)
    .execute(&mut *conn)
    .await
    .db("point_at_baselines")?;
    Ok(())
}

/// The baselines, one statement: the version each file's pointer names is ended by the
/// baseline's change if it is still current, and each baseline copies the file's content
/// from its row. A key that was queued meanwhile is not copied (the count tells).
const INSERT_BASELINES_SQL: &str = "WITH b AS (
         SELECT * FROM unnest($2::uuid[], $3::bigint[], $4::text[], $5::text[],
                              $6::timestamptz[])
             AS b(node_id, change_id, path, parent_path, changed_at)
     ), ended AS (
         UPDATE versions v
         SET superseded_by = b.change_id,
             expires_at = b.changed_at + make_interval(days => v.window_days)
         FROM b JOIN nodes n ON n.tenant_id = $1 AND n.id = b.node_id
         WHERE v.tenant_id = $1 AND v.change_id = n.history_change_id
           AND v.superseded_by IS NULL
     ), inserted AS (
         INSERT INTO versions (tenant_id, change_id, node_id, path, parent_path, kind, content,
                               object_key, content_blocks, content_hash, size_bytes,
                               window_days, policy_node_id, updated_at)
         SELECT $1, b.change_id, b.node_id, b.path, b.parent_path, 'baseline',
                CASE WHEN n.object_key IS NULL
                     THEN coalesce(n.content_bytes, convert_to(n.content_text, 'UTF8')) END,
                n.object_key, n.content_blocks, n.content_hash, n.size_bytes, $7, $8,
                b.changed_at
         FROM b JOIN nodes n ON n.tenant_id = $1 AND n.id = b.node_id
         WHERE n.object_key IS NULL OR NOT EXISTS (
             SELECT 1 FROM object_deletes d WHERE d.tenant_id = $1 AND d.object_key = n.object_key)
         RETURNING 1
     )
     SELECT count(*) FROM inserted";

/// The folder a path is in, as `versions.parent_path` stores it.
pub(crate) fn parent_path(path: &FsPath) -> &str {
    let raw = path.as_str();
    match raw.rfind('/') {
        Some(0) | None => "/",
        Some(cut) => &raw[..cut],
    }
}

/// Sets the window of every version and folder row the anchor made, and moves each ended
/// one's expiry to its end plus the new window.
async fn change_window(
    conn: &mut PgConnection,
    tenant: TenantId,
    anchor: NodeId,
    window_days: u16,
) -> AppResult<()> {
    for (table, name) in [
        ("versions", "change_versions_window"),
        ("folder_versions", "change_folders_window"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} v SET window_days = $3,
                    expires_at = (SELECT c.created_at FROM changes c
                                  WHERE c.tenant_id = $1 AND c.id = v.superseded_by)
                                 + make_interval(days => $3)
             WHERE v.tenant_id = $1 AND v.policy_node_id = $2"
        )))
        .bind(tenant)
        .bind(anchor)
        .bind(i32::from(window_days))
        .execute(&mut *conn)
        .await
        .db(name)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn at(day: u32) -> DateTime<Utc> {
        use chrono::TimeZone;
        Utc.with_ymd_and_hms(2026, 11, day, 0, 0, 0).unwrap()
    }

    fn anchor(path: &str, flag: HistoryFlag) -> PolicyAnchor {
        PolicyAnchor {
            path: p(path),
            id: NodeId::new_v4(),
            flag,
        }
    }

    fn on(window_days: u16, day: u32) -> HistoryFlag {
        HistoryFlag::On {
            window_days,
            since: at(day),
        }
    }

    fn off() -> HistoryFlag {
        HistoryFlag::Off {
            since: None,
            until: None,
        }
    }

    #[test]
    fn the_nearest_anchor_that_sets_a_policy_wins() {
        let chain = ChainPolicies(vec![
            anchor("/docs", on(30, 1)),
            anchor("/docs/private", off()),
            anchor("/docs/private/kept", on(7, 2)),
        ]);
        assert_eq!(chain.at(&p("/docs/a.md")).unwrap().window_days, 30);
        assert_eq!(chain.at(&p("/docs/private/a.md")), None);
        assert_eq!(
            chain.at(&p("/docs/private/kept/a.md")).unwrap().window_days,
            7
        );
        assert_eq!(chain.at(&p("/other")), None, "unset is not on");
        assert_eq!(
            chain.inherited(&p("/docs/private")).unwrap().window_days,
            30,
            "an anchor inherits from the one above it, not from itself"
        );
        assert_eq!(chain.inherited(&p("/docs/private/kept")), None);
    }

    #[test]
    fn a_window_needs_on_and_stays_in_range() {
        let on = Some(HistorySetting::On);
        assert_eq!(
            PolicySetting::from_request(on, None).unwrap(),
            PolicySetting::On {
                window_days: DEFAULT_WINDOW_DAYS
            }
        );
        assert_eq!(
            PolicySetting::from_request(on, Some(365)).unwrap(),
            PolicySetting::On { window_days: 365 }
        );
        for (history, window) in [
            (on, Some(0)),
            (on, Some(366)),
            (Some(HistorySetting::Off), Some(7)),
            (None, Some(7)),
        ] {
            assert!(PolicySetting::from_request(history, window).is_err());
        }
        assert_eq!(
            PolicySetting::from_request(None, None).unwrap(),
            PolicySetting::Inherit
        );
    }

    fn policy(day: u32) -> HistoryPolicy {
        HistoryPolicy {
            anchor_id: NodeId::new_v4(),
            window_days: 30,
            since: at(day),
        }
    }

    #[test]
    fn history_start_and_end_follow_the_effective_policy() {
        let set_on = PolicySetting::On { window_days: 7 };
        assert_eq!(
            anchor_stamps(None, true, set_on),
            (Stamp::Now, Stamp::Set(None)),
            "on where it was not: starts now, the old end is cleared"
        );
        assert_eq!(
            anchor_stamps(Some(&policy(3)), true, set_on),
            (Stamp::Set(Some(at(3))), Stamp::Set(None)),
            "an override under an on folder copies the start it inherited and clears an old end"
        );
        assert_eq!(
            anchor_stamps(Some(&policy(3)), false, PolicySetting::Off),
            (Stamp::Set(Some(at(3))), Stamp::Now),
            "off ends history now and records the start it had, its own or inherited"
        );
        assert_eq!(
            anchor_stamps(Some(&policy(3)), false, PolicySetting::Inherit),
            (Stamp::Set(Some(at(3))), Stamp::Now),
            "inherit under an off or unset parent counts as off"
        );
        assert_eq!(
            anchor_stamps(None, true, PolicySetting::Inherit),
            (Stamp::Now, Stamp::Set(None)),
            "inherit of an off anchor under an on one starts history"
        );
        assert_eq!(
            anchor_stamps(None, false, PolicySetting::Off),
            (Stamp::Keep, Stamp::Keep)
        );
        assert_eq!(
            anchor_stamps(Some(&policy(3)), true, PolicySetting::Inherit),
            (Stamp::Keep, Stamp::Keep),
            "still on through the parent: nothing to stamp"
        );
    }

    #[test]
    fn setting_on_clears_an_old_end_even_under_an_on_folder() {
        let set_on = PolicySetting::On { window_days: 7 };
        for before in [None, Some(policy(3))] {
            let (_, until) = anchor_stamps(before.as_ref(), true, set_on);
            assert_eq!(until, Stamp::Set(None), "before: {before:?}");
        }
    }

    #[test]
    fn the_region_stops_at_nested_anchors_that_set_a_policy() {
        let docs = p("/docs");
        let off = p("/docs/a/off");
        let region = Region::new(&docs, vec![&off]);
        assert!(region.governs(&p("/docs/a/b.md")));
        assert!(!region.governs(&p("/docs/a/off")));
        assert!(!region.governs(&p("/docs/a/off/c.md")));
        assert!(!region.governs(&p("/elsewhere")));

        let entries = [
            p("/docs/a/b.md"),
            p("/docs/a/off/deep/c.md"),
            p("/docs/top.md"),
        ];
        let open = [p("/docs/gone"), p("/docs/a/off/deep")];
        let folders: Vec<String> = region
            .folders_of(entries.iter(), &open)
            .into_iter()
            .map(|folder| folder.to_string())
            .collect();
        assert_eq!(
            folders,
            ["/docs/a", "/docs/a/off", "/docs/gone"],
            "a folder gets rows when the region governs its parent, whatever its own policy"
        );
    }

    #[test]
    fn a_parent_path_is_the_folder_a_path_is_in() {
        assert_eq!(parent_path(&p("/a.md")), "/");
        assert_eq!(parent_path(&p("/docs/sub/a.md")), "/docs/sub");
    }
}
