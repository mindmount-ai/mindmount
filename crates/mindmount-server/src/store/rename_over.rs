//! A file renamed over another (`docs/specs/2026-12-27-keep-a-file-on-rename-over.md`): how many
//! programs save. The replaced file keeps its id, versions, links and ACL and takes the moved
//! file's content; the moved file is deleted.

use mindmount_proto::ids::ETag;
use mindmount_proto::types::NodeKind;
use sqlx::PgConnection;

use super::access::{Access, Need};
use super::acl::{audit_entries_copied, copy_entries, make_carrier_locked};
use super::copy::{LOCK_SOURCE_FOR_UPDATE_SQL, lock_source};
use super::files::{DeletedFile, delete_file_locked};
use super::node::{LockedFile, NodeRow, locked_files};
use super::object_queue::queue_dropped;
use super::preconditions::Precondition;
use super::resolver::Resolved;
use super::write::{CopiedContent, Locks, WriteContent, WriteKind, WriteRequest, write_locked};
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::store::operation::Operation;

/// How many tags a file remembers. A chain of renames with no write between adds one each; the
/// newest are kept, since a program that still has the first file open is the rarest.
const MAX_MOVED_IN_TAGS: usize = 8;

/// A checked rename of one file over another, with both rows locked.
pub(super) struct RenameOver<'l> {
    source: &'l Resolved,
    destination: &'l Resolved,
    moved: &'l NodeRow,
    moved_locked: LockedFile,
    replaced: &'l NodeRow,
}

impl<'l> RenameOver<'l> {
    /// The rename of the file at `source` over `replaced`, the file at `destination`, or `None`
    /// when the source is no file. The caller has checked write access to the source.
    pub(super) async fn check(
        conn: &mut PgConnection,
        access: &mut Access<'_>,
        source: &'l Resolved,
        destination: &'l Resolved,
        replaced: &'l NodeRow,
        target_precondition: Precondition,
    ) -> AppResult<Option<Self>> {
        let Some(moved) = source
            .node
            .as_ref()
            .filter(|node| node.kind == NodeKind::File)
        else {
            return Ok(None);
        };
        access.check(conn, destination, Need::Write).await?;
        let mut locked = locked_files(conn, access.tenant, &[moved.id, replaced.id]).await?;
        let mut take = |id| {
            locked
                .remove(&id)
                .ok_or_else(|| AppError::internal("a file of the move has no row"))
        };
        let (moved_locked, replaced_locked) = (take(moved.id)?, take(replaced.id)?);
        target_precondition
            .check_destination(Some((replaced.id, &replaced_locked)))
            .map_err(|error| error.at(&destination.requested))?;
        Ok(Some(Self {
            source,
            destination,
            moved,
            moved_locked,
            replaced,
        }))
    }

    /// Saves the moved file's content into the replaced file, then deletes the moved file.
    pub(super) async fn apply(&self, conn: &mut PgConnection, op: &Operation) -> AppResult<()> {
        if self.moved.is_carrier() && !self.replaced.is_carrier() {
            self.take_acl(conn, op).await?;
        }
        let held = lock_source(
            conn,
            op.tenant,
            self.moved.id,
            self.source,
            LOCK_SOURCE_FOR_UPDATE_SQL,
        )
        .await?;
        let content = CopiedContent {
            source: &self.source.requested,
            source_tag: None,
            held: held.content,
        };
        let write = WriteRequest {
            path: &self.destination.requested,
            content: WriteContent::Copied(&content),
            media_type: self.moved.media_type.clone(),
            metadata: None,
            external_key: None,
            precondition: Precondition::None,
            kind: WriteKind::Replace,
            reinsert_node: None,
            with_manifest: false,
        };
        let mut dropped = Vec::new();
        write_locked(conn, op, &write, self.destination, Locks::Own, &mut dropped).await?;
        self.remember_tags(conn, op.tenant).await?;
        let deleted = DeletedFile {
            node: self.moved,
            resolved: self.source,
            locked: &self.moved_locked,
        };
        delete_file_locked(conn, op.tenant, &op.ctx, &deleted, Locks::Own, &mut dropped).await?;
        queue_dropped(conn, op.tenant, &dropped).await
    }

    /// Gives the replaced file, which uses its folder's ACL, the moved file's own. Without it,
    /// whoever reads the folder could read content that was kept from them. It comes before the
    /// content, so that no row of the log shows the content under the folder's ACL.
    async fn take_acl(&self, conn: &mut PgConnection, op: &Operation) -> AppResult<()> {
        make_carrier_locked(conn, op.tenant, self.destination, &op.ctx.principal).await?;
        copy_entries(
            conn,
            op.tenant,
            self.moved.id.as_carrier(),
            self.replaced.id.as_carrier(),
        )
        .await?;
        audit_entries_copied(
            conn,
            op.tenant,
            &op.ctx,
            self.replaced,
            &self.destination.physical,
        )
        .await
    }

    /// Records the moved file's tag, and those that counted for it, as names of the content the
    /// replaced file has now. A program that still has the moved file open sends one with its
    /// next write.
    async fn remember_tags(&self, conn: &mut PgConnection, tenant: TenantId) -> AppResult<()> {
        let version = self.moved_locked.version;
        let own = ETag::current(self.moved.id, version);
        let tags: Vec<&str> = std::iter::once(own.as_str())
            .chain(
                self.moved_locked
                    .moved_in
                    .tags_at(version)
                    .iter()
                    .map(String::as_str),
            )
            .take(MAX_MOVED_IN_TAGS)
            .collect();
        sqlx::query(
            "UPDATE nodes SET moved_in_tags = $3, moved_in_version = version
             WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant)
        .bind(self.replaced.id)
        .bind(tags)
        .execute(&mut *conn)
        .await
        .db("remember_tags")?;
        Ok(())
    }
}
