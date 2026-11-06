//! The client's methods for the routes beyond files and search, against a real server.

use crate::common;

use agent_fs_client::{Auth, Client};
use agent_fs_proto::api::{LookupRequest, PrincipalType};
use agent_fs_proto::error::ErrorCode;
use agent_fs_proto::types::NodeKind;
use agent_fs_proto::wire::TreeQuery;
use common::{TestApp, p};

fn root(app: &TestApp) -> Client {
    Client::new(app.base_url.clone(), Auth::open(app.tenant.clone()))
}

/// A non-admin user: open mode gives a principal `fs:read fs:write` by default.
fn user(app: &TestApp, principal: &str) -> Client {
    Client::new(
        app.base_url.clone(),
        Auth::open(app.tenant.clone()).as_principal(principal),
    )
}

#[tokio::test]
async fn tree_walks_the_folder_breadth_first() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    fs.put(&p("/t/a.md"), "a", None).await.unwrap();
    fs.put(&p("/t/sub/b.md"), "b", None).await.unwrap();
    let query = TreeQuery {
        path: "/t".into(),
        depth: None,
        per_dir: None,
        limit: None,
    };
    let tree = fs.tree(&query).await.unwrap();
    let walked: Vec<(&str, u32)> = tree
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry.depth))
        .collect();
    assert_eq!(walked, [("/t/a.md", 1), ("/t/sub", 1), ("/t/sub/b.md", 2)]);
    assert!(tree.is_complete());
}

#[tokio::test]
async fn versions_names_the_file_even_without_snapshots() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    let written = fs.put(&p("/v.md"), "one", None).await.unwrap();
    let versions = fs.versions(&p("/v.md")).await.unwrap();
    assert_eq!(Some(versions.node_id), written.node_id);
    assert!(versions.versions.is_empty());
}

#[tokio::test]
async fn lookup_finds_a_file_by_node_id() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    let written = fs.put(&p("/l.md"), "x", None).await.unwrap();
    let request = LookupRequest {
        node_ids: Some(vec![written.node_id.unwrap()]),
        external_keys: None,
    };
    let found = fs.lookup(&request).await.unwrap();
    assert_eq!(found.entries.len(), 1);
    assert_eq!(found.entries[0].path, p("/l.md"));
    assert_eq!(found.entries[0].kind, NodeKind::File);
}

#[tokio::test]
async fn read_at_an_unknown_change_is_not_found() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    fs.put(&p("/s.md"), "now", None).await.unwrap();
    let error = fs.read_at(&p("/s.md"), i64::MAX).await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::NotFound), "{error:?}");
}

#[tokio::test]
async fn acl_shows_the_inherited_root_grant() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    fs.put(&p("/x/a.md"), "x", None).await.unwrap();
    let acl = fs.acl(&p("/x/a.md")).await.unwrap();
    assert_eq!(acl.carrier_path, p("/"));
    assert!(!acl.explicit);
    assert_eq!(acl.entries.len(), 1);
    assert_eq!(acl.entries[0].principal_type, PrincipalType::Tenant);
}

#[tokio::test]
async fn acl_needs_admin() {
    let app = TestApp::spawn().await;
    root(&app).put(&p("/x.md"), "x", None).await.unwrap();
    let error = user(&app, "bob").acl(&p("/x.md")).await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Forbidden), "{error:?}");
}

#[tokio::test]
async fn readable_ids_is_everything_for_root() {
    let app = TestApp::spawn().await;
    let ids = root(&app).readable_ids().await.unwrap();
    assert!(ids.all);
}

#[tokio::test]
async fn tenant_settings_start_with_no_overrides() {
    let app = TestApp::spawn().await;
    let settings = root(&app).tenant_settings().await.unwrap();
    assert_eq!(settings, agent_fs_proto::api::TenantSettings::default());
}
