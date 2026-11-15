use std::collections::{BTreeSet, HashMap};

use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, ListResponse, NodeKind};
use sqlx::PgConnection;

use super::access::{Access, Readable};
use super::node::{LinkTarget, NodeRow, fetch_nodes_at, has_descendants};
use super::resolver::{FollowFinal, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::config::bounded;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::store::sql_count;

pub const DEFAULT_LIST_LIMIT: usize = 100;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ListedChild {
    pub name: String,
    /// `None` for an implicit folder (only deeper rows exist).
    pub explicit_kind: Option<NodeKind>,
}

/// Index skip-scan, one probe per child. `$5` is the folder's child prefix ("/" or "/p/").
/// Only children past the cursor `$7` count towards the `$6` step budget.
pub const LIST_CHILDREN_SQL: &str = r#"
WITH RECURSIVE walk (child, explicit_kind, next_lo, n) AS (
    SELECT s.child, s.explicit_kind, s.next_lo,
           CASE WHEN $7::text IS NULL OR s.child > $7 THEN 1 ELSE 0 END
    FROM (SELECT c.path, c.kind FROM nodes c
          WHERE c.tenant_id = $1 AND c.path > $2 AND c.path < $3
            AND ($4::uuid[] IS NULL OR c.acl_node_id = ANY($4))
          ORDER BY c.path LIMIT 1) f
    CROSS JOIN LATERAL (
        SELECT split_part(substr(f.path, length($5) + 1), '/', 1) COLLATE "C" AS child,
               CASE WHEN strpos(substr(f.path, length($5) + 1), '/') > 0 THEN NULL ELSE f.kind END AS explicit_kind,
               (CASE WHEN strpos(substr(f.path, length($5) + 1), '/') > 0
                     THEN $5 || split_part(substr(f.path, length($5) + 1), '/', 1) || '0'
                     ELSE f.path || chr(1) END) COLLATE "C" AS next_lo
    ) s
  UNION ALL
    SELECT s.child, s.explicit_kind, s.next_lo,
           w.n + CASE WHEN $7::text IS NULL OR s.child > $7 THEN 1 ELSE 0 END
    FROM walk w
    CROSS JOIN LATERAL (SELECT c.path, c.kind FROM nodes c
          WHERE c.tenant_id = $1 AND c.path >= w.next_lo AND c.path < $3
            AND ($4::uuid[] IS NULL OR c.acl_node_id = ANY($4))
          ORDER BY c.path LIMIT 1 OFFSET 0) f
    CROSS JOIN LATERAL (
        SELECT split_part(substr(f.path, length($5) + 1), '/', 1) COLLATE "C" AS child,
               CASE WHEN strpos(substr(f.path, length($5) + 1), '/') > 0 THEN NULL ELSE f.kind END AS explicit_kind,
               (CASE WHEN strpos(substr(f.path, length($5) + 1), '/') > 0
                     THEN $5 || split_part(substr(f.path, length($5) + 1), '/', 1) || '0'
                     ELSE f.path || chr(1) END) COLLATE "C" AS next_lo
    ) s
    WHERE w.n < $6
)
SELECT child AS name, explicit_kind FROM (
    SELECT DISTINCT ON (child) child, explicit_kind FROM walk
    WHERE $7::text IS NULL OR child > $7
    ORDER BY child, explicit_kind NULLS LAST
) d
ORDER BY child
LIMIT $8
"#;

/// Children of `folder` after the name `after`, sorted by name in byte order. Returns up to
/// `limit + 1` children so the caller can tell whether there is a next page.
pub async fn list_children(
    conn: &mut PgConnection,
    tenant: TenantId,
    folder: &FsPath,
    readable: &Readable,
    after: Option<&str>,
    limit: usize,
) -> AppResult<Vec<ListedChild>> {
    let prefix = folder.child_prefix();
    let (lo, hi) = folder.descendant_bounds();
    let lower_exclusive = match after {
        Some(name) => format!("{prefix}{name}"),
        None => lo,
    };
    let max_steps = sql_count(2 * limit + 2);
    let walked: Vec<ListedChild> = sqlx::query_as(LIST_CHILDREN_SQL)
        .bind(tenant)
        .bind(lower_exclusive)
        .bind(hi)
        .bind(readable.sql_filter())
        .bind(&prefix)
        .bind(max_steps)
        .bind(after)
        .bind(sql_count(limit + 1))
        // Planned for these parameters on every call. A cached prepared statement switches to
        // a generic plan after five runs, which made the first page about four times slower
        // in some runs.
        .persistent(false)
        .fetch_all(&mut *conn)
        .await
        .db("list_children")?;

    let candidates = displaced_folder_candidates(&walked, after);
    let found = existing_folders(conn, tenant, folder, readable, &candidates).await?;
    let mut children = walked;
    children.extend(found.into_iter().map(|name| ListedChild {
        name,
        explicit_kind: None,
    }));
    children.sort_by(|a, b| a.name.cmp(&b.name));
    children.truncate(limit + 1);
    Ok(children)
}

/// The walk follows path order, but children are listed by name. A folder `notes` sorts
/// first by name, yet its rows (`notes/…`) sort after `notes-old.md` and `notes.md`, because
/// every byte below `/` (space, `!`, `-`, `.`, …) sorts before `/`. When the walk stops
/// before reaching `notes/`, the folder would be skipped for good: the next page starts
/// after a cursor that is already past `notes`.
///
/// Only such folders can be missed. Take a folder F that is not a prefix of a walked name N
/// but sorts before N: they differ at a byte inside F, so `F/…` also sorts before N, and the
/// walk already passed it. So the candidates are the proper prefixes of walked names that are
/// followed by a byte below `/`.
fn displaced_folder_candidates(walked: &[ListedChild], after: Option<&str>) -> Vec<String> {
    let walked_names: BTreeSet<&str> = walked.iter().map(|child| child.name.as_str()).collect();
    let mut candidates = BTreeSet::new();
    for child in walked {
        for (index, byte) in child.name.bytes().enumerate().skip(1) {
            if byte >= b'/' {
                continue;
            }
            // `byte` is ASCII, so `index` is a char boundary.
            let prefix = &child.name[..index];
            let after_cursor = after.is_none_or(|cursor| prefix > cursor);
            if after_cursor && !walked_names.contains(prefix) {
                candidates.insert(prefix.to_owned());
            }
        }
    }
    candidates.into_iter().collect()
}

/// One batched probe: which candidate names have at least one readable row below them.
/// Bounds are passed as arrays, never computed inline (the RLS index rule). The probe is a
/// `LATERAL … LIMIT 1` rather than `EXISTS`: a generic plan does not know how few candidates
/// there are, and would turn `EXISTS` into a semi-join over all of the tenant's rows.
pub const EXISTING_FOLDERS_SQL: &str = "
SELECT c.name FROM unnest($2::text[], $3::text[], $4::text[]) AS c (name, lo, hi)
CROSS JOIN LATERAL (SELECT 1 FROM nodes n
                    WHERE n.tenant_id = $1 AND n.path > c.lo AND n.path < c.hi
                      AND ($5::uuid[] IS NULL OR n.acl_node_id = ANY($5))
                    LIMIT 1) found";

async fn existing_folders(
    conn: &mut PgConnection,
    tenant: TenantId,
    folder: &FsPath,
    readable: &Readable,
    candidates: &[String],
) -> AppResult<Vec<String>> {
    let mut names = Vec::new();
    let mut lows = Vec::new();
    let mut highs = Vec::new();
    for name in candidates {
        // A prefix that is not a valid segment (for example ".") cannot be a folder.
        let Ok(child) = folder.join(name) else {
            continue;
        };
        let (lo, hi) = child.descendant_bounds();
        names.push(name.clone());
        lows.push(lo);
        highs.push(hi);
    }
    if names.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_scalar(EXISTING_FOLDERS_SQL)
        .bind(tenant)
        .bind(&names)
        .bind(&lows)
        .bind(&highs)
        .bind(readable.sql_filter())
        .fetch_all(&mut *conn)
        .await
        .db("existing_folders")
}

/// A listed child as the caller may see it.
pub enum ChildNode {
    /// A folder shown without its own node: only content below it is readable.
    /// `unreadable_anchor` is set when a node exists there that the caller cannot read.
    Implicit { unreadable_anchor: bool },
    /// A file or folder node the caller can read.
    Node(NodeRow),
    /// A link whose target the caller may see (`Access::target_visible`).
    Link { row: NodeRow, target: LinkTarget },
}

pub struct VisibleChild {
    pub name: String,
    pub node: ChildNode,
}

/// The nodes behind `children` of the physical `folder`, in the same order. A link whose
/// `link_target` would name a path the caller may not see is left out. `list` and `tree`
/// both show a folder's children through this.
pub(crate) async fn visible_children(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    folder: &FsPath,
    children: &[ListedChild],
) -> AppResult<Vec<VisibleChild>> {
    let child_prefix = folder.child_prefix();
    let child_paths: Vec<String> = children
        .iter()
        .map(|child| format!("{child_prefix}{}", child.name))
        .collect();
    let rows = fetch_nodes_at(conn, access.tenant, &child_paths).await?;
    // The rows all sit directly under the folder, so their names are unique. A child listed
    // as implicit can still have a row: an anchor the caller cannot read.
    let mut rows: HashMap<String, NodeRow> = rows
        .into_iter()
        .map(|row| (row.path.name().to_owned(), row))
        .collect();

    let mut visible = Vec::with_capacity(children.len());
    for child in children {
        let row = rows.remove(&child.name);
        let node = match (child.explicit_kind.is_some(), row) {
            (false, row) => ChildNode::Implicit {
                unreadable_anchor: row.is_some(),
            },
            (true, None) => continue,
            (true, Some(row)) => {
                if !access.can_see_target(conn, &row).await? {
                    continue;
                }
                match row.target.clone() {
                    None => ChildNode::Node(row),
                    Some(target) => ChildNode::Link { row, target },
                }
            }
        };
        visible.push(VisibleChild {
            name: child.name.clone(),
            node,
        });
    }
    Ok(visible)
}

pub const READABLE_DESCENDANTS_SQL: &str =
    "SELECT EXISTS (SELECT 1 FROM nodes WHERE tenant_id = $1 AND path > $2 AND path < $3
                    AND acl_node_id = ANY($4::uuid[]))";

/// Whether any node below `folder` has a carrier in `readable`. An implicit folder is
/// visible to a caller exactly then.
pub async fn has_readable_descendant(
    conn: &mut PgConnection,
    tenant: TenantId,
    folder: &FsPath,
    readable: &Readable,
) -> AppResult<bool> {
    let Readable::Only(ids) = readable else {
        return has_descendants(conn, tenant, folder).await;
    };
    let (lo, hi) = folder.descendant_bounds();
    sqlx::query_scalar(READABLE_DESCENDANTS_SQL)
        .bind(tenant)
        .bind(lo)
        .bind(hi)
        .bind(ids.as_slice())
        .fetch_one(&mut *conn)
        .await
        .db("has_readable_descendant")
}

/// One page of the folder at `path`: the children after `cursor`, at most `limit` of them
/// (capped by `list_max`), with the cursor of the next page when there is one.
pub async fn list_page(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    path: &FsPath,
    cursor: Option<&str>,
    limit: Option<usize>,
) -> AppResult<ListResponse> {
    if let Some(cursor) = cursor {
        // Checked as a name on its own: the listed path's length does not make a cursor invalid.
        FsPath::root()
            .join(cursor)
            .map_err(|_| AppError::invalid_request("cursor must be a single name"))?;
    }
    let limit = bounded(
        limit,
        DEFAULT_LIST_LIMIT,
        state.config.limits.listing.list_max,
    );
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(
        &mut tx,
        tenant,
        path,
        FollowFinal::Yes,
        state.config.limits.links.max_link_hops,
    )
    .await?;
    let mut access = Access::new(tenant, caller);
    let folder_writable = access
        .folder_visibility(&mut tx, &resolved)
        .await?
        .ok_or_else(|| AppError::not_found(path))?
        .write;
    let readable = access.readable(&mut tx).await?;
    if let Some(file) = resolved
        .node
        .as_ref()
        .filter(|node| node.kind == NodeKind::File)
    {
        let obstruction = resolved.obstruction(file.carrier_id, resolved.physical.clone());
        return Err(AppError::not_a_directory(path).obstructed_by(obstruction));
    }

    let mut children = list_children(
        &mut tx,
        tenant,
        &resolved.physical,
        &readable,
        cursor,
        limit,
    )
    .await?;
    let has_more = children.len() > limit;
    children.truncate(limit);

    let visible = visible_children(&mut tx, &mut access, &resolved.physical, &children).await?;
    let mut entries = Vec::with_capacity(visible.len());
    for child in &visible {
        // A child whose shown path would be too long is left out, as in `tree`; paging still
        // follows the raw children, so the folder lists to its end.
        let Ok(shown) = path.join(&child.name) else {
            continue;
        };
        let (row, effective_carrier) = match &child.node {
            ChildNode::Implicit { unreadable_anchor } => {
                entries.push(EntryMeta::implicit_dir(
                    shown,
                    folder_writable && !unreadable_anchor,
                ));
                continue;
            }
            ChildNode::Node(row) => (row, row.carrier_id),
            ChildNode::Link { row, target } => (row, target.carrier_id),
        };
        let perm = access.perm(&mut tx, effective_carrier).await?;
        entries.push(row.to_entry(&shown, perm));
    }
    tx.commit().await?;
    let next_cursor = has_more
        .then(|| children.last().map(|child| child.name.clone()))
        .flatten();
    Ok(ListResponse {
        entries,
        next_cursor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walked(names: &[&str]) -> Vec<ListedChild> {
        names
            .iter()
            .map(|name| ListedChild {
                name: (*name).to_owned(),
                explicit_kind: Some(NodeKind::File),
            })
            .collect()
    }

    #[test]
    fn candidates_are_prefixes_followed_by_a_byte_below_slash() {
        let names = walked(&["notes-old.md", "notes.md", "a b.md", "zeta"]);
        assert_eq!(
            displaced_folder_candidates(&names, None),
            ["a", "a b", "notes", "notes-old"]
        );
    }

    #[test]
    fn walked_names_and_names_up_to_the_cursor_are_not_candidates() {
        assert!(displaced_folder_candidates(&walked(&["notes", "notes.md"]), None).is_empty());
        let names = walked(&["notes-old.md", "notes.md", "a b.md"]);
        assert_eq!(
            displaced_folder_candidates(&names, Some("notes")),
            ["notes-old"]
        );
    }
}
