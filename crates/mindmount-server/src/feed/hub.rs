//! The instance's folder subscriptions (spec Design §3, "Subscribe"): which connection holds
//! which folders, and each connection's tenant and caller. It lives only in the instance's
//! memory; a connection that reconnects to another instance subscribes there again.

use std::collections::{BTreeMap, HashMap, HashSet};

use mindmount_proto::ids::CarrierId;
use mindmount_proto::path::FsPath;

use crate::auth::Caller;
use crate::store::ids::TenantId;

/// One feed websocket on this instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConnectionId(pub u64);

#[derive(Debug)]
struct Connection {
    tenant: TenantId,
    /// The whole caller, not its principal: lines are grouped by the whole caller, so an
    /// admin token's answer never reaches a non-admin token of the same principal.
    caller: Caller,
    folders: HashSet<FsPath>,
    /// Each confirmed folder's carrier when the subscribe confirmed it: the carrier the
    /// caller's view of the folder came through (`Hub::seen_carrier`).
    seen: HashMap<FsPath, CarrierId>,
}

#[derive(Debug, Default)]
pub struct Hub {
    connections: HashMap<ConnectionId, Connection>,
    /// Each tenant's subscribed folders and their connections. In path order, so the folders
    /// at or below a path are one range. A tenant or folder with no subscriber is removed, so
    /// a tenant here has at least one subscription.
    folders: HashMap<TenantId, BTreeMap<FsPath, Vec<ConnectionId>>>,
}

impl Hub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Called once per connection, before its first subscribe.
    pub fn register(&mut self, conn: ConnectionId, tenant: TenantId, caller: Caller) {
        let connection = Connection {
            tenant,
            caller,
            folders: HashSet::new(),
            seen: HashMap::new(),
        };
        self.connections.insert(conn, connection);
    }

    /// Adds `folders` to the connection's subscriptions; a folder it holds already is kept
    /// once. A connection that is not registered is ignored.
    pub fn subscribe(&mut self, conn: ConnectionId, folders: &[FsPath]) {
        let Some(connection) = self.connections.get_mut(&conn) else {
            return;
        };
        let tenant_folders = self.folders.entry(connection.tenant).or_default();
        for folder in folders {
            if connection.folders.insert(folder.clone()) {
                tenant_folders.entry(folder.clone()).or_default().push(conn);
            }
        }
        if tenant_folders.is_empty() {
            self.folders.remove(&connection.tenant);
        }
    }

    /// Removes `folders` from the connection's subscriptions; a folder it does not hold is
    /// ignored.
    pub fn unsubscribe(&mut self, conn: ConnectionId, folders: &[FsPath]) {
        let Some(connection) = self.connections.get_mut(&conn) else {
            return;
        };
        for folder in folders {
            connection.seen.remove(folder);
            if connection.folders.remove(folder) {
                remove_subscriber(&mut self.folders, connection.tenant, folder, conn);
            }
        }
    }

    /// Records that a subscribe confirmed `folder`, held by the connection, when its carrier
    /// was `carrier`. Taken again at every confirmation.
    pub fn record_seen(&mut self, conn: ConnectionId, folder: &FsPath, carrier: CarrierId) {
        if let Some(connection) = self.connections.get_mut(&conn)
            && connection.folders.contains(folder)
        {
            connection.seen.insert(folder.clone(), carrier);
        }
    }

    /// The carrier `folder` had when a subscribe of the connection last confirmed it. While
    /// the connection holds the folder this stays its carrier: a change of it writes a row at
    /// or above the folder naming it, which ends the subscription.
    pub fn seen_carrier(&self, conn: ConnectionId, folder: &FsPath) -> Option<CarrierId> {
        self.connections.get(&conn)?.seen.get(folder).copied()
    }

    /// Removes every subscription of the connection; it stays registered.
    pub fn unsubscribe_all(&mut self, conn: ConnectionId) {
        let held = self.folders_of(conn);
        self.unsubscribe(conn, &held);
    }

    /// Forgets the connection and all its subscriptions.
    pub fn drop_connection(&mut self, conn: ConnectionId) {
        let Some(connection) = self.connections.remove(&conn) else {
            return;
        };
        for folder in &connection.folders {
            remove_subscriber(&mut self.folders, connection.tenant, folder, conn);
        }
    }

    /// No connection holds a subscription: the check task has nothing to do.
    pub fn is_empty(&self) -> bool {
        self.folders.is_empty()
    }

    /// The connections subscribed to `folder` in `tenant`.
    pub fn subscribers(&self, tenant: TenantId, folder: &FsPath) -> &[ConnectionId] {
        self.folders
            .get(&tenant)
            .and_then(|folders| folders.get(folder))
            .map_or(&[], Vec::as_slice)
    }

    pub fn is_subscribed(&self, tenant: TenantId, folder: &FsPath) -> bool {
        !self.subscribers(tenant, folder).is_empty()
    }

    /// Whether any connection of `tenant` holds a subscription.
    pub fn has_tenant(&self, tenant: TenantId) -> bool {
        self.folders.contains_key(&tenant)
    }

    /// The subscribed folders of `tenant` at or below `path`, with their connections.
    pub fn folders_at_or_below<'a>(
        &'a self,
        tenant: TenantId,
        path: &FsPath,
    ) -> impl Iterator<Item = (&'a FsPath, &'a [ConnectionId])> + use<'a> {
        // Byte order puts a folder's descendants right after it, mixed only with siblings
        // that extend its last name (`/a!x`, `/a.b`), and before `upper` (`/a0`).
        let (_, upper) = path.descendant_bounds();
        let path = path.clone();
        self.folders
            .get(&tenant)
            .map(|folders| folders.range(path.clone()..))
            .into_iter()
            .flatten()
            .take_while(move |(folder, _)| folder.as_str() < upper.as_str())
            .filter(move |(folder, _)| folder.is_same_or_descendant_of(&path))
            .map(|(folder, conns)| (folder, conns.as_slice()))
    }

    /// The tenant and caller of a registered connection.
    pub fn connection(&self, conn: ConnectionId) -> Option<(TenantId, &Caller)> {
        self.connections
            .get(&conn)
            .map(|connection| (connection.tenant, &connection.caller))
    }

    /// Whether the connection holds a subscription of `folder`.
    pub fn holds(&self, conn: ConnectionId, folder: &FsPath) -> bool {
        self.connections
            .get(&conn)
            .is_some_and(|connection| connection.folders.contains(folder))
    }

    /// The folders the connection holds, in no order.
    pub fn folders_of(&self, conn: ConnectionId) -> Vec<FsPath> {
        self.connections
            .get(&conn)
            .map(|connection| connection.folders.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The connections of `caller` in `tenant`.
    pub fn connections_of(&self, tenant: TenantId, caller: &Caller) -> Vec<ConnectionId> {
        let mut conns: Vec<ConnectionId> = self
            .connections
            .iter()
            .filter(|(_, connection)| connection.tenant == tenant && connection.caller == *caller)
            .map(|(conn, _)| *conn)
            .collect();
        conns.sort_unstable();
        conns
    }

    pub fn connection_count(&self) -> usize {
        self.connections.len()
    }

    /// Subscriptions over all connections: a folder held by two connections counts twice.
    pub fn subscription_count(&self) -> usize {
        self.connections
            .values()
            .map(|connection| connection.folders.len())
            .sum()
    }

    /// The caller a registered connection authenticated as.
    ///
    /// # Panics
    /// When `conn` is not registered: every id the hub hands out is.
    pub fn caller(&self, conn: ConnectionId) -> &Caller {
        &self.connections[&conn].caller
    }
}

fn remove_subscriber(
    folders: &mut HashMap<TenantId, BTreeMap<FsPath, Vec<ConnectionId>>>,
    tenant: TenantId,
    folder: &FsPath,
    conn: ConnectionId,
) {
    let Some(tenant_folders) = folders.get_mut(&tenant) else {
        return;
    };
    if let Some(conns) = tenant_folders.get_mut(folder) {
        conns.retain(|held| *held != conn);
        if conns.is_empty() {
            tenant_folders.remove(folder);
        }
    }
    if tenant_folders.is_empty() {
        folders.remove(&tenant);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Scopes;

    fn path(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn caller(principal: &str) -> Caller {
        Caller {
            principal: principal.to_owned(),
            groups: Vec::new(),
            scopes: Scopes::parse("fs:read"),
            paths: None,
        }
    }

    const A: ConnectionId = ConnectionId(1);
    const B: ConnectionId = ConnectionId(2);

    #[test]
    fn a_subscribed_folder_lists_its_connections_once_each() {
        let tenant = TenantId::new_v4();
        let mut hub = Hub::new();
        hub.register(A, tenant, caller("alice"));
        hub.register(B, tenant, caller("bob"));
        hub.subscribe(A, &[path("/p"), path("/p")]);
        hub.subscribe(B, &[path("/p")]);
        hub.subscribe(A, &[path("/p")]);

        assert_eq!(hub.subscribers(tenant, &path("/p")), &[A, B]);
        assert!(hub.subscribers(tenant, &path("/q")).is_empty());
        assert!(hub.subscribers(TenantId::new_v4(), &path("/p")).is_empty());
        assert_eq!(hub.caller(B).principal, "bob");
        assert!(!hub.is_empty());
        assert!(hub.has_tenant(tenant));
    }

    #[test]
    fn unsubscribe_and_drop_connection_remove_subscriptions_and_empty_the_hub() {
        let tenant = TenantId::new_v4();
        let mut hub = Hub::new();
        hub.register(A, tenant, caller("alice"));
        hub.register(B, tenant, caller("bob"));
        hub.subscribe(A, &[path("/p"), path("/q")]);
        hub.subscribe(B, &[path("/p")]);

        hub.unsubscribe(A, &[path("/p"), path("/never")]);
        assert_eq!(hub.subscribers(tenant, &path("/p")), &[B]);

        hub.drop_connection(B);
        assert!(hub.subscribers(tenant, &path("/p")).is_empty());
        assert!(!hub.is_empty());

        hub.unsubscribe(A, &[path("/q")]);
        assert!(hub.is_empty());
        assert!(!hub.has_tenant(tenant));
    }

    #[test]
    fn a_registered_connection_without_subscriptions_leaves_the_hub_empty() {
        let mut hub = Hub::new();
        hub.register(A, TenantId::new_v4(), caller("alice"));
        assert!(hub.is_empty());
    }

    #[test]
    fn folders_at_or_below_skip_siblings_that_share_a_prefix() {
        let tenant = TenantId::new_v4();
        let mut hub = Hub::new();
        hub.register(A, tenant, caller("alice"));
        hub.subscribe(
            A,
            &[
                path("/a"),
                path("/a!x"),
                path("/a/b"),
                path("/a/b/c"),
                path("/a0"),
                path("/b"),
            ],
        );

        let below_a: Vec<&FsPath> = hub
            .folders_at_or_below(tenant, &path("/a"))
            .map(|(folder, _)| folder)
            .collect();
        assert_eq!(below_a, [&path("/a"), &path("/a/b"), &path("/a/b/c")]);

        let below_root = hub.folders_at_or_below(tenant, &FsPath::root()).count();
        assert_eq!(below_root, 6);
    }
}
