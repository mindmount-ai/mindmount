//! Rows to subscribed folders (spec Design §3, check task steps 3 and 4; decisions 2, 4, 6
//! and 14). Pure: it reads the hub and the rows and says what each tenant's subscriptions
//! get. Filtering by carriers and building lines come after, under the tenant's row-level
//! security.

use std::collections::{HashMap, HashSet};

use mindmount_proto::feed::EndReason;
use mindmount_proto::ids::CarrierId;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::ChangeOp;

use crate::feed::hub::{ConnectionId, Hub};
use crate::feed::rows::FeedRow;
use crate::store::ids::TenantId;

/// What one check's rows give each tenant that has subscriptions on this instance.
#[derive(Debug, Default)]
pub struct Matched {
    pub per_tenant: HashMap<TenantId, TenantMatches>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TenantMatches {
    /// Subscriptions that end, each once, in row order: every confirmed subscription at or
    /// below an access row's path or a link row's paths (decision 6). A subscribe confirms
    /// only folders the caller can see, so the path named is one the caller already knows.
    pub endings: Vec<(ConnectionId, FsPath, EndReason)>,
    /// Subscribed folders to list again, each once: after an access row or any `policy` row
    /// (its parent and every subscribed folder above), or after a row at the folder's own
    /// path.
    pub relists: Vec<FsPath>,
    /// Subscribed folders to list again only for a caller that can read the carrier: above a
    /// `policy` row that changed no carrier (a history policy, an anchor made or removed with
    /// its carrier unchanged). A caller that cannot read that carrier must not learn that
    /// something it cannot see changed below its folder. Each (folder, carrier) once.
    pub guarded_relists: Vec<(FsPath, CarrierId)>,
    /// Paths to filter by carriers and stat, in row order. One (folder, path) can repeat: once
    /// per side and once per distinct set of carriers, since each row's carriers decide alone
    /// whether a token may see it. The consumer dedupes by (folder, path) after the carrier
    /// and token-path filter, before the stat and before counting the 100 lines of a folder.
    pub candidates: Vec<Candidate>,
}

/// A path a subscribed folder may get a line about, if the token passes the row's carriers.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Candidate {
    pub path: FsPath,
    pub folder: FsPath,
    pub side: Side,
    pub row: RowCarriers,
}

/// Which of the row's paths the candidate comes from; each side has its own carrier rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    /// The row's `path`: readable when its carrier and the node's current carrier are.
    New,
    /// The row's `old_path`: readable when its old carrier is.
    Old,
}

/// The carriers the `GET /v1/changes` rule reads (`store/history.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RowCarriers {
    pub carrier: CarrierId,
    pub old_carrier: Option<CarrierId>,
    /// `None` when the node is gone.
    pub current_carrier: Option<CarrierId>,
}

impl TenantMatches {
    fn is_empty(&self) -> bool {
        self.endings.is_empty()
            && self.relists.is_empty()
            && self.guarded_relists.is_empty()
            && self.candidates.is_empty()
    }
}

impl RowCarriers {
    fn of(row: &FeedRow) -> Self {
        Self {
            carrier: row.carrier,
            old_carrier: row.old_carrier,
            current_carrier: row.current_carrier,
        }
    }
}

/// Each tenant's endings, relists and candidates for one check's rows. Rows of a tenant with
/// no subscription on this instance are dropped, and so is a tenant whose rows touch none.
pub fn match_rows(hub: &Hub, rows: &[FeedRow]) -> Matched {
    let mut rows_by_tenant: HashMap<TenantId, Vec<&FeedRow>> = HashMap::new();
    for row in rows.iter().filter(|row| hub.has_tenant(row.tenant)) {
        rows_by_tenant.entry(row.tenant).or_default().push(row);
    }
    let per_tenant = rows_by_tenant
        .into_iter()
        .map(|(tenant, rows)| (tenant, match_tenant(hub, tenant, &rows)))
        .filter(|(_, matches)| !matches.is_empty())
        .collect();
    Matched { per_tenant }
}

/// Endings first (check task step 3), then candidates and relists (step 4). An ending is one
/// connection's: the folder keeps its candidates and relists for other connections, and
/// `feed::lines` gives the ended connection nothing else on that folder from this check.
fn match_tenant(hub: &Hub, tenant: TenantId, rows: &[&FeedRow]) -> TenantMatches {
    let mut matcher = TenantMatcher {
        hub,
        tenant,
        matches: TenantMatches::default(),
        ended: HashSet::new(),
        relisted: HashSet::new(),
        candidates: HashSet::new(),
    };
    for row in rows {
        matcher.end_subscriptions(row);
    }
    for row in rows {
        matcher.match_paths(row);
    }
    matcher.matches
}

struct TenantMatcher<'a> {
    hub: &'a Hub,
    tenant: TenantId,
    matches: TenantMatches,
    ended: HashSet<(ConnectionId, FsPath)>,
    relisted: HashSet<FsPath>,
    candidates: HashSet<Candidate>,
}

impl TenantMatcher<'_> {
    fn end_subscriptions(&mut self, row: &FeedRow) {
        if row.is_link_row() {
            // A link reaching a subscribed path in any way makes its physical paths wrong.
            self.end_at_or_below(&row.path, EndReason::Link);
            if let Some(old_path) = &row.old_path {
                self.end_at_or_below(old_path, EndReason::Link);
            }
        }
        if is_access_row(row) {
            self.end_at_or_below(&row.path, EndReason::AccessChanged);
            // The access change also changes answers above it: the anchor's own entry, the
            // write bit, and whether an implicit folder above is visible.
            self.relist_ancestors(&row.path);
        } else if removes_an_acl(row) {
            self.relist_ancestors(&row.path);
        } else if row.op == ChangeOp::Policy {
            // An anchor made or removed with no carrier change writes only this row, no
            // `create` or `delete`, and policy rows give no content lines: the folders above
            // learn of the entry by listing again, if they can read its carrier.
            for folder in row.path.ancestors() {
                self.relist_guarded(folder, row.carrier);
            }
        }
    }

    fn relist_ancestors(&mut self, path: &FsPath) {
        for folder in path.ancestors() {
            self.relist(folder);
        }
    }

    fn end_at_or_below(&mut self, path: &FsPath, reason: EndReason) {
        for (folder, conns) in self.hub.folders_at_or_below(self.tenant, path) {
            for &conn in conns {
                if self.ended.insert((conn, folder.clone())) {
                    self.matches.endings.push((conn, folder.clone(), reason));
                }
            }
        }
    }

    fn match_paths(&mut self, row: &FeedRow) {
        if gives_no_candidates(row.op) {
            // An anchor created or removed without a carrier change still changes the
            // folder at its own path: for a `policy` row that changed no carrier, only for a
            // caller that can read its carrier, as for the folders above. A purge removes
            // history only and changes no listing: no relist at all.
            match row.op {
                ChangeOp::Purge => {}
                ChangeOp::Policy if !is_access_row(row) => {
                    self.relist_guarded(row.path.clone(), row.carrier);
                }
                _ => self.relist(row.path.clone()),
            }
            return;
        }
        let carriers = RowCarriers::of(row);
        let reaches_ancestors = can_add_or_remove_a_child(row.op);
        self.match_path(&row.path, Side::New, carriers, reaches_ancestors);
        if let Some(old_path) = &row.old_path {
            self.match_path(old_path, Side::Old, carriers, reaches_ancestors);
        }
    }

    /// `path`'s parent gets `path`; with `reaches_ancestors`, each subscribed folder above
    /// the parent gets its child on the way down to `path`.
    fn match_path(&mut self, path: &FsPath, side: Side, row: RowCarriers, reaches_ancestors: bool) {
        self.relist(path.clone());
        let chain = path.ancestors_and_self();
        let parent_at = chain.len().saturating_sub(2);
        for (at, pair) in chain.windows(2).enumerate() {
            let [folder, child] = pair else { continue };
            if at == parent_at || reaches_ancestors {
                self.candidate(Candidate {
                    path: child.clone(),
                    folder: folder.clone(),
                    side,
                    row,
                });
            }
        }
    }

    /// Kept once per (folder, child, side, carriers): the carrier filter runs per row, so a
    /// child repeated under other carriers may pass for a token the first one failed.
    fn candidate(&mut self, candidate: Candidate) {
        if !self.is_open(&candidate.folder) || self.candidates.contains(&candidate) {
            return;
        }
        self.candidates.insert(candidate.clone());
        self.matches.candidates.push(candidate);
    }

    /// A relist of `folder` for callers that can read `carrier` only.
    fn relist_guarded(&mut self, folder: FsPath, carrier: CarrierId) {
        if !self.is_open(&folder) {
            return;
        }
        let guarded = (folder, carrier);
        if !self.matches.guarded_relists.contains(&guarded) {
            self.matches.guarded_relists.push(guarded);
        }
    }

    fn relist(&mut self, folder: FsPath) {
        if !self.is_open(&folder) || self.relisted.contains(&folder) {
            return;
        }
        self.relisted.insert(folder.clone());
        self.matches.relists.push(folder);
    }

    /// Subscribed in this tenant.
    fn is_open(&self, folder: &FsPath) -> bool {
        self.hub.is_subscribed(self.tenant, folder)
    }
}

/// A row that changes which carriers govern a subtree: a grant or revoke, or an anchor
/// removed with its carrier. A `policy` row with no old carrier set a policy and kept the
/// inherited carrier.
fn is_access_row(row: &FeedRow) -> bool {
    match row.op {
        ChangeOp::Acl => true,
        ChangeOp::Policy => row.old_carrier.is_some_and(|old| old != row.carrier),
        _ => false,
    }
}

/// The delete of a node with its own ACL. Its entries went with it, so the carrier filter
/// passes its line to admins only: the folders above learn of the delete by listing again,
/// which names nothing.
fn removes_an_acl(row: &FeedRow) -> bool {
    row.op == ChangeOp::Delete && row.carrier == row.node_id.as_carrier()
}

/// Admin rows: they change no entry a line could carry.
fn gives_no_candidates(op: ChangeOp) -> bool {
    matches!(op, ChangeOp::Acl | ChangeOp::Policy | ChangeOp::Purge)
}

/// Rows that can make a child appear or vanish in a folder above the row's parent. A content
/// write deep below changes no implicit folder's entry, so it reaches only the parent.
///
/// No wildcard arm, so a new `ChangeOp` does not compile until someone classifies it here: a
/// forgotten operation that adds entries would leave subscribed folders above the parent with a
/// stale listing.
fn can_add_or_remove_a_child(op: ChangeOp) -> bool {
    match op {
        ChangeOp::Create
        | ChangeOp::Delete
        | ChangeOp::Move
        | ChangeOp::Restore
        | ChangeOp::Link
        | ChangeOp::Unlink => true,
        ChangeOp::Write | ChangeOp::Edit | ChangeOp::Metadata => false,
        // Admin rows never get here: `gives_no_candidates` answers them first.
        ChangeOp::Acl | ChangeOp::Policy | ChangeOp::Purge => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{Caller, Scopes};
    use mindmount_proto::ids::NodeId;

    fn path(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    const A: ConnectionId = ConnectionId(1);
    const B: ConnectionId = ConnectionId(2);

    fn caller() -> Caller {
        Caller {
            principal: "agent".to_owned(),
            groups: Vec::new(),
            scopes: Scopes::parse("fs:read"),
            paths: None,
        }
    }

    /// A hub where connection `A` of `tenant` holds `folders`.
    /// A hub where connection `A` of `tenant` holds `folders`.
    fn hub_with(tenant: TenantId, folders: &[&str]) -> Hub {
        let mut hub = Hub::new();
        hub.register(A, tenant, caller());
        subscribe(&mut hub, A, folders);
        hub
    }

    fn subscribe(hub: &mut Hub, conn: ConnectionId, folders: &[&str]) {
        let folders: Vec<FsPath> = folders.iter().map(|f| path(f)).collect();
        hub.subscribe(conn, &folders);
    }

    struct RowBuilder(FeedRow);

    fn row(tenant: TenantId, op: ChangeOp, at: &str) -> RowBuilder {
        let node = NodeId::new_v4();
        RowBuilder(FeedRow {
            tenant,
            op,
            path: path(at),
            old_path: None,
            node_id: node,
            carrier: node.as_carrier(),
            old_carrier: None,
            current_carrier: Some(node.as_carrier()),
            is_link: Some(false),
        })
    }

    impl RowBuilder {
        fn from(mut self, old: &str) -> Self {
            self.0.old_path = Some(path(old));
            self
        }
        fn carrier(mut self, carrier: CarrierId) -> Self {
            self.0.carrier = carrier;
            self.0.current_carrier = Some(carrier);
            self
        }
        fn old_carrier(mut self, carrier: CarrierId) -> Self {
            self.0.old_carrier = Some(carrier);
            self
        }
        fn gone(mut self) -> Self {
            self.0.current_carrier = None;
            self.0.is_link = None;
            self
        }
        fn link(mut self) -> Self {
            self.0.is_link = Some(true);
            self
        }
        fn done(self) -> FeedRow {
            self.0
        }
    }

    fn only(matched: &Matched, tenant: TenantId) -> &TenantMatches {
        assert_eq!(matched.per_tenant.len(), 1, "{matched:?}");
        &matched.per_tenant[&tenant]
    }

    fn candidate_paths(matches: &TenantMatches) -> Vec<(&str, &str, Side)> {
        matches
            .candidates
            .iter()
            .map(|c| (c.folder.as_str(), c.path.as_str(), c.side))
            .collect()
    }

    fn ended(matches: &TenantMatches) -> Vec<(ConnectionId, &str, EndReason)> {
        matches
            .endings
            .iter()
            .map(|(conn, folder, reason)| (*conn, folder.as_str(), *reason))
            .collect()
    }

    fn relisted(matches: &TenantMatches) -> Vec<&str> {
        matches.relists.iter().map(FsPath::as_str).collect()
    }

    #[test]
    fn a_row_goes_to_its_parent_folder_and_old_parent() {
        let tenant = TenantId::new_v4();
        let hub = hub_with(tenant, &["/p", "/q", "/elsewhere"]);
        let written = row(tenant, ChangeOp::Write, "/p/f").done();
        let moved = row(tenant, ChangeOp::Move, "/q/g").from("/p/g").done();

        let matched = match_rows(&hub, &[written.clone(), moved.clone()]);
        let matches = only(&matched, tenant);

        assert_eq!(
            candidate_paths(matches),
            [
                ("/p", "/p/f", Side::New),
                ("/q", "/q/g", Side::New),
                ("/p", "/p/g", Side::Old),
            ]
        );
        assert_eq!(
            matches.candidates[0].row,
            RowCarriers {
                carrier: written.carrier,
                old_carrier: None,
                current_carrier: written.current_carrier,
            }
        );
        assert!(matches.endings.is_empty());
        assert!(matches.relists.is_empty());
    }

    #[test]
    fn an_ancestor_gets_its_child_only_for_create_delete_move_restore_link_unlink() {
        let tenant = TenantId::new_v4();
        let hub = hub_with(tenant, &["/p"]);
        for op in [
            ChangeOp::Create,
            ChangeOp::Delete,
            ChangeOp::Restore,
            ChangeOp::Link,
            ChangeOp::Unlink,
        ] {
            let matched = match_rows(&hub, &[row(tenant, op, "/p/a/b/f").done()]);
            assert_eq!(
                candidate_paths(only(&matched, tenant)),
                [("/p", "/p/a", Side::New)],
                "{op:?}"
            );
        }

        let moved = row(tenant, ChangeOp::Move, "/p/x/f")
            .from("/p/a/b/f")
            .done();
        let matched = match_rows(&hub, &[moved]);
        assert_eq!(
            candidate_paths(only(&matched, tenant)),
            [("/p", "/p/x", Side::New), ("/p", "/p/a", Side::Old)]
        );

        for op in [ChangeOp::Write, ChangeOp::Edit, ChangeOp::Metadata] {
            let matched = match_rows(&hub, &[row(tenant, op, "/p/a/b/f").done()]);
            assert!(matched.per_tenant.is_empty(), "{op:?}: {matched:?}");
        }
    }

    #[test]
    fn a_deleted_node_with_its_own_acl_relists_the_folders_above() {
        let tenant = TenantId::new_v4();
        let hub = hub_with(tenant, &["/", "/p"]);
        let own = row(tenant, ChangeOp::Delete, "/p/f").gone().done();
        assert_eq!(
            only(&match_rows(&hub, &[own]), tenant).relists,
            [path("/"), path("/p")]
        );
        let inherits = row(tenant, ChangeOp::Delete, "/p/f")
            .carrier(NodeId::new_v4().as_carrier())
            .gone()
            .done();
        assert!(
            only(&match_rows(&hub, &[inherits]), tenant)
                .relists
                .is_empty()
        );
    }

    #[test]
    fn one_child_per_folder_per_check() {
        let tenant = TenantId::new_v4();
        let hub = hub_with(tenant, &["/", "/p"]);
        let carrier = NodeId::new_v4().as_carrier();
        let rows: Vec<FeedRow> = ["/p/a/b/f", "/p/a/c/g", "/p/a/h"]
            .into_iter()
            .map(|at| row(tenant, ChangeOp::Create, at).carrier(carrier).done())
            .collect();

        let matched = match_rows(&hub, &rows);
        assert_eq!(
            candidate_paths(only(&matched, tenant)),
            [("/", "/p", Side::New), ("/p", "/p/a", Side::New)]
        );
    }

    /// The carrier filter runs per row, so one child is kept once per distinct set of
    /// carriers: a token that cannot read the first row may read the second.
    #[test]
    fn a_child_is_kept_again_for_a_row_with_other_carriers() {
        let tenant = TenantId::new_v4();
        let hub = hub_with(tenant, &["/p"]);
        let secret = row(tenant, ChangeOp::Create, "/p/a/secret/f").done();
        let open = row(tenant, ChangeOp::Create, "/p/a/open/f").done();

        let matched = match_rows(&hub, &[secret.clone(), open.clone()]);
        let matches = only(&matched, tenant);
        assert_eq!(
            candidate_paths(matches),
            [("/p", "/p/a", Side::New), ("/p", "/p/a", Side::New)]
        );
        assert_eq!(matches.candidates[0].row.carrier, secret.carrier);
        assert_eq!(matches.candidates[1].row.carrier, open.carrier);
    }

    #[test]
    fn a_link_row_ends_subscriptions_at_or_below_its_path_and_old_path() {
        let tenant = TenantId::new_v4();
        let mut hub = hub_with(tenant, &["/p", "/p/l", "/p/l/deep", "/p/lx", "/q/m"]);
        hub.register(B, tenant, caller());
        subscribe(&mut hub, B, &["/p/l"]);

        let link = row(tenant, ChangeOp::Link, "/p/l").link().done();
        let matched = match_rows(&hub, &[link]);
        let matches = only(&matched, tenant);
        assert_eq!(
            ended(matches),
            [
                (A, "/p/l", EndReason::Link),
                (B, "/p/l", EndReason::Link),
                (A, "/p/l/deep", EndReason::Link),
            ]
        );
        assert_eq!(candidate_paths(matches), [("/p", "/p/l", Side::New)]);

        let unlink = row(tenant, ChangeOp::Unlink, "/p/l").gone().done();
        let matched = match_rows(&hub, &[unlink]);
        assert_eq!(ended(only(&matched, tenant)).len(), 3);

        let moved_link = row(tenant, ChangeOp::Move, "/q/m/l")
            .from("/p/l")
            .link()
            .done();
        let matched = match_rows(&hub, &[moved_link]);
        let matches = only(&matched, tenant);
        assert_eq!(
            ended(matches),
            [
                (A, "/p/l", EndReason::Link),
                (B, "/p/l", EndReason::Link),
                (A, "/p/l/deep", EndReason::Link),
            ]
        );
        assert_eq!(
            candidate_paths(matches),
            [("/q/m", "/q/m/l", Side::New), ("/p", "/p/l", Side::Old)]
        );

        let moved_onto_subscription = row(tenant, ChangeOp::Move, "/q/m")
            .from("/elsewhere/l")
            .link()
            .done();
        let matched = match_rows(&hub, &[moved_onto_subscription]);
        assert_eq!(
            ended(only(&matched, tenant)),
            [(A, "/q/m", EndReason::Link)]
        );
    }

    #[test]
    fn an_acl_row_ends_below_and_relists_parent_and_above() {
        let tenant = TenantId::new_v4();
        let mut hub = hub_with(tenant, &["/", "/p", "/p/a", "/p/a/b", "/q"]);
        hub.register(B, tenant, caller());
        subscribe(&mut hub, B, &["/p/a/b"]);

        let acl = row(tenant, ChangeOp::Acl, "/p/a").done();
        let matched = match_rows(&hub, &[acl]);
        let matches = only(&matched, tenant);
        assert_eq!(
            ended(matches),
            [
                (A, "/p/a", EndReason::AccessChanged),
                (A, "/p/a/b", EndReason::AccessChanged),
                (B, "/p/a/b", EndReason::AccessChanged),
            ]
        );
        // `/p/a` too, its own path: the lines drop it for a connection whose `/p/a` ends.
        assert_eq!(relisted(matches), ["/", "/p", "/p/a"]);
        assert!(matches.candidates.is_empty());
    }

    #[test]
    fn a_policy_row_with_a_changed_carrier_does_the_same_and_one_without_relists_above_and_ends_nothing()
     {
        let tenant = TenantId::new_v4();
        let hub = hub_with(tenant, &["/p", "/p/a/b"]);
        let anchor = NodeId::new_v4().as_carrier();
        let parent = NodeId::new_v4().as_carrier();

        let removed = row(tenant, ChangeOp::Policy, "/p/a")
            .carrier(parent)
            .old_carrier(anchor)
            .gone()
            .done();
        let matched = match_rows(&hub, &[removed]);
        let matches = only(&matched, tenant);
        assert_eq!(ended(matches), [(A, "/p/a/b", EndReason::AccessChanged)]);
        assert_eq!(relisted(matches), ["/p"]);
        assert!(matches.candidates.is_empty());

        let same = row(tenant, ChangeOp::Policy, "/p/a")
            .carrier(parent)
            .old_carrier(parent)
            .done();
        let set = row(tenant, ChangeOp::Policy, "/p/a").carrier(parent).done();
        let matched = match_rows(&hub, &[same, set]);
        let matches = only(&matched, tenant);
        assert!(matches.endings.is_empty());
        assert!(relisted(matches).is_empty());
        assert_eq!(guarded(matches), [("/p", parent)], "once for both rows");
        assert!(matches.candidates.is_empty());
    }

    /// An anchor made or removed with no carrier change writes only a `policy` row, so the
    /// folders above learn of the entry appearing or vanishing only by listing again: for a
    /// caller that can read the row's carrier.
    #[test]
    fn a_policy_row_without_a_carrier_change_relists_its_parent_and_above_for_its_readers() {
        let tenant = TenantId::new_v4();
        let hub = hub_with(tenant, &["/", "/p"]);
        let carrier = NodeId::new_v4().as_carrier();

        let created = row(tenant, ChangeOp::Policy, "/p/new")
            .carrier(carrier)
            .done();
        let removed = row(tenant, ChangeOp::Policy, "/p/new")
            .carrier(carrier)
            .old_carrier(carrier)
            .gone()
            .done();
        for policy in [created, removed] {
            let matched = match_rows(&hub, &[policy]);
            let matches = only(&matched, tenant);
            assert!(relisted(matches).is_empty());
            assert_eq!(guarded(matches), [("/", carrier), ("/p", carrier)]);
            assert!(matches.endings.is_empty());
            assert!(matches.candidates.is_empty());
        }
    }

    fn guarded(matches: &TenantMatches) -> Vec<(&str, CarrierId)> {
        matches
            .guarded_relists
            .iter()
            .map(|(folder, carrier)| (folder.as_str(), *carrier))
            .collect()
    }

    #[test]
    fn a_move_within_one_carrier_ends_nothing() {
        let tenant = TenantId::new_v4();
        let hub = hub_with(tenant, &["/p", "/p/a", "/p/a/b"]);
        let carrier = NodeId::new_v4().as_carrier();
        let moved = row(tenant, ChangeOp::Move, "/p/z")
            .from("/p/a")
            .carrier(carrier)
            .old_carrier(carrier)
            .done();

        let matched = match_rows(&hub, &[moved]);
        let matches = only(&matched, tenant);
        assert!(matches.endings.is_empty());
        assert_eq!(
            candidate_paths(matches),
            [("/p", "/p/z", Side::New), ("/p", "/p/a", Side::Old)]
        );
    }

    #[test]
    fn a_row_at_a_subscribed_folders_own_path_relists_it() {
        let tenant = TenantId::new_v4();
        let hub = hub_with(tenant, &["/p/a", "/q/b"]);
        let moved = row(tenant, ChangeOp::Move, "/q/b").from("/p/a").done();
        let created = row(tenant, ChangeOp::Create, "/p/a").done();

        let matched = match_rows(&hub, &[moved, created]);
        let matches = only(&matched, tenant);
        assert_eq!(relisted(matches), ["/q/b", "/p/a"]);
        assert!(matches.candidates.is_empty());
        assert!(matches.endings.is_empty());
    }

    #[test]
    fn acl_policy_and_purge_rows_give_no_candidates() {
        let tenant = TenantId::new_v4();
        let hub = hub_with(tenant, &["/", "/p"]);
        let old = NodeId::new_v4().as_carrier();
        let rows = [
            row(tenant, ChangeOp::Acl, "/p/a/f").done(),
            row(tenant, ChangeOp::Policy, "/p/b")
                .old_carrier(old)
                .done(),
            row(tenant, ChangeOp::Purge, "/p/c/f").done(),
        ];

        let matched = match_rows(&hub, &rows);
        let matches = only(&matched, tenant);
        assert!(matches.candidates.is_empty(), "{matches:?}");
    }

    #[test]
    fn rows_of_tenants_without_subscriptions_are_dropped() {
        let tenant = TenantId::new_v4();
        let other = TenantId::new_v4();
        let hub = hub_with(tenant, &["/p"]);
        let rows = [
            row(other, ChangeOp::Create, "/p/f").done(),
            row(other, ChangeOp::Acl, "/p").done(),
            row(tenant, ChangeOp::Write, "/q/f").done(),
        ];

        let matched = match_rows(&hub, &rows);
        assert!(matched.per_tenant.is_empty(), "{matched:?}");
    }

    /// An ending is one connection's: the folder keeps its candidates and relists, and
    /// `feed::lines` gives the ended connection nothing else on it.
    #[test]
    fn an_ending_folder_keeps_its_candidates_and_relists() {
        let tenant = TenantId::new_v4();
        let hub = hub_with(tenant, &["/p", "/p/a", "/p/a/b"]);
        let rows = [
            row(tenant, ChangeOp::Write, "/p/a/f").done(),
            row(tenant, ChangeOp::Create, "/p/a/b").done(),
            row(tenant, ChangeOp::Acl, "/p/a").done(),
        ];

        let matched = match_rows(&hub, &rows);
        let matches = only(&matched, tenant);
        assert_eq!(
            ended(matches),
            [
                (A, "/p/a", EndReason::AccessChanged),
                (A, "/p/a/b", EndReason::AccessChanged),
            ]
        );
        assert_eq!(relisted(matches), ["/p", "/p/a/b", "/p/a"]);
        assert_eq!(
            candidate_paths(matches),
            [
                ("/p/a", "/p/a/f", Side::New),
                ("/p", "/p/a", Side::New),
                ("/p/a", "/p/a/b", Side::New),
            ]
        );
    }

    /// An access or link row ends every subscription at or below it, whatever the carriers
    /// (decision 6).
    #[test]
    fn a_row_ends_every_subscription_at_or_below_it_whatever_the_carriers() {
        let tenant = TenantId::new_v4();
        let mut hub = hub_with(tenant, &["/p/a", "/q"]);
        hub.register(B, tenant, caller());
        subscribe(&mut hub, B, &["/p/a/b"]);
        let acl = row(tenant, ChangeOp::Acl, "/p").done();
        assert_eq!(
            ended(only(&match_rows(&hub, &[acl]), tenant)),
            [
                (A, "/p/a", EndReason::AccessChanged),
                (B, "/p/a/b", EndReason::AccessChanged),
            ]
        );
        let elsewhere = row(tenant, ChangeOp::Acl, "/r").done();
        let matched = match_rows(&hub, &[elsewhere]);
        assert!(no_endings(&matched, tenant), "{matched:?}");
    }

    fn no_endings(matched: &Matched, tenant: TenantId) -> bool {
        matched
            .per_tenant
            .get(&tenant)
            .is_none_or(|matches| matches.endings.is_empty())
    }
}
