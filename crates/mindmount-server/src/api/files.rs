use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::stream;
use futures::{Stream, TryStreamExt};
use mindmount_proto::ids::{ChangeId, ETag, NodeId, Version};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::Manifest as WireManifest;
use mindmount_proto::wire::{
    At, COPY_SOURCE_HEADER, COPY_SOURCE_IF_MATCH_HEADER, EXTERNAL_KEY_HEADER, METADATA_HEADER,
};
use serde::Deserialize;
use sqlx::{PgConnection, Postgres, Transaction};

use super::extract::{ApiQuery, FsPathParam, IdempotencyKey, Mutation, ReadScope, Tenant};
use super::headers::{
    byte_range, check_read_if_match, client_holds, content_hash, content_length, executable,
    json_object_header, media_type_for, names_another_tag, precondition,
};
use super::idempotency::{or_replay, success_status};
use super::responses::{manifest_response, not_modified_response, written_answer_response};
use crate::app::AppState;
use crate::auth::Caller;
use crate::blobs::ByteRange;
use crate::chunks::manifest::{Manifest, load_node_manifest, load_version_manifest, wire_manifest};
use crate::chunks::read::stream_range;
use crate::config::Limits;
use crate::delta::BaseStored;
use crate::error::{AppError, AppResult};
use crate::header_text::text_header;
use crate::ingest::{ExpectedContent, IngestLimits, Ingested, Stored, ingest, interrupted};
use crate::openapi::error_responses::{
    BadRequest, Conflict, Forbidden, NotFound, PayloadTooLarge, PreconditionFailed, Unavailable,
    UnprocessableContent,
};
use crate::openapi::params::{FilePath, IdempotencyHeader};
use crate::store::access::{Access, Need};
use crate::store::at::{self as past, VersionRow};
use crate::store::copy::{CopyRequest, commit_copy};
use crate::store::external_key::validate_external_key;
use crate::store::files::{delete_file, read_base};
use crate::store::idempotency::KeyedOperation;
use crate::store::ids::TenantId;
use crate::store::media::guess_media_type;
use crate::store::node::{NodeRow, moved_in_tags};
use crate::store::operation::Operation;
use crate::store::preconditions::Precondition;
use crate::store::resolver::{FollowFinal, Resolved, resolve};
use crate::store::settings;
use crate::store::versions;
use crate::store::write::{
    BufferedCommit, WriteContent, WriteKind, WriteOutcome, WriteRequest, commit_buffered_write,
    commit_write,
};
use crate::tenancy::EffectiveSettings;

const DEFAULT_MEDIA_TYPE: &str = "application/octet-stream";

/// Opens a read-only snapshot, resolves `path` in it (following a final link) and starts the
/// caller's access checks, which each caller then runs for its own need.
pub(super) async fn resolve_in_read_tx<'t>(
    state: &AppState,
    tenant: TenantId,
    caller: &'t Caller,
    path: &FsPath,
) -> AppResult<(Transaction<'static, Postgres>, Resolved, Access<'t>)> {
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(
        &mut tx,
        tenant,
        path,
        FollowFinal::Yes,
        state.config.limits.links.max_link_hops,
    )
    .await?;
    Ok((tx, resolved, Access::new(tenant, caller)))
}

/// Fails fast on access and structure problems before any bytes are uploaded, and returns the
/// tenant's settings as of now. The write transaction re-checks everything under locks.
async fn preflight_write(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    path: &FsPath,
) -> AppResult<EffectiveSettings> {
    let (mut tx, resolved, mut access) = resolve_in_read_tx(state, tenant, caller, path).await?;
    access.check_single_file_write(&mut tx, &resolved).await?;
    let settings =
        settings::effective(&mut tx, tenant, &state.config.limits.tenant_defaults).await?;
    tx.rollback().await?;
    Ok(settings)
}

/// `too_large` when a declared size is over the file size cap.
fn reject_oversize(declared_size: Option<u64>, max_file_bytes: u64) -> AppResult<()> {
    if declared_size.is_some_and(|size| size > max_file_bytes) {
        return Err(AppError::too_large(format!(
            "file exceeds {max_file_bytes} bytes"
        )));
    }
    Ok(())
}

/// A write's fields other than its content.
pub(super) struct WriteFields {
    kind: WriteKind,
    precondition: Precondition,
    media_type: Option<String>,
    metadata: Option<serde_json::Value>,
    executable: Option<bool>,
    external_key: Option<String>,
    expected: ExpectedContent,
    /// The answer carries the written file's manifest (`?manifest`).
    with_manifest: bool,
}

impl WriteFields {
    /// A `PUT`'s fields, from its headers.
    fn for_put(headers: &HeaderMap, path: &FsPath, limits: &Limits) -> AppResult<Self> {
        let precondition = precondition(headers)?;
        let metadata = json_object_header(
            headers,
            METADATA_HEADER,
            limits.metadata.metadata_header_max_bytes,
        )?;
        let external_key = text_header(headers, EXTERNAL_KEY_HEADER)?;
        if let Some(key) = &external_key {
            validate_external_key(key)?;
        }
        let expected = ExpectedContent {
            hash: content_hash(headers)?,
        };
        Ok(Self {
            kind: WriteKind::Replace,
            precondition,
            media_type: media_type_for(headers, path),
            metadata,
            executable: executable(headers)?,
            external_key,
            expected,
            with_manifest: false,
        })
    }

    /// These fields, answering with the written file's manifest when `with_manifest`.
    pub(super) fn answering_manifest(self, with_manifest: bool) -> Self {
        Self {
            with_manifest,
            ..self
        }
    }

    /// The copy of `source` to `destination` with these fields. The content hash, if sent, is
    /// the source's.
    fn into_copy<'a>(
        self,
        source: &'a FsPath,
        source_if_match: Option<ETag>,
        destination: &'a FsPath,
    ) -> AppResult<CopyRequest<'a>> {
        Ok(CopyRequest {
            source,
            source_if_match,
            expected_hash: self.expected.hash,
            destination,
            media_type: self.media_type,
            metadata: self.metadata,
            executable: self.executable,
            external_key: self.external_key,
            precondition: self.precondition,
            with_manifest: self.with_manifest,
        })
    }

    /// The write of `content` at `path` with these fields.
    fn into_request<'a>(self, path: &'a FsPath, content: &'a Ingested) -> WriteRequest<'a> {
        WriteRequest {
            path,
            content: WriteContent::Ingested(content),
            media_type: self.media_type,
            metadata: self.metadata,
            executable: self.executable,
            external_key: self.external_key,
            precondition: self.precondition,
            kind: self.kind,
            reinsert_node: None,
            with_manifest: self.with_manifest,
        }
    }

    /// The fields of a write not committed, to write its content again. The content hash
    /// was checked when the content was first read, so not again.
    fn from_request(write: WriteRequest<'_>) -> Self {
        Self {
            kind: write.kind,
            precondition: write.precondition,
            media_type: write.media_type,
            metadata: write.metadata,
            executable: write.executable,
            external_key: write.external_key,
            expected: ExpectedContent::default(),
            with_manifest: write.with_manifest,
        }
    }

    /// A delta write keeps everything but the content of the version `If-Match` names. Its
    /// expected content was checked while the result was built.
    pub(super) fn for_patch(node_id: NodeId, version: Version) -> Self {
        Self {
            kind: WriteKind::Patch,
            precondition: Precondition::IfMatch { node_id, version },
            media_type: None,
            metadata: None,
            executable: None,
            external_key: None,
            expected: ExpectedContent::default(),
            with_manifest: false,
        }
    }
}

/// Stores `content` as the file's new content, commits the write and answers with the entry.
/// An upload whose write does not commit is queued for deletion by its guard.
async fn ingest_and_commit<S>(
    state: &AppState,
    op: &Operation,
    path: &FsPath,
    content: S,
    fields: WriteFields,
    inline_max: usize,
) -> AppResult<Response>
where
    S: Stream<Item = AppResult<Bytes>> + Unpin,
{
    let ingested = ingest(
        content,
        &state.db,
        &state.blobs,
        op.tenant,
        &ingest_limits(state, inline_max),
        fields.expected,
        &state.upload_slots,
    )
    .await?;
    commit_ingested(state, op, path, ingested, fields).await
}

/// Commits `ingested` as the file's new content and answers with the entry: the tail a `PUT`
/// and a delta write share. An upload whose write does not commit is queued for deletion by
/// its guard.
pub(super) async fn commit_ingested(
    state: &AppState,
    op: &Operation,
    path: &FsPath,
    mut ingested: Ingested,
    fields: WriteFields,
) -> AppResult<Response> {
    let outcome = commit_write(state, op, &fields.into_request(path, &ingested)).await?;
    ingested.adopted();
    Ok(written_response(path, outcome))
}

/// A `PUT` whose declared length is within the inline-limit ceiling (`max_inline_setting`)
/// resolves its path once: its body is read into memory, and the write transaction runs the
/// checks a preflight would and reads the tenant's inline limit, under the locks. A body over
/// that limit is uploaded from memory once the transaction has ended, then committed again:
/// no object storage call runs while the path locks are held.
async fn put_buffered<S>(
    state: &AppState,
    op: &Operation,
    path: &FsPath,
    content: S,
    fields: WriteFields,
) -> AppResult<Response>
where
    S: Stream<Item = AppResult<Bytes>> + Unpin,
{
    let ceiling = state.config.limits.tenant_defaults.max_inline_setting;
    let mut buffered = ingest(
        content,
        &state.db,
        &state.blobs,
        op.tenant,
        &ingest_limits(state, ceiling),
        fields.expected,
        &state.upload_slots,
    )
    .await?;
    let write = fields.into_request(path, &buffered);
    let inline_max_bytes = match commit_buffered_write(state, op, &write).await? {
        BufferedCommit::Written(outcome) => {
            buffered.adopted();
            return Ok(written_response(path, *outcome));
        }
        BufferedCommit::OverInlineLimit { inline_max_bytes } => inline_max_bytes,
    };
    let fields = WriteFields::from_request(write);
    let bytes = match buffered.stored {
        Stored::Text(text) => Bytes::from(text),
        Stored::Bytes(bytes) => bytes,
        Stored::Chunks(_) => {
            return Err(AppError::internal(
                "content in object storage was reported over the inline limit",
            ));
        }
    };
    let content = stream::iter([Ok(bytes)]);
    ingest_and_commit(state, op, path, content, fields, inline_max_bytes).await
}

/// The answer to a committed write.
pub(super) fn written_response(path: &FsPath, outcome: WriteOutcome) -> Response {
    written_answer_response(
        success_status(outcome.keyed_outcome()),
        &outcome.answer(path),
    )
}

/// The query of a write: `?manifest` asks for the written file's manifest in the answer.
#[derive(Deserialize, Default)]
pub struct WriteQuery {
    pub manifest: Option<String>,
}

/// Whether a `?manifest` flag is set: present with no value or `true`. `false` unsets it;
/// anything else is `invalid_request`.
pub(super) fn manifest_flag(raw: Option<&str>) -> AppResult<bool> {
    match raw {
        None | Some("false") => Ok(false),
        Some("" | "true") => Ok(true),
        Some(_) => Err(AppError::invalid_request(
            "manifest takes no value, or true or false",
        )),
    }
}

/// The copy's source (`x-mindmount-copy-source`): a path percent-encoded as in a file URL,
/// with its leading `/`, decoded once per segment as the URL path is.
fn copy_source(headers: &HeaderMap) -> AppResult<Option<FsPath>> {
    let Some(raw) = text_header(headers, COPY_SOURCE_HEADER)? else {
        return Ok(None);
    };
    let tail = raw.trim().strip_prefix('/').ok_or_else(|| {
        AppError::invalid_request(format!("{COPY_SOURCE_HEADER} must start with /"))
    })?;
    FsPath::from_url_tail(tail)
        .map(Some)
        .map_err(AppError::invalid_path)
}

/// The source's tag (`x-mindmount-copy-source-if-match`): one current-version tag, as a
/// write's `If-Match` is.
fn copy_source_if_match(headers: &HeaderMap) -> AppResult<Option<ETag>> {
    let Some(raw) = text_header(headers, COPY_SOURCE_IF_MATCH_HEADER)? else {
        return Ok(None);
    };
    let (node_id, version) = ETag::from(raw.trim()).current_version().ok_or_else(|| {
        AppError::invalid_request(format!("malformed {COPY_SOURCE_IF_MATCH_HEADER}"))
    })?;
    Ok(Some(ETag::current(node_id, version)))
}

/// A copy takes no body: a declared length or any byte of one is `invalid_request`.
async fn reject_copy_body(headers: &HeaderMap, body: Body) -> AppResult<()> {
    let refused = || AppError::invalid_request("a copy takes no body");
    if content_length(headers).is_some_and(|length| length > 0) {
        return Err(refused());
    }
    axum::body::to_bytes(body, 0).await.map_err(|_| refused())?;
    Ok(())
}

/// Copies `source` to `destination` by reference (`commit_copy`) and answers as a `PUT` does.
async fn copy_file(
    state: &AppState,
    op: &Operation,
    destination: &FsPath,
    source: &FsPath,
    headers: &HeaderMap,
    fields: WriteFields,
) -> AppResult<Response> {
    let copy = fields.into_copy(source, copy_source_if_match(headers)?, destination)?;
    let written = commit_copy(state, op, &copy)
        .await
        .map(|outcome| written_response(destination, outcome));
    or_replay(state, op, copy.keyed_operation(), written).await
}

#[utoipa::path(
    put, path = "/v1/files/{path}",
    params(FilePath, ("x-mindmount-metadata" = Option<String>, Header, description = "JSON object stored as the file's metadata"), ("x-mindmount-external-key" = Option<String>, Header, description = "Integrator key, unique per tenant"), ("x-mindmount-executable" = Option<bool>, Header, description = "Whether the file is executable; without it a replaced file keeps its flag"), IdempotencyHeader, ("if-none-match" = Option<String>, Header, description = "Only `*`: create only; never with `If-Match`"), ("x-mindmount-content-hash" = Option<String>, Header, description = "The content hash the file must have (lowercase hex); `422 content_mismatch` otherwise"), ("manifest" = Option<bool>, Query, description = "Answer the written file's manifest too (`WrittenWithManifest`): the entry's fields plus `manifest`"), ("x-mindmount-copy-source" = Option<String>, Header, description = "Copy the file at this path (percent-encoded, with its leading `/`) by reference, with no body; `404` when it is missing or not readable"), ("x-mindmount-copy-source-if-match" = Option<String>, Header, description = "With `x-mindmount-copy-source`: the source's ETag; `412` once the source changed")),
    request_body(content = Vec<u8>, description = "File content; empty for a copy", content_type = "application/octet-stream"),
    responses((status = 200, description = "Replaced: the entry, with `?manifest` a `WrittenWithManifest`", body = crate::openapi::bodies::WrittenBody), (status = 201, description = "Created: the entry, with `?manifest` a `WrittenWithManifest`", body = crate::openapi::bodies::WrittenBody), BadRequest, NotFound, Conflict, PreconditionFailed, PayloadTooLarge, UnprocessableContent, Unavailable),
    tag = "files"
)]
pub async fn put_file(
    State(state): State<AppState>,
    Mutation(op): Mutation,
    FsPathParam(path): FsPathParam,
    IdempotencyKey(key): IdempotencyKey,
    ApiQuery(query): ApiQuery<WriteQuery>,
    headers: HeaderMap,
    body: Body,
) -> AppResult<Response> {
    if path.is_root() {
        return Err(AppError::is_a_directory(&path));
    }
    let limits = &state.config.limits;
    reject_oversize(content_length(&headers), limits.upload.max_file_bytes)?;
    let with_manifest = manifest_flag(query.manifest.as_deref())?;
    let fields = WriteFields::for_put(&headers, &path, limits)?.answering_manifest(with_manifest);
    let op = op.with_idempotency_key(key);
    if let Some(source) = copy_source(&headers)? {
        reject_copy_body(&headers, body).await?;
        return copy_file(&state, &op, &path, &source, &headers, fields).await;
    }
    if headers.contains_key(COPY_SOURCE_IF_MATCH_HEADER) {
        return Err(AppError::invalid_request(format!(
            "{COPY_SOURCE_IF_MATCH_HEADER} needs {COPY_SOURCE_HEADER}"
        )));
    }
    let fits_in_memory = content_length(&headers)
        .is_some_and(|length| length <= limits.tenant_defaults.max_inline_setting as u64);
    let written = async {
        let content = Box::pin(body.into_data_stream().map_err(interrupted));
        if fits_in_memory {
            return put_buffered(&state, &op, &path, content, fields).await;
        }
        let settings = preflight_write(&state, op.tenant, &op.caller, &path).await?;
        ingest_and_commit(
            &state,
            &op,
            &path,
            content,
            fields,
            settings.inline_max_bytes,
        )
        .await
    }
    .await;
    or_replay(&state, &op, KeyedOperation::Put(&path), written).await
}

fn ingest_limits(state: &AppState, inline_max: usize) -> IngestLimits {
    IngestLimits::new(&state.config, inline_max)
}

/// The query of a file read: the moment to read it at, and `?manifest` for the file's
/// manifest instead of its bytes.
#[derive(Deserialize, Default)]
pub struct ReadQuery {
    pub at: Option<At>,
    pub manifest: Option<String>,
}

/// What a read answers with, once its conditions pass.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Want {
    /// The bytes (`GET`).
    Body,
    /// The headers only (`HEAD`).
    Headers,
    /// The manifest, as JSON (`GET ?manifest`).
    Manifest,
}

/// How a read is asked for, apart from what it reads.
struct ReadOptions<'a> {
    headers: &'a HeaderMap,
    want: Want,
    at: Option<At>,
}

enum Payload {
    Headers,
    Inline(Bytes),
    /// Streamed from the chunks of the tenant's file.
    Chunks {
        tenant: TenantId,
        manifest: Manifest,
    },
}

enum FileRead {
    Content(Box<FileContent>),
    /// The manifest of the version read, with that version's tag.
    Manifest {
        manifest: WireManifest,
        etag: ETag,
    },
    /// The client already holds the representation with this ETag.
    NotModified {
        etag: ETag,
    },
}

struct FileContent {
    media_type: Option<String>,
    payload: Payload,
    /// Bytes in the representation served: the inline content's own length, or the manifest's
    /// size for chunks. Headers and ranges use this, never a separately read value.
    size: u64,
    range: Option<ByteRange>,
    /// The file's `ETag::current`, or a version's `ETag::version`.
    etag: ETag,
}

/// Where the bytes of a read are stored, loaded only when the body is served: its inline
/// content or its manifest, each with a primary-key read.
enum StoredBody {
    /// The live file's content.
    Node(NodeId),
    /// A version's own content, by its start change.
    Version(ChangeId),
}

/// What a read serves, known before any content loads, so a conditional request loads none.
struct ContentSource {
    etag: ETag,
    recorded_size: u64,
    body: StoredBody,
}

impl ContentSource {
    /// The live file's bytes by the read rule: `content_bytes` if set, else its chunks if
    /// `chunk_ids` is set, else `content_text` (`read_base`). A file never has both
    /// `content_bytes` and chunks. `content_text` is the searchable text, served as the
    /// content only when the other two are `NULL`.
    fn from_node(node: &NodeRow) -> Self {
        Self {
            etag: ETag::current(node.id, node.version),
            recorded_size: node.size(),
            body: StoredBody::Node(node.id),
        }
    }
}

impl ContentSource {
    /// A version's own content: its inline bytes or its manifest, tagged so that a merge into
    /// the version (new content, new hash) changes the tag.
    fn from_version(version: &VersionRow) -> Self {
        let sha_hex = version
            .content_hash
            .map(|sha| sha.to_hex())
            .unwrap_or_default();
        Self {
            etag: ETag::version(version.node_id, version.change_id, &sha_hex),
            recorded_size: version
                .size_bytes
                .and_then(|size| u64::try_from(size).ok())
                .unwrap_or(0),
            body: StoredBody::Version(version.change_id),
        }
    }
}

/// Runs in one read-only snapshot (`tenant_read_tx`), so the version, size and content all
/// describe the same write even while another request overwrites the file. With `at`, reads
/// the file that was at the path then (spec 8), which needs `fs:versions`.
async fn read_file(
    state: &AppState,
    tenant: &Tenant,
    path: &FsPath,
    options: &ReadOptions<'_>,
) -> AppResult<FileRead> {
    if options.at.is_some() {
        tenant.caller.require_versions()?;
    }
    let (mut tx, resolved, mut access) =
        resolve_in_read_tx(state, tenant.id, &tenant.caller, path).await?;
    let (source, media_type) = match options.at {
        None => {
            let (node, _) = access
                .check_existing_file(&mut tx, &resolved, Need::Read)
                .await?;
            (ContentSource::from_node(node), node.media_type.clone())
        }
        Some(at) => {
            access.check_route(&mut tx, &resolved).await?;
            let readable = access.readable(&mut tx).await?;
            let n = past::resolve(&mut tx, tenant.id, at).await?;
            let version = past::file_at(&mut tx, tenant.id, &resolved, n, &readable).await?;
            (
                ContentSource::from_version(&version),
                guess_media_type(&version.path),
            )
        }
    };
    let read = build_read(&mut tx, tenant.id, media_type, source, options).await?;
    tx.rollback().await?;
    Ok(read)
}

/// Applies the conditional headers to `source`, then loads what the read serves.
async fn build_read(
    conn: &mut PgConnection,
    tenant: TenantId,
    media_type: Option<String>,
    source: ContentSource,
    options: &ReadOptions<'_>,
) -> AppResult<FileRead> {
    let ContentSource {
        etag,
        recorded_size,
        body,
    } = source;
    let mut tags = vec![etag.clone()];
    if let StoredBody::Node(node_id) = body
        && names_another_tag(options.headers, &etag)?
    {
        tags.extend(moved_in_tags(conn, tenant, node_id).await?);
    }
    check_read_if_match(options.headers, &tags)?;
    if tags.iter().any(|tag| client_holds(options.headers, tag)) {
        return Ok(FileRead::NotModified { etag });
    }
    let (payload, size) = match options.want {
        Want::Body => load_payload(conn, tenant, body).await?,
        Want::Headers => (Payload::Headers, recorded_size),
        Want::Manifest => {
            let manifest = load_manifest(conn, tenant, body, recorded_size).await?;
            return Ok(FileRead::Manifest { manifest, etag });
        }
    };
    let range = byte_range(options.headers, size);
    Ok(FileRead::Content(Box::new(FileContent {
        media_type,
        payload,
        size,
        range,
        etag,
    })))
}

/// The payload of `body` and the size of what it serves, read in the read's snapshot. The
/// chunks themselves stream after the snapshot ends: the delete grace keeps a version's
/// chunks that are dropped meanwhile.
async fn load_payload(
    conn: &mut PgConnection,
    tenant: TenantId,
    body: StoredBody,
) -> AppResult<(Payload, u64)> {
    let bytes = match body {
        StoredBody::Node(node_id) => match read_base(conn, tenant, node_id).await? {
            BaseStored::Inline(bytes) => bytes,
            BaseStored::Chunks(manifest) => return Ok(chunks_payload(tenant, manifest)),
        },
        StoredBody::Version(change_id) => {
            if let Some(manifest) = load_version_manifest(conn, tenant, change_id).await? {
                return Ok(chunks_payload(tenant, manifest));
            }
            Bytes::from(versions::read_inline_content(conn, tenant, change_id).await?)
        }
    };
    let size = bytes.len() as u64;
    Ok((Payload::Inline(bytes), size))
}

/// The manifest of `body`, read in the read's snapshot with a primary-key probe: its chunks,
/// or none for inline content, whose size is the one the row records.
async fn load_manifest(
    conn: &mut PgConnection,
    tenant: TenantId,
    body: StoredBody,
    recorded_size: u64,
) -> AppResult<WireManifest> {
    let manifest = match body {
        StoredBody::Node(node_id) => load_node_manifest(conn, tenant, node_id).await?,
        StoredBody::Version(change_id) => load_version_manifest(conn, tenant, change_id).await?,
    };
    Ok(wire_manifest(manifest.as_ref(), recorded_size))
}

fn chunks_payload(tenant: TenantId, manifest: Manifest) -> (Payload, u64) {
    let size = manifest.size;
    (Payload::Chunks { tenant, manifest }, size)
}

fn file_headers(response: &mut Response, content: &FileContent) {
    let size = content.size;
    let headers = response.headers_mut();
    let set = |headers: &mut HeaderMap, name: header::HeaderName, value: &str| {
        if let Ok(value) = HeaderValue::from_str(value) {
            headers.insert(name, value);
        }
    };
    set(headers, header::ETAG, content.etag.as_str());
    set(
        headers,
        header::CONTENT_TYPE,
        content.media_type.as_deref().unwrap_or(DEFAULT_MEDIA_TYPE),
    );
    set(headers, header::ACCEPT_RANGES, "bytes");
    match content.range {
        Some(range) => {
            set(
                headers,
                header::CONTENT_LENGTH,
                &(range.end_exclusive - range.start).to_string(),
            );
            set(
                headers,
                header::CONTENT_RANGE,
                &format!("bytes {}-{}/{size}", range.start, range.end_exclusive - 1),
            );
        }
        None => set(headers, header::CONTENT_LENGTH, &size.to_string()),
    }
}

/// `byte_range` clamps to `size`, which for inline content is its own length, so the slice
/// is always in bounds. The bytes are moved into the body, not copied.
#[expect(
    clippy::cast_possible_truncation,
    reason = "`byte_range` clamps both ends to the inline content's length, a `usize`"
)]
fn inline_body(bytes: Bytes, range: Option<ByteRange>) -> Bytes {
    match range {
        Some(range) => bytes.slice(range.start as usize..range.end_exclusive as usize),
        None => bytes,
    }
}

/// The `GET` response: the content, or its range. Chunks stream with their first `GET`
/// answered before the response starts.
async fn body_response(state: &AppState, mut content: FileContent) -> AppResult<Response> {
    let status = if content.range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    // `file_headers` reads no payload, so the payload can be taken out and consumed.
    let mut response = match std::mem::replace(&mut content.payload, Payload::Headers) {
        Payload::Inline(bytes) => (status, inline_body(bytes, content.range)).into_response(),
        Payload::Chunks { tenant, manifest } => {
            let prefix = &state.config.blobs.prefix;
            let bytes = stream_range(
                state.blobs.clone(),
                prefix,
                tenant,
                &manifest,
                content.range,
            )
            .await?;
            (status, Body::from_stream(bytes)).into_response()
        }
        Payload::Headers => status.into_response(),
    };
    file_headers(&mut response, &content);
    Ok(response)
}

/// The `HEAD` response: the whole file's headers, whatever range was asked for.
fn headers_response(mut content: FileContent) -> Response {
    content.range = None;
    let mut response = StatusCode::OK.into_response();
    file_headers(&mut response, &content);
    response
}

#[utoipa::path(
    get, path = "/v1/files/{path}",
    params(FilePath, ("at" = Option<String>, Query, description = "A change id or an RFC 3339 time: read the file that was at the path then (needs fs:versions)"), ("manifest" = Option<bool>, Query, description = "Answer the file's manifest (JSON `Manifest`) instead of its bytes; a file within the inline limit has no chunks"), ("if-match" = Option<String>, Header, description = "Serve only this version (ETag); 412 otherwise"), ("if-none-match" = Option<String>, Header, description = "One tag, a list, weak tags or `*`; 304 when any names the current version")),
    responses((status = 200, description = "File content; with `?manifest`, the file's manifest", content((Vec<u8> = "application/octet-stream"), (mindmount_proto::types::Manifest = "application/json"))), (status = 206, description = "The requested range"), (status = 304, description = "Not modified"), BadRequest, Forbidden, PreconditionFailed, NotFound),
    tag = "files"
)]
pub async fn get_file(
    State(state): State<AppState>,
    FsPathParam(path): FsPathParam,
    ReadScope(tenant): ReadScope,
    ApiQuery(query): ApiQuery<ReadQuery>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let want = if manifest_flag(query.manifest.as_deref())? {
        Want::Manifest
    } else {
        Want::Body
    };
    let options = ReadOptions {
        headers: &headers,
        want,
        at: query.at,
    };
    match read_file(&state, &tenant, &path, &options).await? {
        FileRead::Content(content) => body_response(&state, *content).await,
        FileRead::Manifest { manifest, etag } => Ok(manifest_response(&manifest, &etag)),
        FileRead::NotModified { etag } => Ok(not_modified_response(&etag)),
    }
}

#[utoipa::path(
    head, path = "/v1/files/{path}",
    params(FilePath, ("at" = Option<String>, Query, description = "A change id or an RFC 3339 time: the file that was at the path then (needs fs:versions)"), ("if-match" = Option<String>, Header, description = "Serve only this version (ETag); 412 otherwise"), ("if-none-match" = Option<String>, Header, description = "One tag, a list, weak tags or `*`; 304 when any names the current version")),
    responses((status = 200, description = "File headers"), (status = 304, description = "Not modified"), BadRequest, Forbidden, PreconditionFailed, NotFound),
    tag = "files"
)]
pub async fn head_file(
    State(state): State<AppState>,
    FsPathParam(path): FsPathParam,
    ReadScope(tenant): ReadScope,
    ApiQuery(query): ApiQuery<ReadQuery>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let options = ReadOptions {
        headers: &headers,
        want: Want::Headers,
        at: query.at,
    };
    match read_file(&state, &tenant, &path, &options).await? {
        FileRead::Content(content) => Ok(headers_response(*content)),
        FileRead::Manifest { .. } => Err(AppError::internal("a HEAD read a manifest")),
        FileRead::NotModified { etag } => Ok(not_modified_response(&etag)),
    }
}

#[utoipa::path(
    delete, path = "/v1/files/{path}",
    params(FilePath, IdempotencyHeader, ("if-none-match" = Option<String>, Header, description = "Only `*`: create only; never with `If-Match`")),
    responses((status = 204, description = "Deleted"), BadRequest, NotFound, PreconditionFailed),
    tag = "files"
)]
pub async fn delete_file_handler(
    State(state): State<AppState>,
    Mutation(op): Mutation,
    FsPathParam(path): FsPathParam,
    IdempotencyKey(key): IdempotencyKey,
    headers: HeaderMap,
) -> AppResult<Response> {
    let precondition = precondition(&headers)?;
    let op = op.with_idempotency_key(key);
    let deleted = delete_file(&state, &op, &path, precondition)
        .await
        .map(|()| StatusCode::NO_CONTENT.into_response());
    or_replay(&state, &op, KeyedOperation::Delete(&path), deleted).await
}
