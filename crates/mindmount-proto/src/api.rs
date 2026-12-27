//! Request and response bodies. Every field is always serialised: a `None` is an explicit
//! `null`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{ApiError, ErrorCode};
use crate::ids::{CarrierId, ChangeId, ETag, NodeId, OperationId, Version};
use crate::path::FsPath;
use crate::types::{ChangeOp, EntryMeta, NodeKind, VersionKind};
use crate::wire::At;

/// Stored per-tenant overrides; `None` means "use the server default". A `PUT` replaces
/// every setting, so an unknown (misspelled) field is rejected rather than silently
/// resetting the one it meant.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantSettings {
    pub inline_max_bytes: Option<usize>,
}

/// Request bodies are strict so that a misspelled optional field (a concurrency guard) is
/// refused instead of dropped; responses stay lenient so that an older client reads a newer server.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutAnchorRequest {
    pub path: FsPath,
    /// The folder's history policy; `null` (or absent) inherits it from the folder above.
    #[serde(default)]
    pub history: Option<HistorySetting>,
    /// How many days a version is kept once its state ended: 1 to 365, 30 when absent. Only
    /// with `"on"`.
    #[serde(default)]
    pub window_days: Option<u16>,
}

/// A folder's own history policy, as `PUT /v1/anchors` sets it.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistorySetting {
    /// Every change of a file below keeps a version.
    On,
    /// No new versions below, whatever the folders above say.
    Off,
}

crate::names::wire_names!(HistorySetting, "history setting", { On => "on", Off => "off" });

/// `GET /v1/anchors`: a page of anchors in path order. `next_cursor` is passed back as
/// `cursor` for the next page; `None` on the last one.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnchorsResponse {
    pub anchors: Vec<AnchorEntry>,
    pub next_cursor: Option<FsPath>,
}

/// An anchor with its history policy and the size of the history it made: the versions whose
/// policy is this anchor's, and their content bytes in Postgres and in S3 (logical bytes: a
/// chunk that several versions share counts once per version).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnchorEntry {
    pub path: FsPath,
    /// The anchor's own policy; `null` inherits it.
    pub history: Option<HistorySetting>,
    /// Set with `"on"`.
    pub window_days: Option<u16>,
    /// When history last started here.
    pub history_since: Option<DateTime<Utc>>,
    /// When history last ended here; `null` while on.
    pub history_until: Option<DateTime<Utc>>,
    pub versions: u64,
    pub bytes_inline: u64,
    pub bytes_object: u64,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateLinkRequest {
    pub path: FsPath,
    pub target: FsPath,
    /// Whether tree/glob/grep descend into this link. Defaults to false.
    #[serde(default)]
    pub traverse: bool,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalType {
    User,
    Group,
    Tenant,
}

crate::names::wire_names!(PrincipalType, "principal type", {
    User => "user", Group => "group", Tenant => "tenant"
});

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AclEntry {
    pub principal_type: PrincipalType,
    pub principal_id: String,
    pub can_read: bool,
    pub can_write: bool,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetAclRequest {
    pub path: FsPath,
    pub entries: Vec<AclEntry>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AclResponse {
    pub path: FsPath,
    pub carrier_path: FsPath,
    #[cfg_attr(feature = "openapi", schema(value_type = uuid::Uuid))]
    pub carrier_id: CarrierId,
    /// True when `path` itself is the carrier.
    pub explicit: bool,
    pub entries: Vec<AclEntry>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadableIdsResponse {
    /// True only for admin/root callers without a `paths` restriction: no filter applies.
    pub all: bool,
    /// Readable carriers; with `paths`, only those on, above or below an allowed prefix.
    #[cfg_attr(feature = "openapi", schema(value_type = Vec<uuid::Uuid>))]
    pub ids: Vec<CarrierId>,
    /// The token's `paths` restriction. A carrier such as `/` also governs content outside
    /// it, so integrators filter by these prefixes as well as by `ids`.
    pub paths: Option<Vec<FsPath>>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetMetadataRequest {
    pub path: FsPath,
    pub metadata: serde_json::Value,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<i64>))]
    pub if_version: Option<Version>,
}

/// Sets whether a file is executable. The version, the ETag and the times stay.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetExecutableRequest {
    pub path: FsPath,
    pub executable: bool,
    /// The file the path must still hold; `version_conflict` otherwise.
    #[cfg_attr(feature = "openapi", schema(value_type = Option<uuid::Uuid>))]
    #[serde(default)]
    pub node_id: Option<NodeId>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditRequest {
    pub path: FsPath,
    pub old: String,
    pub new: String,
    #[serde(default)]
    pub replace_all: bool,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<i64>))]
    pub if_version: Option<Version>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoveRequest {
    pub from: FsPath,
    pub to: FsPath,
    /// A file moved onto a file is saved into it: the destination keeps its id, versions and
    /// ACL, and the moved file is deleted.
    #[serde(default)]
    pub overwrite: bool,
    /// With `overwrite`, replace the destination only while its ETag is this one.
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    #[serde(default)]
    pub target_if_match: Option<ETag>,
    /// For a file moved onto a file: whether the destination is executable afterwards. Without
    /// it the destination keeps its flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<bool>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveResponse {
    pub from: FsPath,
    pub to: FsPath,
    /// Nodes that moved: the folder's anchor if it has one, and every node under it.
    pub moved: u64,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteFolderRequest {
    pub path: FsPath,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteFolderResponse {
    /// Files deleted (anchors and links are not counted).
    pub deleted: u64,
}

/// One item of a `POST /v1/batch`: a put or a delete, answered as the single-file route
/// would answer it.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum BatchItem {
    Put(BatchPut),
    Delete(BatchDelete),
}

impl BatchItem {
    /// The requested path.
    pub fn path(&self) -> &FsPath {
        match self {
            Self::Put(put) => &put.path,
            Self::Delete(delete) => &delete.path,
        }
    }

    /// The item's idempotency key.
    pub fn key(&self) -> Option<uuid::Uuid> {
        match self {
            Self::Put(put) => put.key,
            Self::Delete(delete) => delete.key,
        }
    }
}

/// A `PUT` in a batch: its fields are the `PUT` headers, its content the part named `body`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchPut {
    pub path: FsPath,
    /// The name of the `application/octet-stream` part that holds the content.
    pub body: String,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    #[serde(default)]
    pub if_match: Option<ETag>,
    /// Only `*`: the file must not exist. Never with `if_match`.
    #[serde(default)]
    pub if_none_match: Option<String>,
    /// As the `Idempotency-Key` header.
    #[serde(default)]
    pub key: Option<uuid::Uuid>,
    #[serde(default)]
    pub media_type: Option<String>,
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
    #[serde(default)]
    pub external_key: Option<String>,
    /// As the `x-mindmount-executable` header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<bool>,
}

/// A `DELETE` in a batch.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchDelete {
    pub path: FsPath,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    #[serde(default)]
    pub if_match: Option<ETag>,
    /// As the `Idempotency-Key` header.
    #[serde(default)]
    pub key: Option<uuid::Uuid>,
}

/// The `items` part of a batch.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchItems {
    pub items: Vec<BatchItem>,
}

/// One item's answer: the status the single-file route would give, with its entry (a put)
/// or its error body. Unlike the rule above for responses, an empty `entry` or `error` is
/// left out rather than sent as `null`, as the batch's documented answer shows
/// (`{"status": 204}`).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchItemResult {
    pub status: u16,
    #[serde(default)]
    pub entry: Option<EntryMeta>,
    #[serde(default)]
    pub error: Option<ApiError>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchResponse {
    /// The tenant's inline limit, as read in the batch's transaction.
    pub inline_max_bytes: u64,
    /// One result per item, in request order.
    pub items: Vec<BatchItemResult>,
}

/// Exactly one of `paths` and `prefix`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadBatchRequest {
    pub paths: Option<Vec<FsPath>>,
    pub prefix: Option<FsPath>,
    /// Response budget; defaults to, and is capped by, the server's `read_batch_max_bytes`.
    pub max_bytes: Option<usize>,
    /// Prefix mode: continue after this path, the `next_cursor` of the previous response.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Inline content larger than this is left out; `0` returns metadata only.
    #[serde(default)]
    pub inline_max_bytes: Option<u64>,
    /// Prefix mode: also return links and readable anchors, not only files.
    #[serde(default)]
    pub include_links_and_anchors: bool,
}

/// What a `read-batch` request reads.
#[derive(Debug, Clone, Copy)]
pub enum ReadBatchTarget<'a> {
    Paths(&'a [FsPath]),
    Prefix(&'a FsPath),
}

/// A `read-batch` request that set both `paths` and `prefix`, or neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("set exactly one of paths or prefix")]
pub struct AmbiguousReadBatchTarget;

impl ReadBatchRequest {
    /// Reads these files, each answering for itself.
    pub fn paths(paths: Vec<FsPath>) -> Self {
        Self {
            paths: Some(paths),
            ..Self::without_target()
        }
    }

    /// Reads the subtree under `prefix`.
    pub fn prefix(prefix: FsPath) -> Self {
        Self {
            prefix: Some(prefix),
            ..Self::without_target()
        }
    }

    pub fn target(&self) -> Result<ReadBatchTarget<'_>, AmbiguousReadBatchTarget> {
        match (&self.paths, &self.prefix) {
            (Some(paths), None) => Ok(ReadBatchTarget::Paths(paths)),
            (None, Some(prefix)) => Ok(ReadBatchTarget::Prefix(prefix)),
            _ => Err(AmbiguousReadBatchTarget),
        }
    }

    fn without_target() -> Self {
        Self {
            paths: None,
            prefix: None,
            max_bytes: None,
            cursor: None,
            inline_max_bytes: None,
            include_links_and_anchors: false,
        }
    }
}

/// One file's `meta` and, for inline text, its `content`; or the `error` for that path alone.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadBatchItem {
    pub path: FsPath,
    pub meta: Option<EntryMeta>,
    pub content: Option<String>,
    pub error: Option<ErrorCode>,
}

/// The last line: `complete` is false when the byte budget or the entry cap cut the output.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadBatchSummary {
    pub complete: bool,
    /// Prefix mode, when `complete` is false: pass it as `cursor` to continue.
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// One NDJSON line of a `read-batch` response.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ReadBatchLine {
    Item(Box<ReadBatchItem>),
    Summary(ReadBatchSummary),
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LookupRequest {
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Vec<uuid::Uuid>>))]
    pub node_ids: Option<Vec<NodeId>>,
    pub external_keys: Option<Vec<String>>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LookupResponse {
    /// Entries at their physical paths.
    pub entries: Vec<EntryMeta>,
}

/// Why a search stopped before covering everything it was asked to.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TruncatedReason {
    Time,
    Bytes,
    Scopes,
    Limit,
}

crate::names::wire_names!(TruncatedReason, "truncation reason", {
    Time => "time", Bytes => "bytes", Scopes => "scopes", Limit => "limit"
});

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobRequest {
    pub path: FsPath,
    pub pattern: String,
    pub limit: Option<usize>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobResponse {
    pub paths: Vec<FsPath>,
    // `new` sets it to `truncated_reason.is_none()`; kept as a field for the wire. Read
    // `is_complete`.
    complete: bool,
    pub truncated_reason: Option<TruncatedReason>,
}

impl GlobResponse {
    pub fn new(paths: Vec<FsPath>, truncated_reason: Option<TruncatedReason>) -> Self {
        Self {
            paths,
            complete: truncated_reason.is_none(),
            truncated_reason,
        }
    }

    pub fn is_complete(&self) -> bool {
        self.truncated_reason.is_none()
    }
}

/// What `grep` reports for each matching file: its lines, its path, or its path and count.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrepOutput {
    Files,
    #[default]
    Lines,
    Count,
}

/// One entry of a `tree` walk, at the path it was reached by (virtual through a link).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeEntry {
    pub path: FsPath,
    pub kind: NodeKind,
    pub implicit: bool,
    /// 1 for the children of the walked folder.
    pub depth: u32,
    pub link_target: Option<FsPath>,
    pub size_bytes: Option<i64>,
}

/// A breadth-first walk, each folder's children in name order.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeResponse {
    pub entries: Vec<TreeEntry>,
    /// The folders whose listing was cut at `per_dir` children.
    pub more: Vec<FsPath>,
    // `new` sets it to `truncated_reason.is_none()`; kept as a field for the wire. Read
    // `is_complete`.
    complete: bool,
    pub truncated_reason: Option<TruncatedReason>,
}

impl TreeResponse {
    pub fn new(
        entries: Vec<TreeEntry>,
        more: Vec<FsPath>,
        truncated_reason: Option<TruncatedReason>,
    ) -> Self {
        Self {
            entries,
            more,
            complete: truncated_reason.is_none(),
            truncated_reason,
        }
    }

    pub fn is_complete(&self) -> bool {
        self.truncated_reason.is_none()
    }
}

/// Searches the files with searchable text (text content kept in Postgres) under `path`;
/// binary files and files in S3 are skipped and counted. Results come in search-scope order
/// (the root folder, then each followed link), and in path order within a scope.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrepRequest {
    pub path: FsPath,
    /// Rust `regex` syntax, or a literal string when `fixed` is set.
    pub pattern: String,
    #[serde(default)]
    pub fixed: bool,
    #[serde(default)]
    pub case_insensitive: bool,
    /// Matches the file name, or the path relative to `path` when it contains `/`.
    pub include_glob: Option<String>,
    #[serde(default)]
    pub output: GrepOutput,
    #[serde(default)]
    pub context_lines: u32,
    pub limit: Option<usize>,
}

/// One NDJSON line of a `grep` response. Results come in search-scope order (the root
/// folder, then each followed link), and in path order within a scope; the last line is
/// always `Summary`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GrepLine {
    /// A matching line, or a context line around one. A line longer than the server's
    /// line limit is cut and ends with `…`.
    Match {
        path: FsPath,
        line_number: u64,
        line: String,
        context: bool,
    },
    File {
        path: FsPath,
        count: Option<u64>,
    },
    Summary {
        complete: bool,
        truncated_reason: Option<TruncatedReason>,
        skipped_files: u64,
        files_scanned: u64,
    },
}

impl GrepLine {
    /// The last line; `complete` is derived from `truncated_reason`, so build it here.
    pub fn summary(
        truncated_reason: Option<TruncatedReason>,
        skipped_files: u64,
        files_scanned: u64,
    ) -> Self {
        Self::Summary {
            complete: truncated_reason.is_none(),
            truncated_reason,
            skipped_files,
            files_scanned,
        }
    }
}

/// One audit row of `GET /v1/changes`, at the physical path where the data lived. A side
/// the caller may not see (unreadable, or outside the token's `paths`) is `null`, with
/// `redacted` set.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangeEntry {
    #[cfg_attr(feature = "openapi", schema(value_type = i64))]
    pub id: ChangeId,
    #[cfg_attr(feature = "openapi", schema(value_type = uuid::Uuid))]
    pub operation_id: OperationId,
    #[cfg_attr(feature = "openapi", schema(value_type = uuid::Uuid))]
    pub node_id: NodeId,
    pub op: ChangeOp,
    pub path: Option<FsPath>,
    pub old_path: Option<FsPath>,
    pub redacted: bool,
    pub content_hash: Option<String>,
    pub size_bytes: Option<i64>,
    /// Who is accountable: the token's `sub`.
    pub principal: String,
    /// Who did it: the token's `act.sub`, else the principal.
    pub actor: String,
    pub context: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
}

/// Newest first. `next_cursor` is passed back as `cursor` for the next page. A page may be
/// empty while `next_cursor` is set (its rows were all hidden): keep paging while a cursor is
/// returned.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangesResponse {
    pub changes: Vec<ChangeEntry>,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<i64>))]
    pub next_cursor: Option<ChangeId>,
}

/// One version of a file in `GET /v1/versions`: its start change and the path the file had
/// then. The op, principal, actor and start time are those of the start change; `updated_at` is
/// its last merged save. A delete version has no content, size or hash.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionEntry {
    #[cfg_attr(feature = "openapi", schema(value_type = i64))]
    pub change_id: ChangeId,
    pub kind: VersionKind,
    pub op: ChangeOp,
    pub path: FsPath,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub principal: String,
    pub actor: String,
    pub size_bytes: Option<i64>,
    pub content_hash: Option<String>,
    pub has_content: bool,
}

/// One file's versions, newest first, following its renames. `next_cursor` is passed back as
/// `cursor` for the next page; `None` on the last one.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionsResponse {
    #[cfg_attr(feature = "openapi", schema(value_type = uuid::Uuid))]
    pub node_id: NodeId,
    pub versions: Vec<VersionEntry>,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<i64>))]
    pub next_cursor: Option<ChangeId>,
}

/// `POST /v1/restore`: writes what was at `path` at the moment `at` back as new versions; it
/// never rewrites history. A file goes to `to` (default `path`); a taken path is refused
/// unless `overwrite` is set. `if_match` guards the live file at the destination;
/// `if_unchanged_since` refuses when anything at the destination changed after that change.
/// The two conditions exclude each other.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreRequest {
    pub path: FsPath,
    /// A change id or an RFC 3339 time.
    #[cfg_attr(feature = "openapi", schema(value_type = String))]
    pub at: At,
    #[serde(default)]
    pub to: Option<FsPath>,
    #[serde(default)]
    pub overwrite: bool,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    #[serde(default)]
    pub if_match: Option<ETag>,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<i64>))]
    #[serde(default)]
    pub if_unchanged_since: Option<ChangeId>,
}

/// What a restore did: the paths it wrote new content to, the deleted or moved-out files it
/// brought back, and the files it deleted.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreResponse {
    pub written: Vec<FsPath>,
    pub returned: Vec<FsPath>,
    pub deleted: Vec<FsPath>,
}

/// `POST /v1/history/purge`: removes the past versions at or below `path` (and those of the
/// files now there), and its ended folder rows; `before`, a change id or an RFC 3339 time,
/// keeps what started at or after it. The present version of a file is never removed.
/// `dry_run` answers what would go and removes nothing.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PurgeRequest {
    pub path: FsPath,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    #[serde(default)]
    pub before: Option<At>,
    #[serde(default)]
    pub dry_run: bool,
}

/// What a purge removed, or with `dry_run` would remove: the versions and the content they
/// held (inline bytes, plus each S3 version's size).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeResponse {
    pub versions: u64,
    pub bytes: u64,
}

/// An entry as it was at a moment (`stat` and `list` with `at`): a file through the version
/// that answers for that moment (its start change, op, principal, actor, size and hash), or a
/// folder, whose version fields are `null`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PastEntry {
    pub path: FsPath,
    pub kind: NodeKind,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<uuid::Uuid>))]
    pub node_id: Option<NodeId>,
    /// The change that started the version.
    #[cfg_attr(feature = "openapi", schema(value_type = Option<i64>))]
    pub change_id: Option<ChangeId>,
    pub version_kind: Option<VersionKind>,
    /// The version's last merged save.
    pub updated_at: Option<DateTime<Utc>>,
    pub principal: Option<String>,
    pub actor: Option<String>,
    pub op: Option<ChangeOp>,
    pub size_bytes: Option<i64>,
    /// The Dropbox content hash (`content_hash::ContentHash`), lowercase hex.
    pub content_hash: Option<String>,
}

impl PastEntry {
    pub fn folder(path: FsPath) -> Self {
        Self {
            path,
            kind: NodeKind::Dir,
            node_id: None,
            change_id: None,
            version_kind: None,
            updated_at: None,
            principal: None,
            actor: None,
            op: None,
            size_bytes: None,
            content_hash: None,
        }
    }
}

/// One page of a point-in-time view: the files and folders directly in a folder at a moment,
/// by name. `next_cursor` is passed back as `cursor`; a page may be short while it is set
/// (the server stopped scanning), and only `None` means the view is done.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PastListResponse {
    pub entries: Vec<PastEntry>,
    pub next_cursor: Option<String>,
}

#[cfg(test)]
mod tests {

    /// The parse error of `body` (a minimal valid body of `T`) plus a misspelled field.
    fn misspelled_field_error<T: serde::de::DeserializeOwned>(
        mut body: serde_json::Value,
    ) -> String {
        body["ifVersion"] = json!(3);
        match serde_json::from_value::<T>(body) {
            Ok(_) => "parsed".to_owned(),
            Err(error) => error.to_string(),
        }
    }

    /// A misspelled optional field (here the concurrency guard) must not be dropped silently.
    #[test]
    fn request_bodies_reject_unknown_fields() {
        let errors = [
            (
                "PutAnchorRequest",
                misspelled_field_error::<PutAnchorRequest>(json!({"path": "/a"})),
            ),
            (
                "CreateLinkRequest",
                misspelled_field_error::<CreateLinkRequest>(json!({"path": "/a", "target": "/b"})),
            ),
            (
                "SetAclRequest",
                misspelled_field_error::<SetAclRequest>(json!({"path": "/a", "entries": []})),
            ),
            (
                "SetMetadataRequest",
                misspelled_field_error::<SetMetadataRequest>(json!({"path": "/a", "metadata": {}})),
            ),
            (
                "EditRequest",
                misspelled_field_error::<EditRequest>(
                    json!({"path": "/a", "old": "x", "new": "y"}),
                ),
            ),
            (
                "MoveRequest",
                misspelled_field_error::<MoveRequest>(json!({"from": "/a", "to": "/b"})),
            ),
            (
                "DeleteFolderRequest",
                misspelled_field_error::<DeleteFolderRequest>(json!({"path": "/a"})),
            ),
            (
                "BatchItem put",
                misspelled_field_error::<BatchItem>(
                    json!({"op": "put", "path": "/a", "body": "a"}),
                ),
            ),
            (
                "BatchItem delete",
                misspelled_field_error::<BatchItem>(json!({"op": "delete", "path": "/a"})),
            ),
            (
                "BatchItems",
                misspelled_field_error::<BatchItems>(json!({"items": []})),
            ),
            (
                "ReadBatchRequest",
                misspelled_field_error::<ReadBatchRequest>(json!({})),
            ),
            (
                "LookupRequest",
                misspelled_field_error::<LookupRequest>(json!({})),
            ),
            (
                "GlobRequest",
                misspelled_field_error::<GlobRequest>(json!({"path": "/a", "pattern": "*"})),
            ),
            (
                "GrepRequest",
                misspelled_field_error::<GrepRequest>(json!({"path": "/a", "pattern": "x"})),
            ),
        ];
        for (name, error) in errors {
            assert!(
                error.contains("unknown field `ifVersion`"),
                "{name}: {error}"
            );
        }
    }
    use serde_json::json;

    use super::*;

    fn path(text: &str) -> FsPath {
        FsPath::parse(text).unwrap()
    }

    #[test]
    fn complete_glob_response_keeps_its_wire_shape() {
        let response = GlobResponse::new(vec![path("/a")], None);
        assert!(response.is_complete());
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            json!({"paths": ["/a"], "complete": true, "truncated_reason": null})
        );
    }

    #[test]
    fn truncated_glob_response_keeps_its_wire_shape() {
        let response = GlobResponse::new(vec![], Some(TruncatedReason::Limit));
        assert!(!response.is_complete());
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            json!({"paths": [], "complete": false, "truncated_reason": "limit"})
        );
    }

    #[test]
    fn tree_response_keeps_its_wire_shape() {
        let response = TreeResponse::new(vec![], vec![path("/a")], Some(TruncatedReason::Time));
        assert!(!response.is_complete());
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            json!({
                "entries": [],
                "more": ["/a"],
                "complete": false,
                "truncated_reason": "time"
            })
        );
    }

    #[test]
    fn grep_summary_line_keeps_its_wire_shape() {
        let line = GrepLine::summary(None, 2, 7);
        assert_eq!(
            serde_json::to_value(&line).unwrap(),
            json!({
                "type": "summary",
                "complete": true,
                "truncated_reason": null,
                "skipped_files": 2,
                "files_scanned": 7
            })
        );
    }

    #[test]
    fn a_request_names_exactly_one_target() {
        let by_paths = ReadBatchRequest::paths(vec![path("/a")]);
        assert!(matches!(by_paths.target(), Ok(ReadBatchTarget::Paths(_))));
        let by_prefix = ReadBatchRequest::prefix(path("/a"));
        assert!(matches!(by_prefix.target(), Ok(ReadBatchTarget::Prefix(_))));

        let both = ReadBatchRequest {
            prefix: Some(path("/a")),
            ..ReadBatchRequest::paths(vec![path("/a")])
        };
        assert!(both.target().is_err());
        let neither = ReadBatchRequest {
            prefix: None,
            ..ReadBatchRequest::prefix(path("/a"))
        };
        assert!(neither.target().is_err());
    }
}
