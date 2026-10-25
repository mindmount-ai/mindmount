use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ErrorCode;
use crate::path::FsPath;
use crate::types::{ChangeOp, EntryMeta, NodeKind};

/// Stored per-tenant overrides; `None` means "use the server default". A `PUT` replaces
/// every setting, so an unknown (misspelled) field is rejected rather than silently
/// resetting the one it meant.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantSettings {
    pub inline_text_max_bytes: Option<usize>,
    pub snapshot_retention_days: Option<u32>,
    pub snapshot_keep_last: Option<u32>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PutAnchorRequest {
    pub path: FsPath,
    /// `Some(true|false)` sets the subtree policy; `None` inherits.
    pub snapshots: Option<bool>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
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

impl PrincipalType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Group => "group",
            Self::Tenant => "tenant",
        }
    }

    pub fn from_stored(raw: &str) -> Option<Self> {
        match raw {
            "user" => Some(Self::User),
            "group" => Some(Self::Group),
            "tenant" => Some(Self::Tenant),
            _ => None,
        }
    }
}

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
pub struct SetAclRequest {
    pub path: FsPath,
    pub entries: Vec<AclEntry>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AclResponse {
    pub path: FsPath,
    pub carrier_path: FsPath,
    pub carrier_id: Uuid,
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
    pub ids: Vec<Uuid>,
    /// The token's `paths` restriction. A carrier such as `/` also governs content outside
    /// it, so integrators filter by these prefixes as well as by `ids`.
    pub paths: Option<Vec<FsPath>>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetMetadataRequest {
    pub path: FsPath,
    pub metadata: serde_json::Value,
    pub if_version: Option<i64>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditRequest {
    pub path: FsPath,
    pub old: String,
    pub new: String,
    #[serde(default)]
    pub replace_all: bool,
    pub if_version: Option<i64>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveRequest {
    pub from: FsPath,
    pub to: FsPath,
    #[serde(default)]
    pub overwrite: bool,
    /// With `overwrite`, replace the destination only while its ETag is this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_if_match: Option<String>,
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
pub struct DeleteFolderRequest {
    pub path: FsPath,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteFolderResponse {
    /// Files deleted (anchors and links are not counted).
    pub deleted: u64,
}

/// One file of a `write-batch`: inline UTF-8 text, written like a `PUT`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteBatchItem {
    pub path: FsPath,
    pub content: String,
    pub media_type: Option<String>,
    pub external_key: Option<String>,
    pub metadata: Option<serde_json::Value>,
    pub if_version: Option<i64>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteBatchRequest {
    pub items: Vec<WriteBatchItem>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteBatchResponse {
    /// One entry per item, in request order, shown at the requested path.
    pub items: Vec<EntryMeta>,
}

/// Exactly one of `paths` and `prefix`.
// Build one with `paths` or `prefix`, read it with `target`. The two stay separate fields so
// the wire shape and its schema do not change.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadBatchRequest {
    pub paths: Option<Vec<FsPath>>,
    pub prefix: Option<FsPath>,
    /// Response budget; defaults to, and is capped by, the server's `read_batch_max_bytes`.
    pub max_bytes: Option<usize>,
    /// Prefix mode: continue after this path, the `next_cursor` of the previous response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Inline content larger than this is left out; `0` returns metadata only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmbiguousReadBatchTarget;

impl std::fmt::Display for AmbiguousReadBatchTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("set exactly one of paths or prefix")
    }
}

impl std::error::Error for AmbiguousReadBatchTarget {}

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
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
pub struct LookupRequest {
    pub node_ids: Option<Vec<Uuid>>,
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

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobRequest {
    pub path: FsPath,
    pub pattern: String,
    pub limit: Option<usize>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "GlobResponseWire")]
pub struct GlobResponse {
    pub paths: Vec<FsPath>,
    // Always `truncated_reason.is_none()`; kept as a field for the wire. Read `is_complete`.
    complete: bool,
    pub truncated_reason: Option<TruncatedReason>,
}

/// What a `GlobResponse` reads from the wire: `complete` is ignored and recomputed.
#[derive(Deserialize)]
struct GlobResponseWire {
    paths: Vec<FsPath>,
    truncated_reason: Option<TruncatedReason>,
}

impl From<GlobResponseWire> for GlobResponse {
    fn from(wire: GlobResponseWire) -> Self {
        Self::new(wire.paths, wire.truncated_reason)
    }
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
#[serde(from = "TreeResponseWire")]
pub struct TreeResponse {
    pub entries: Vec<TreeEntry>,
    /// The folders whose listing was cut at `per_dir` children.
    pub more: Vec<FsPath>,
    // Always `truncated_reason.is_none()`; kept as a field for the wire. Read `is_complete`.
    complete: bool,
    pub truncated_reason: Option<TruncatedReason>,
}

/// What a `TreeResponse` reads from the wire: `complete` is ignored and recomputed.
#[derive(Deserialize)]
struct TreeResponseWire {
    entries: Vec<TreeEntry>,
    more: Vec<FsPath>,
    truncated_reason: Option<TruncatedReason>,
}

impl From<TreeResponseWire> for TreeResponse {
    fn from(wire: TreeResponseWire) -> Self {
        Self::new(wire.entries, wire.more, wire.truncated_reason)
    }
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

/// Searches the inline files under `path`. Results come in search-scope order (the root
/// folder, then each followed link), and in path order within a scope.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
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
#[serde(tag = "type", rename_all = "snake_case", from = "GrepLineWire")]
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
        skipped_blob_files: u64,
        files_scanned: u64,
    },
}

/// What a `GrepLine` reads from the wire: a summary's `complete` is ignored and recomputed.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum GrepLineWire {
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
        truncated_reason: Option<TruncatedReason>,
        skipped_blob_files: u64,
        files_scanned: u64,
    },
}

impl From<GrepLineWire> for GrepLine {
    fn from(wire: GrepLineWire) -> Self {
        match wire {
            GrepLineWire::Match {
                path,
                line_number,
                line,
                context,
            } => Self::Match {
                path,
                line_number,
                line,
                context,
            },
            GrepLineWire::File { path, count } => Self::File { path, count },
            GrepLineWire::Summary {
                truncated_reason,
                skipped_blob_files,
                files_scanned,
            } => Self::summary(truncated_reason, skipped_blob_files, files_scanned),
        }
    }
}

impl GrepLine {
    /// The last line; `complete` is derived from `truncated_reason`, so build it here.
    pub fn summary(
        truncated_reason: Option<TruncatedReason>,
        skipped_blob_files: u64,
        files_scanned: u64,
    ) -> Self {
        Self::Summary {
            complete: truncated_reason.is_none(),
            truncated_reason,
            skipped_blob_files,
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
    pub id: i64,
    pub operation_id: Uuid,
    pub node_id: Uuid,
    pub op: ChangeOp,
    pub path: Option<FsPath>,
    pub old_path: Option<FsPath>,
    pub redacted: bool,
    pub content_sha256: Option<String>,
    pub size_bytes: Option<i64>,
    pub actor: String,
    pub context: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
    pub has_snapshot: bool,
}

/// Newest first. `next_cursor` is passed back as `cursor` for the next page. A page may be
/// empty while `next_cursor` is set (its rows were all hidden): keep paging while a cursor is
/// returned.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangesResponse {
    pub changes: Vec<ChangeEntry>,
    pub next_cursor: Option<i64>,
}

/// One snapshot of a file, from `GET /v1/versions`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionEntry {
    pub change_id: i64,
    pub op: ChangeOp,
    pub created_at: DateTime<Utc>,
    pub actor: String,
    pub size_bytes: i64,
    pub content_sha256: String,
}

/// A file's snapshots, newest first. Read one with `GET /v1/files/{path}?at_change={change_id}`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionsResponse {
    pub node_id: Uuid,
    pub versions: Vec<VersionEntry>,
}

/// `POST /v1/restore`: writes snapshot `change_id` to `path`, which defaults to the file's
/// current path and is required once the file is deleted. With `if_version`, the destination
/// must exist at exactly that version.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreRequest {
    pub change_id: i64,
    pub path: Option<FsPath>,
    pub if_version: Option<i64>,
}

#[cfg(test)]
mod tests {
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
                "skipped_blob_files": 2,
                "files_scanned": 7
            })
        );
    }

    #[test]
    fn completeness_follows_the_reason_whatever_the_wire_said() {
        let wire = json!({"paths": [], "complete": true, "truncated_reason": "bytes"});
        let response: GlobResponse = serde_json::from_value(wire).unwrap();
        assert!(!response.is_complete());
        assert_eq!(serde_json::to_value(&response).unwrap()["complete"], false);
    }

    #[test]
    fn a_tree_response_recomputes_complete_when_read() {
        let wire = json!({
            "entries": [], "more": [], "complete": true, "truncated_reason": "time"
        });
        let response: TreeResponse = serde_json::from_value(wire).unwrap();
        assert!(!response.is_complete());
        assert_eq!(serde_json::to_value(&response).unwrap()["complete"], false);
    }

    #[test]
    fn a_grep_summary_recomputes_complete_when_read() {
        let wire = json!({
            "type": "summary", "complete": true, "truncated_reason": "limit",
            "skipped_blob_files": 0, "files_scanned": 1
        });
        let line: GrepLine = serde_json::from_value(wire).unwrap();
        assert_eq!(serde_json::to_value(&line).unwrap()["complete"], false);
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
