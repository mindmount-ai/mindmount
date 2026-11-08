use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, NodeKind};

use super::access::{Access, Need, Target};
use super::resolver::{FollowFinal, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::store::ids::TenantId;

/// The entry for the node at `path`. A link in the final segment is reported itself (lstat),
/// and only when the caller can see its target; links before it are followed.
pub async fn stat(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    path: &FsPath,
) -> AppResult<EntryMeta> {
    let max_hops = state.config.limits.links.max_link_hops;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(&mut tx, tenant, path, FollowFinal::No, max_hops).await?;
    let mut access = Access::new(tenant, caller);
    let entry = match access
        .classify_target(&mut tx, &resolved, Need::Read)
        .await?
    {
        Target::Entry(link, _) if link.kind == NodeKind::Link => {
            let target_perm = access
                .link_target_perm(&mut tx, link)
                .await?
                .ok_or_else(|| AppError::not_found(path))?;
            link.to_entry(path, target_perm.write)
        }
        Target::Entry(file, perm) => file.to_entry(path, perm.write),
        // An anchor the caller cannot read shows exactly as `list` shows it: an implicit
        // folder.
        Target::Folder(perm) => match &resolved.node {
            Some(anchor) if perm.read => anchor.to_entry(path, perm.write),
            _ => EntryMeta::implicit_dir(path.clone(), perm.write),
        },
        Target::Hidden => return Err(AppError::not_found(path)),
    };
    tx.commit().await?;
    Ok(entry)
}
