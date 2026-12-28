//! The last ACL of a deleted file: the one that governed it when it was deleted, its own or that
//! of the carrier it inherited from. A restore gives the file back to nobody else
//! (`docs/specs/2026-12-27-restore-keeps-acl-and-file-removal.md`).

use std::collections::{HashMap, HashSet};

use mindmount_proto::api::{AclEntry, PrincipalType};
use mindmount_proto::ids::{CarrierId, ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use sqlx::PgConnection;

use crate::error::{AppResult, DbContext};
use crate::store::history::delete_carriers;
use crate::store::ids::TenantId;
use crate::store::node::NodeRow;

/// The entries of each carrier among `$2`: those it has while it is a carrier, else those of the
/// newest `acl` row that gave it some. A row that takes an ACL away names the carrier above, so
/// only rows whose carrier is the node itself count. `NULL` when the log has none.
///
/// `OFFSET 0` keeps the node lookup one primary-key probe per id under any plan.
pub const LAST_ENTRIES_SQL: &str = r#"
SELECT u.id,
       CASE WHEN live.id IS NOT NULL THEN
           (SELECT coalesce(jsonb_agg(jsonb_build_object(
                       'principal_type', e.principal_type, 'principal_id', e.principal_id,
                       'can_read', e.can_read, 'can_write', e.can_write)), '[]'::jsonb)
            FROM acl_entries e WHERE e.tenant_id = $1 AND e.acl_node_id = u.id)
       ELSE
           (SELECT c.context->'acl_entries' FROM changes c
            WHERE c.tenant_id = $1 AND c.node_id = u.id AND c.op = 'acl'
              AND c.acl_node_id = c.node_id
            ORDER BY c.id DESC LIMIT 1)
       END AS entries
FROM unnest($2::uuid[]) AS u(id)
LEFT JOIN LATERAL (
    SELECT n.id FROM nodes n
    WHERE n.tenant_id = $1 AND n.id = u.id AND n.acl_node_id = n.id
    OFFSET 0
) live ON true
"#;

/// The nodes among `$2` that were deleted while they had their own ACL, with where and by which
/// change. One whose ACL an admin took away first does not count: its last row is a `policy` row
/// when the anchor went with the ACL, or a `delete` row that names the carrier above. A `purge` row may name a node at another path, so it does not count.
pub const DELETED_FOLDERS_SQL: &str = r#"
SELECT u.id, last.path, last.id AS change_id
FROM unnest($2::uuid[]) AS u(id)
CROSS JOIN LATERAL (
    SELECT c.id, c.path, c.op, c.acl_node_id FROM changes c
    WHERE c.tenant_id = $1 AND c.node_id = u.id AND c.op <> 'purge'
    ORDER BY c.id DESC LIMIT 1
) last
WHERE last.op = 'delete' AND last.acl_node_id = u.id
  AND NOT EXISTS (SELECT 1 FROM nodes n WHERE n.tenant_id = $1 AND n.id = u.id)
"#;

/// The carriers of the files among `$2` that exist.
pub const CURRENT_CARRIERS_SQL: &str =
    "SELECT id, acl_node_id FROM nodes WHERE tenant_id = $1 AND id = ANY($2)";

/// The last ACLs of the files a restore brings back; for a file that still exists, the current.
#[derive(Default)]
pub(super) struct LastAcls {
    /// Each file's carrier when it was deleted: the file itself when it had its own ACL.
    carriers: HashMap<NodeId, CarrierId>,
    entries: HashMap<CarrierId, Vec<AclEntry>>,
}

impl LastAcls {
    /// The carriers of `files`: of one that still exists (this restore may be about to delete it),
    /// the one it has now; of the others, the one the change log names.
    pub(super) async fn of(
        conn: &mut PgConnection,
        tenant: TenantId,
        files: &[NodeId],
    ) -> AppResult<Self> {
        if files.is_empty() {
            return Ok(Self::default());
        }
        let current: Vec<(NodeId, CarrierId)> = sqlx::query_as(CURRENT_CARRIERS_SQL)
            .bind(tenant)
            .bind(files)
            .fetch_all(&mut *conn)
            .await
            .db("current_carriers")?;
        let mut carriers: HashMap<NodeId, CarrierId> = current.into_iter().collect();
        let gone: Vec<NodeId> = files
            .iter()
            .copied()
            .filter(|file| !carriers.contains_key(file))
            .collect();
        for (file, carrier, _) in delete_carriers(conn, tenant, &gone).await? {
            carriers.insert(file, carrier);
        }
        Ok(Self {
            carriers,
            entries: HashMap::new(),
        })
    }

    /// The carrier `file` inherited from; `None` when it had its own ACL.
    pub(super) fn inherited_from(&self, file: NodeId) -> Option<CarrierId> {
        let carrier = self.carrier(file);
        (carrier != file.as_carrier()).then_some(carrier)
    }

    /// A file whose delete is not in the log counts as its own carrier, which has no entries:
    /// admins only.
    fn carrier(&self, file: NodeId) -> CarrierId {
        self.carriers
            .get(&file)
            .copied()
            .unwrap_or_else(|| file.as_carrier())
    }

    /// Reads the entries needed to place each file under the carrier beside it, and those of
    /// `folders`. A file that lands under the carrier it had needs none.
    pub(super) async fn load_entries(
        &mut self,
        conn: &mut PgConnection,
        tenant: TenantId,
        placed: impl IntoIterator<Item = (NodeId, CarrierId)>,
        folders: impl IntoIterator<Item = CarrierId>,
    ) -> AppResult<()> {
        let mut needed: HashSet<CarrierId> = folders.into_iter().collect();
        for (file, above) in placed {
            let last = self.carrier(file);
            if last != above {
                needed.extend([last, above]);
            }
        }
        if needed.is_empty() {
            return Ok(());
        }
        let ids: Vec<CarrierId> = needed.into_iter().collect();
        let rows: Vec<(CarrierId, Option<serde_json::Value>)> = sqlx::query_as(LAST_ENTRIES_SQL)
            .bind(tenant)
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await
            .db("last_entries")?;
        self.entries = rows
            .into_iter()
            .map(|(carrier, entries)| (carrier, decoded(carrier, entries)))
            .collect();
        Ok(())
    }

    pub(super) fn entries(&self, carrier: CarrierId) -> &[AclEntry] {
        self.entries.get(&carrier).map_or(&[], Vec::as_slice)
    }

    /// Whether `carrier` gives someone access to `file` that its last ACL did not.
    pub(super) fn opens(&self, file: NodeId, carrier: CarrierId) -> bool {
        let last = self.carrier(file);
        last != carrier && !grants_no_more(self.entries(carrier), self.entries(last))
    }

    /// The ACL of its own that `file` comes back with under the carrier `above`: the one it had,
    /// or a copy of the one it inherited when `above` would open it. `None`: it inherits.
    pub(super) fn own_acl(&self, file: NodeId, above: CarrierId) -> Option<&[AclEntry]> {
        let last = self.carrier(file);
        (last == file.as_carrier() || self.opens(file, above)).then(|| self.entries(last))
    }
}

fn decoded(carrier: CarrierId, entries: Option<serde_json::Value>) -> Vec<AclEntry> {
    entries
        .and_then(|entries| serde_json::from_value(entries).ok())
        .unwrap_or_else(|| {
            tracing::warn!(%carrier, "the change log has no ACL entries for a carrier; admins only");
            Vec::new()
        })
}

/// Whether `acl` grants nothing `last` did not: each entry of it is covered by one of `last`, for
/// the same principal or the whole tenant, with at least the same rights. A principal who had
/// access only through another entry (a user through a group) counts as new: the log does not say
/// who was in which group.
fn grants_no_more(acl: &[AclEntry], last: &[AclEntry]) -> bool {
    acl.iter().all(|entry| {
        let covers = |had: &AclEntry| {
            let same = had.principal_type == entry.principal_type
                && had.principal_id == entry.principal_id;
            (same || had.principal_type == PrincipalType::Tenant)
                && (had.can_read || !entry.can_read)
                && (had.can_write || !entry.can_write)
        };
        last.iter().any(covers)
    })
}

/// A folder with its own ACL that was deleted.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub(super) struct DeletedFolder {
    pub id: CarrierId,
    pub path: FsPath,
    pub change_id: ChangeId,
}

/// The carriers among `carriers` that were deleted.
pub(super) async fn deleted_folders(
    conn: &mut PgConnection,
    tenant: TenantId,
    carriers: &[CarrierId],
) -> AppResult<Vec<DeletedFolder>> {
    if carriers.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as(DELETED_FOLDERS_SQL)
        .bind(tenant)
        .bind(carriers)
        .fetch_all(&mut *conn)
        .await
        .db("deleted_folders")
}

/// The folders of `deleted` that a restore of `folder` brings back with their ACL: those at or
/// below it that governed a file of `returning` (its path and that carrier) coming back below
/// them, unless their path is taken or a node of `staying` below it would change carrier. Of two
/// at one path, the later one.
pub(super) fn folders_to_return(
    folder: &FsPath,
    mut deleted: Vec<DeletedFolder>,
    returning: &[(&FsPath, CarrierId)],
    staying: &[&NodeRow],
) -> Vec<DeletedFolder> {
    let below =
        |path: &FsPath, above: &FsPath| path != above && path.is_same_or_descendant_of(above);
    deleted.retain(|gone| {
        let governed = returning
            .iter()
            .any(|(path, carrier)| *carrier == gone.id && below(path, &gone.path));
        let taken = staying.iter().any(|node| node.path == gone.path);
        let inside: Vec<&&NodeRow> = staying
            .iter()
            .filter(|node| below(&node.path, &gone.path))
            .collect();
        let carriers_inside: HashSet<CarrierId> = inside
            .iter()
            .filter(|node| node.is_carrier())
            .map(|node| node.carrier_id)
            .collect();
        gone.path.is_same_or_descendant_of(folder)
            && governed
            && !taken
            && inside
                .iter()
                .all(|node| carriers_inside.contains(&node.carrier_id))
    });
    deleted.sort_by(|a, b| (&a.path, b.change_id).cmp(&(&b.path, a.change_id)));
    deleted.dedup_by(|later, first| later.path == first.path);
    deleted
}

#[cfg(test)]
mod tests {
    use mindmount_proto::types::NodeKind;

    use super::*;
    use crate::store::node::test_node;

    fn entry(kind: PrincipalType, id: &str, can_write: bool) -> AclEntry {
        AclEntry {
            principal_type: kind,
            principal_id: id.into(),
            can_read: true,
            can_write,
        }
    }

    #[test]
    fn an_acl_grants_no_more_only_when_each_entry_was_covered() {
        let alice_reads = entry(PrincipalType::User, "alice", false);
        let alice_writes = entry(PrincipalType::User, "alice", true);
        let bob_reads = entry(PrincipalType::User, "bob", false);
        let alice_group = entry(PrincipalType::Group, "alice", false);
        let all_read = entry(PrincipalType::Tenant, "*", false);
        let cases = [
            (vec![], vec![], true),
            (vec![], vec![&alice_reads], true),
            (vec![&alice_reads], vec![], false),
            (vec![&alice_reads], vec![&alice_writes], true),
            (vec![&alice_writes], vec![&alice_reads], false),
            (vec![&alice_reads, &bob_reads], vec![&alice_reads], false),
            (vec![&alice_group], vec![&alice_reads], false),
            (vec![&alice_reads, &alice_group], vec![&all_read], true),
            (vec![&alice_writes], vec![&all_read], false),
            (vec![&all_read], vec![&alice_reads], false),
        ];
        for (acl, last, expected) in cases {
            let owned = |list: &[&AclEntry]| list.iter().copied().cloned().collect::<Vec<_>>();
            let answer = grants_no_more(&owned(&acl), &owned(&last));
            assert_eq!(answer, expected, "{acl:?} after {last:?}");
        }
    }

    fn path(path: &str) -> FsPath {
        FsPath::parse(path).unwrap()
    }

    fn deleted(at: &str, change: i64) -> DeletedFolder {
        DeletedFolder {
            id: NodeId::new_v4().as_carrier(),
            path: path(at),
            change_id: ChangeId::new(change),
        }
    }

    /// The paths that return under `/w` when each of `gone` governed the file `returning`.
    fn returned(gone: &[DeletedFolder], returning: &str, staying: &[&NodeRow]) -> Vec<ChangeId> {
        let file = path(returning);
        let governed: Vec<_> = gone.iter().map(|folder| (&file, folder.id)).collect();
        folders_to_return(&path("/w"), gone.to_vec(), &governed, staying)
            .into_iter()
            .map(|folder| folder.change_id)
            .collect()
    }

    #[test]
    fn a_folder_returns_only_for_a_file_below_it_inside_the_restored_folder() {
        assert_eq!(
            returned(&[deleted("/w/p", 1)], "/w/p/f", &[]),
            [ChangeId::new(1)]
        );
        assert_eq!(
            returned(&[deleted("/w", 1)], "/w/f", &[]),
            [ChangeId::new(1)]
        );
        assert_eq!(returned(&[deleted("/w/p", 1)], "/w/f", &[]), []);
        assert_eq!(returned(&[deleted("/w/p", 1)], "/w/p", &[]), []);
        assert_eq!(returned(&[deleted("/", 1)], "/w/f", &[]), []);
    }

    #[test]
    fn the_later_of_two_folders_at_one_path_returns() {
        let gone = [deleted("/w/p", 5), deleted("/w/p", 9), deleted("/w/p", 7)];
        assert_eq!(returned(&gone, "/w/p/f", &[]), [ChangeId::new(9)]);
    }

    #[test]
    fn a_folder_stays_away_where_a_node_holds_its_path_or_would_change_carrier() {
        let above = NodeId::new_v4().as_carrier();
        let at_path = test_node("/w/p", NodeKind::Dir, above);
        let inherits = test_node("/w/p/n", NodeKind::File, above);
        let beside = test_node("/w/q", NodeKind::File, above);
        let mut own = test_node("/w/p/own", NodeKind::Dir, above);
        own.carrier_id = own.id.as_carrier();
        let under_own = test_node("/w/p/own/n", NodeKind::File, own.carrier_id);

        let gone = [deleted("/w/p", 1)];
        assert_eq!(returned(&gone, "/w/p/f", &[&at_path]), []);
        assert_eq!(returned(&gone, "/w/p/f", &[&own, &inherits]), []);
        let kept = [&beside, &own, &under_own];
        assert_eq!(returned(&gone, "/w/p/f", &kept), [ChangeId::new(1)]);
    }
}
