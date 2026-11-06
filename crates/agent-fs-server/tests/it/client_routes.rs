//! The client's methods for the routes beyond files and search, against a real server.

use crate::common;

use agent_fs_client::{Auth, Client};
use agent_fs_proto::api::{
    AclEntry, CreateLinkRequest, LookupRequest, PrincipalType, PutAnchorRequest, RestoreRequest,
    SetAclRequest, SetMetadataRequest, TenantSettings,
};
use agent_fs_proto::error::ErrorCode;
use agent_fs_proto::types::NodeKind;
use agent_fs_proto::wire::TreeQuery;
use common::{TestApp, p};
use futures::StreamExt;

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

async fn snapshotted(fs: &Client, folder: &str) {
    fs.put_anchor(&PutAnchorRequest {
        path: p(folder),
        snapshots: Some(true),
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn restore_brings_back_an_old_version_that_read_at_also_serves() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    snapshotted(&fs, "/n").await;
    fs.put(&p("/n/plan.md"), "first", None).await.unwrap();
    fs.put(&p("/n/plan.md"), "second", None).await.unwrap();
    let versions = fs.versions(&p("/n/plan.md")).await.unwrap();
    let oldest = versions.versions.last().unwrap().change_id;

    let mut old = Vec::new();
    let mut stream = fs
        .read_at(&p("/n/plan.md"), oldest)
        .await
        .unwrap()
        .bytes_stream();
    while let Some(chunk) = stream.next().await {
        old.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(old, b"first");

    let restored = fs
        .restore(&RestoreRequest {
            change_id: oldest,
            path: None,
            if_version: None,
        })
        .await
        .unwrap();
    assert_eq!(restored.path, p("/n/plan.md"));
    assert_eq!(fs.read(&p("/n/plan.md")).await.unwrap(), "first");
}

#[tokio::test]
async fn delete_folder_counts_the_files() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    fs.put(&p("/d/a.md"), "a", None).await.unwrap();
    fs.put(&p("/d/e/b.md"), "b", None).await.unwrap();
    let deleted = fs.delete_folder(&p("/d")).await.unwrap();
    assert_eq!(deleted.deleted, 2);
    assert!(fs.list_all(&p("/")).await.unwrap().is_empty());
}

#[tokio::test]
async fn set_metadata_shows_in_stat() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    fs.put(&p("/m.md"), "x", None).await.unwrap();
    let request = SetMetadataRequest {
        path: p("/m.md"),
        metadata: serde_json::json!({"owner": "bob"}),
        if_version: None,
    };
    fs.set_metadata(&request).await.unwrap();
    let meta = fs.stat(&p("/m.md")).await.unwrap().metadata.unwrap();
    assert_eq!(meta["owner"], "bob");
}

#[tokio::test]
async fn set_acl_then_clear_acl_returns_to_inheritance() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    fs.put(&p("/s/a.md"), "x", None).await.unwrap();
    let set = fs
        .set_acl(&SetAclRequest {
            path: p("/s"),
            entries: vec![AclEntry {
                principal_type: PrincipalType::User,
                principal_id: "bob".into(),
                can_read: true,
                can_write: false,
            }],
        })
        .await
        .unwrap();
    assert!(set.explicit);
    assert_eq!(set.carrier_path, p("/s"));
    let bob = user(&app, "bob");
    assert_eq!(bob.read(&p("/s/a.md")).await.unwrap(), "x");
    let refused = bob.put(&p("/s/a.md"), "y", None).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Forbidden), "{refused:?}");

    fs.clear_acl(&p("/s")).await.unwrap();
    assert_eq!(fs.acl(&p("/s/a.md")).await.unwrap().carrier_path, p("/"));
}

#[tokio::test]
async fn anchors_and_links_round_trip() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    fs.put(&p("/target/a.md"), "x", None).await.unwrap();
    let anchor = fs
        .put_anchor(&PutAnchorRequest {
            path: p("/kept"),
            snapshots: None,
        })
        .await
        .unwrap();
    assert!(!anchor.implicit);
    let link = fs
        .create_link(&CreateLinkRequest {
            path: p("/shortcut"),
            target: p("/target"),
            traverse: false,
        })
        .await
        .unwrap();
    assert_eq!(link.link_target, Some(p("/target")));
    assert_eq!(fs.read(&p("/shortcut/a.md")).await.unwrap(), "x");

    fs.delete_link(&p("/shortcut")).await.unwrap();
    fs.delete_anchor(&p("/kept")).await.unwrap();
    let names: Vec<String> = fs
        .list_all(&p("/"))
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(names, ["target"]);
}

#[tokio::test]
async fn admin_writes_need_admin() {
    let app = TestApp::spawn().await;
    let bob = user(&app, "bob");
    let error = bob
        .put_anchor(&PutAnchorRequest {
            path: p("/a"),
            snapshots: None,
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Forbidden), "{error:?}");
}

#[tokio::test]
async fn set_tenant_settings_replaces_and_returns_them() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    let wanted = TenantSettings {
        snapshot_keep_last: Some(5),
        ..TenantSettings::default()
    };
    assert_eq!(fs.set_tenant_settings(&wanted).await.unwrap(), wanted);
    assert_eq!(fs.tenant_settings().await.unwrap(), wanted);
}
