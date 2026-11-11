use std::sync::{Mutex, PoisonError};

use agent_fs_proto::api::{EditRequest, SetMetadataRequest};
use agent_fs_proto::types::EntryMeta;
use bytes::Bytes;

use super::access::Need;
use super::audit::{ChangeRecord, record_change};
use super::files::read_text;
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::{fetch_node, locked_version};
use super::preconditions::Precondition;
use super::resolver::FollowFinal;
use super::write::{WriteKind, WriteRequest, write_locked};
use crate::app::AppState;
use crate::blobs::BlobKey;
use crate::error::{AppError, AppResult, DbContext};
use crate::ingest::{IngestLimits, Stored, ingest};
use crate::store::objects::abandon_upload;
use crate::store::operation::Operation;

const SET_METADATA_SQL: &str =
    "UPDATE nodes SET metadata = $3, version = version + 1, modified_by = $4, modified_at = now()
             WHERE tenant_id = $1 AND id = $2";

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

/// Edits the file at the requested path (following links like a write). The blob I/O stays
/// inside the write transaction, which is acceptable at the 5 MB edit cap. A refused edit's
/// upload is released only after its transaction rolled back: the transaction may hold the
/// pending row's lock (`claim_upload`), and a release waiting on it would wait forever.
pub async fn edit_file(
    state: &AppState,
    op: &Operation,
    edit: &EditRequest,
) -> AppResult<EntryMeta> {
    validate_edit(edit)?;
    let limits = &state.config.limits;
    let settings = state.settings(op.tenant).await?;
    let grace = state.config.jobs.object_delete_grace;
    let uploaded: Mutex<Option<BlobKey>> = Mutex::new(None);
    let target = LockPath {
        path: &edit.path,
        follow: FollowFinal::Yes,
    };
    let uploaded_slot = &uploaded;
    let edited = with_locked_retry(
        state,
        op.tenant,
        target,
        "the edit",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                let (node, _) = op
                    .access()
                    .check_existing_file(tx, resolved, Need::Write)
                    .await?;
                let version = locked_version(tx, op.tenant, node.id).await?;
                Precondition::if_version(edit.if_version).check(Some((node.id, version)))?;

                let text = read_text(
                    state,
                    tx,
                    op.tenant,
                    node,
                    limits.upload.edit_blob_max_bytes,
                )
                .await?;
                let edited = apply_edit(&text, edit, limits.upload.edit_blob_max_bytes)?;
                let ingest_limits =
                    IngestLimits::new(&state.config, settings.inline_text_max_bytes);
                let body =
                    futures::stream::once(async move { Ok::<_, AppError>(Bytes::from(edited)) });
                let ingested = ingest(
                    Box::pin(body),
                    &state.db,
                    state.blobs.as_ref(),
                    op.tenant,
                    &ingest_limits,
                    None,
                    &state.upload_slots,
                )
                .await?;
                if let Stored::Blob(key) = &ingested.stored {
                    *uploaded_slot.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some(key.clone());
                }

                let write = WriteRequest {
                    path: &edit.path,
                    content: &ingested,
                    media_type: None,
                    metadata: None,
                    external_key: None,
                    precondition: Precondition::IfMatch {
                        node_id: node.id,
                        version,
                    },
                    kind: WriteKind::Edit,
                };
                write_locked(tx, op, &write, resolved, grace).await
            })
        },
    )
    .await;
    let outcome = match edited {
        Ok(outcome) => outcome,
        Err(error) => {
            let upload = uploaded
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner);
            if !error.is_system_failure()
                && let Some(key) = upload
            {
                abandon_upload(&state.db, op.tenant, &key, grace).await;
            }
            return Err(error);
        }
    };
    Ok(outcome.node.to_entry_after_change(&edit.path))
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
                let version = locked_version(tx, op.tenant, node.id).await?;
                Precondition::if_version(body.if_version).check(Some((node.id, version)))?;
                sqlx::query(SET_METADATA_SQL)
                    .bind(op.tenant)
                    .bind(node.id)
                    .bind(&body.metadata)
                    .bind(&op.ctx.actor)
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

#[cfg(test)]
mod tests {
    use agent_fs_proto::error::ErrorCode;
    use agent_fs_proto::path::FsPath;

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
