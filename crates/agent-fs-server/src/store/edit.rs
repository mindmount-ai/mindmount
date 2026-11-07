use std::convert::Infallible;

use agent_fs_proto::api::{EditRequest, SetMetadataRequest};
use agent_fs_proto::types::EntryMeta;
use bytes::Bytes;
use uuid::Uuid;

use super::access::{Access, Need};
use super::audit::{ChangeRecord, RequestContext, record_change};
use super::files::read_text;
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::{fetch_node, locked_version};
use super::preconditions::Precondition;
use super::resolver::FollowFinal;
use super::write::{WriteKind, WriteRequest, delete_orphaned_upload, write_locked};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::ingest::{IngestLimits, ingest};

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
/// inside the write transaction, which is acceptable at the 5 MB edit cap.
pub async fn edit_file(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    edit: &EditRequest,
) -> AppResult<EntryMeta> {
    validate_edit(edit)?;
    let limits = &state.config.limits;
    let settings = state.settings(tenant).await?;
    let target = LockPath {
        path: &edit.path,
        follow: FollowFinal::Yes,
    };
    let outcome = with_locked_retry(
        state,
        tenant,
        target,
        "the edit",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                let (node, _) = Access::new(tenant, caller)
                    .check_existing_file(tx, resolved, Need::Write)
                    .await?;
                let version = locked_version(tx, tenant, node.id).await?;
                edit.if_version
                    .map_or(Precondition::None, Precondition::IfVersion)
                    .check(Some((node.id, version)))?;

                let text =
                    read_text(state, tx, tenant, &node, limits.upload.edit_blob_max_bytes).await?;
                let edited = apply_edit(&text, edit, limits.upload.edit_blob_max_bytes)?;
                let ingest_limits = IngestLimits {
                    inline_max: settings.inline_text_max_bytes,
                    max_file_bytes: limits.upload.max_file_bytes,
                    part_bytes: limits.upload.upload_part_bytes,
                    key_prefix: state.config.blobs.prefix.clone(),
                };
                let body =
                    futures::stream::once(async move { Ok::<_, Infallible>(Bytes::from(edited)) });
                let ingested = ingest(
                    Box::pin(body),
                    state.blobs.as_ref(),
                    tenant,
                    &ingest_limits,
                    None,
                    &state.upload_slots,
                )
                .await?;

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
                write_locked(tx, tenant, caller, request, &write, resolved).await
            })
        },
    )
    .await?;
    if let Some(orphan) = outcome.orphaned_upload {
        delete_orphaned_upload(state.blobs.clone(), orphan);
    }
    Ok(outcome.node.to_entry(&edit.path, true))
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
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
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
        tenant,
        target,
        "the metadata change",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                let (node, _) = Access::new(tenant, caller)
                    .check_existing_file(tx, resolved, Need::Write)
                    .await?;
                let version = locked_version(tx, tenant, node.id).await?;
                body.if_version
                    .map_or(Precondition::None, Precondition::IfVersion)
                    .check(Some((node.id, version)))?;
                sqlx::query(SET_METADATA_SQL)
                    .bind(tenant)
                    .bind(node.id)
                    .bind(&body.metadata)
                    .bind(&request.actor)
                    .execute(&mut *tx)
                    .await?;
                record_change(
                    tx,
                    tenant,
                    request,
                    &ChangeRecord::metadata(node.id, &resolved.physical, node.acl_node_id),
                )
                .await?;
                let updated = fetch_node(tx, tenant, node.id).await?;
                Ok(updated.to_entry(&body.path, true))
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
