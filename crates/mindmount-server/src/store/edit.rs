use bytes::Bytes;
use mindmount_proto::api::{EditRequest, SetExecutableRequest, SetMetadataRequest};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::types::EntryMeta;

use super::access::Need;
use super::audit::{ChangeRecord, record_change};
use super::files::read_text;
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::{fetch_node, locked_file};
use super::object_queue::queue_dropped;
use super::preconditions::Precondition;
use super::resolver::FollowFinal;
use super::settings;
use super::write::{
    Locks, WriteContent, WriteKind, WriteOutcome, WriteRequest, commit_write, write_locked,
};
use crate::app::AppState;
use crate::error::{AppError, AppResult, DbContext};
use crate::ingest::{ExpectedContent, IngestLimits, Ingested, ingest};
use crate::store::operation::Operation;

const SET_METADATA_SQL: &str =
    "UPDATE nodes SET metadata = $3, version = version + 1, modified_by = $4, modified_at = now()
             WHERE tenant_id = $1 AND id = $2";

const SET_EXECUTABLE_SQL: &str = "UPDATE nodes SET executable = $3
             WHERE tenant_id = $1 AND id = $2 AND executable <> $3";

/// Length of the edited text, or `None` on overflow.
fn edited_len(text_len: usize, replaced: usize, old_len: usize, new_len: usize) -> Option<u64> {
    let removed = replaced.checked_mul(old_len)?;
    let added = replaced.checked_mul(new_len)?;
    let len = text_len.checked_sub(removed)?.checked_add(added)?;
    u64::try_from(len).ok()
}

fn apply_edit(text: &str, edit: &EditRequest, max_output_bytes: u64) -> AppResult<String> {
    let occurrences = text.matches(edit.old.as_str()).count();
    if occurrences == 0 {
        return Err(AppError::invalid_request("old text not found"));
    }
    if occurrences > 1 && !edit.replace_all {
        return Err(AppError::invalid_request(format!(
            "old text occurs {occurrences} times; set replace_all"
        )));
    }
    let output_len = edited_len(text.len(), occurrences, edit.old.len(), edit.new.len());
    if output_len.is_none_or(|len| len > max_output_bytes) {
        return Err(AppError::too_large(format!(
            "the edited file would exceed {max_output_bytes} bytes"
        )));
    }
    Ok(text.replace(&edit.old, &edit.new))
}

fn validate_edit(edit: &EditRequest) -> AppResult<()> {
    if edit.old.is_empty() {
        return Err(AppError::invalid_request("old must not be empty"));
    }
    if edit.new.contains('\0') {
        return Err(AppError::invalid_request("new must not contain NUL"));
    }
    Ok(())
}

/// What the locked transaction of an edit did.
enum EditStep {
    /// Boxed: a written outcome is large, the other answer is a string and two numbers.
    Written(Box<WriteOutcome>),
    /// The result is over the tenant's inline limit, so it goes to S3: nothing was written,
    /// and the result is uploaded once the transaction has ended, then committed if the file
    /// is still at the version read.
    OverInlineLimit {
        edited: String,
        inline_max_bytes: usize,
        precondition: Precondition,
    },
}

/// Edits the file at the requested path (following links like a write). The current text is
/// read under the path locks (a file in S3 too, within the edit cap). A result within the
/// inline limit is written in that transaction; a larger one is uploaded with no transaction
/// open and committed with the version read first as an `If-Match`, so no edit holds a
/// connection or a lock while it uploads, and a write in between answers `version_conflict`.
pub async fn edit_file(
    state: &AppState,
    op: &Operation,
    edit: &EditRequest,
) -> AppResult<EntryMeta> {
    validate_edit(edit)?;
    let limits = &state.config.limits;
    let target = LockPath {
        path: &edit.path,
        follow: FollowFinal::Yes,
    };
    let step = with_locked_retry(
        state,
        op.tenant,
        target,
        "the edit",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                let settings = settings::effective(tx, op.tenant, &limits.tenant_defaults).await?;
                let (node, _) = op
                    .access()
                    .check_existing_file(tx, resolved, Need::Write)
                    .await?;
                let locked = locked_file(tx, op.tenant, node.id).await?;
                Precondition::if_version(edit.if_version).check(Some((node.id, &locked)))?;

                let text = read_text(
                    state,
                    tx,
                    op.tenant,
                    node,
                    limits.upload.edit_blob_max_bytes,
                )
                .await?;
                let edited = apply_edit(&text, edit, limits.upload.edit_blob_max_bytes)?;
                let precondition = Precondition::IfMatch {
                    node_id: node.id,
                    version: locked.version,
                };
                if edited.len() > settings.inline_max_bytes {
                    // Nothing is written: the commit that follows ends the transaction as a
                    // rollback would, and releases the locks.
                    return Ok(EditStep::OverInlineLimit {
                        edited,
                        inline_max_bytes: settings.inline_max_bytes,
                        precondition,
                    });
                }
                let ingested = ingest_edited(state, op, edited, settings.inline_max_bytes).await?;
                let write = edited_write(edit, &ingested, precondition);
                let mut dropped = Vec::new();
                let outcome =
                    write_locked(tx, op, &write, resolved, Locks::Own, &mut dropped).await?;
                queue_dropped(tx, op.tenant, &dropped).await?;
                Ok(EditStep::Written(Box::new(outcome)))
            })
        },
    )
    .await?;
    let outcome = match step {
        EditStep::Written(outcome) => *outcome,
        EditStep::OverInlineLimit {
            edited,
            inline_max_bytes,
            precondition,
        } => {
            let mut ingested = ingest_edited(state, op, edited, inline_max_bytes).await?;
            let outcome =
                commit_write(state, op, &edited_write(edit, &ingested, precondition)).await?;
            ingested.adopted();
            outcome
        }
    };
    Ok(outcome.node.to_entry_after_change(&edit.path))
}

/// Stores the edited text as `PUT` stores a body: inline within `inline_max_bytes`, else as
/// a registered upload to S3.
async fn ingest_edited(
    state: &AppState,
    op: &Operation,
    edited: String,
    inline_max_bytes: usize,
) -> AppResult<Ingested> {
    let ingest_limits = IngestLimits::new(&state.config, inline_max_bytes);
    let body = futures::stream::once(async move { Ok::<_, AppError>(Bytes::from(edited)) });
    ingest(
        Box::pin(body),
        &state.db,
        &state.blobs,
        op.tenant,
        &ingest_limits,
        ExpectedContent::default(),
        &state.upload_slots,
    )
    .await
}

/// The write of an edit's result, which keeps every attribute but the content.
fn edited_write<'a>(
    edit: &'a EditRequest,
    content: &'a Ingested,
    precondition: Precondition,
) -> WriteRequest<'a> {
    WriteRequest {
        path: &edit.path,
        content: WriteContent::Ingested(content),
        media_type: None,
        metadata: None,
        executable: None,
        external_key: None,
        precondition,
        kind: WriteKind::Edit,
        reinsert_node: None,
        with_manifest: false,
    }
}

pub(crate) fn validate_metadata(metadata: &serde_json::Value, max_bytes: usize) -> AppResult<()> {
    if !metadata.is_object() {
        return Err(AppError::invalid_request("metadata must be a JSON object"));
    }
    if metadata.to_string().len() > max_bytes {
        return Err(AppError::too_large(format!(
            "metadata exceeds {max_bytes} bytes"
        )));
    }
    Ok(())
}

/// Replaces the metadata of the file at the requested path (following links like a write).
pub async fn set_metadata(
    state: &AppState,
    op: &Operation,
    body: &SetMetadataRequest,
) -> AppResult<EntryMeta> {
    let limits = &state.config.limits;
    validate_metadata(&body.metadata, limits.metadata.metadata_max_bytes)?;
    let target = LockPath {
        path: &body.path,
        follow: FollowFinal::Yes,
    };
    with_locked_retry(
        state,
        op.tenant,
        target,
        "the metadata change",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                let (node, _) = op
                    .access()
                    .check_existing_file(tx, resolved, Need::Write)
                    .await?;
                let locked = locked_file(tx, op.tenant, node.id).await?;
                Precondition::if_version(body.if_version).check(Some((node.id, &locked)))?;
                sqlx::query(SET_METADATA_SQL)
                    .bind(op.tenant)
                    .bind(node.id)
                    .bind(&body.metadata)
                    .bind(&op.ctx.principal)
                    .execute(&mut *tx)
                    .await
                    .db("set_metadata")?;
                record_change(
                    tx,
                    op.tenant,
                    &op.ctx,
                    &ChangeRecord::metadata(node.id, &resolved.physical, node.carrier_id),
                )
                .await?;
                let updated = fetch_node(tx, op.tenant, node.id).await?;
                Ok(updated.to_entry_after_change(&body.path))
            })
        },
    )
    .await
}

/// Sets whether the file at the requested path (following links like a write) is executable. Its
/// version stays: with a new ETag, a save another program is making would fail.
pub async fn set_executable(
    state: &AppState,
    op: &Operation,
    body: &SetExecutableRequest,
) -> AppResult<EntryMeta> {
    let target = LockPath {
        path: &body.path,
        follow: FollowFinal::Yes,
    };
    with_locked_retry(
        state,
        op.tenant,
        target,
        "the executable flag",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                let (node, _) = op
                    .access()
                    .check_existing_file(tx, resolved, Need::Write)
                    .await?;
                if body.node_id.is_some_and(|expected| expected != node.id) {
                    return Err(AppError::new(
                        ErrorCode::VersionConflict,
                        "the path holds another file",
                    ));
                }
                let changed = sqlx::query(SET_EXECUTABLE_SQL)
                    .bind(op.tenant)
                    .bind(node.id)
                    .bind(body.executable)
                    .execute(&mut *tx)
                    .await
                    .db("set_executable")?
                    .rows_affected()
                    > 0;
                if changed {
                    record_change(
                        tx,
                        op.tenant,
                        &op.ctx,
                        &ChangeRecord::metadata(node.id, &resolved.physical, node.carrier_id),
                    )
                    .await?;
                }
                let updated = fetch_node(tx, op.tenant, node.id).await?;
                Ok(updated.to_entry_after_change(&body.path))
            })
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use mindmount_proto::path::FsPath;

    use super::*;

    fn edit(old: &str, new: &str, replace_all: bool) -> EditRequest {
        EditRequest {
            path: FsPath::parse("/a.md").unwrap(),
            old: old.into(),
            new: new.into(),
            replace_all,
            if_version: None,
        }
    }

    #[test]
    fn edited_len_counts_every_replacement_and_refuses_overflow() {
        assert_eq!(edited_len(10, 2, 3, 5), Some(14));
        assert_eq!(edited_len(10, 2, 3, 0), Some(4));
        assert_eq!(edited_len(usize::MAX, 1, 1, 2), None);
        assert_eq!(edited_len(4, usize::MAX, 2, 1), None);
    }

    #[test]
    fn apply_edit_replaces_one_occurrence_or_all_when_asked() {
        assert_eq!(
            apply_edit("a b c", &edit("b", "B", false), 100).unwrap(),
            "a B c"
        );
        assert_eq!(
            apply_edit("x x", &edit("x", "y", true), 100).unwrap(),
            "y y"
        );
        assert_eq!(
            apply_edit("aaaa", &edit("a", "bb", true), 8).unwrap(),
            "bbbbbbbb",
            "exactly at the cap"
        );
    }

    #[test]
    fn apply_edit_refusals() {
        let cases = [
            (
                "old text missing",
                "abc",
                edit("z", "y", false),
                100,
                ErrorCode::InvalidRequest,
            ),
            (
                "ambiguous without replace_all",
                "x x",
                edit("x", "y", false),
                100,
                ErrorCode::InvalidRequest,
            ),
            (
                "output over the cap",
                "aaaa",
                edit("a", "bb", true),
                7,
                ErrorCode::TooLarge,
            ),
        ];
        for (case, text, request, max_output_bytes, code) in cases {
            let error = apply_edit(text, &request, max_output_bytes).expect_err(case);
            assert_eq!(error.code, code, "{case}");
        }
    }
}
