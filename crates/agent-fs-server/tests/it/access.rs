use crate::common;

use agent_fs_proto::error::ErrorCode;
use agent_fs_proto::path::FsPath;
use agent_fs_server::auth::{Caller, Scopes};
use agent_fs_server::store::access::{Need, check, paths_allow, readable_carrier_ids};
use agent_fs_server::store::resolver::{FollowFinal, resolve};
use common::{READ_WRITE_SCOPES, TestApp};

fn caller(app: &TestApp, principal: &str, groups: &[&str], scope: &str) -> Caller {
    Caller {
        tenant: app.tenant.clone(),
        principal: principal.into(),
        groups: groups.iter().map(|g| g.to_string()).collect(),
        scopes: Scopes::parse(scope),
        paths: None,
        root: false,
    }
}

async fn check_path(app: &TestApp, who: &Caller, path: &str, need: Need) -> Result<(), ErrorCode> {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let resolved = resolve(
        &mut tx,
        tenant,
        &FsPath::parse(path).unwrap(),
        FollowFinal::Yes,
        8,
    )
    .await
    .unwrap();
    check(&mut tx, tenant, who, &resolved, need)
        .await
        .map(|_| ())
        .map_err(|e| e.code)
}

async fn add_shared_dir(app: &TestApp) {
    app.owner_sql(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, created_by, modified_by)
         SELECT $1, '/shared', 'dir', acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .await;
}

/// A traversing link at `link_path` to `/shared`, governed by the carrier at `carrier_path`.
async fn add_link_to_shared(app: &TestApp, link_path: &str, carrier_path: &str) {
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
         SELECT $1, '{link_path}', 'link', s.id, true, p.id, 't', 't'
         FROM nodes s, nodes p
         WHERE s.tenant_id = $1 AND s.path = '/shared' AND p.tenant_id = $1 AND p.path = '{carrier_path}'"
    ))
    .await;
}

#[tokio::test]
async fn default_root_acl_lets_tenant_members_read_and_write() {
    let app = TestApp::spawn().await;
    let alice = caller(&app, "alice", &[], READ_WRITE_SCOPES);
    assert_eq!(
        check_path(&app, &alice, "/notes/a.md", Need::Write).await,
        Ok(())
    );
}

#[tokio::test]
async fn explicit_carrier_replaces_inherited_entries() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    let alice = caller(&app, "alice", &[], READ_WRITE_SCOPES);
    let bob = caller(&app, "bob", &[], READ_WRITE_SCOPES);
    assert_eq!(
        check_path(&app, &alice, "/private/x.md", Need::Read).await,
        Err(ErrorCode::NotFound)
    );
    assert_eq!(
        check_path(&app, &bob, "/private/x.md", Need::Write).await,
        Ok(())
    );
}

#[tokio::test]
async fn group_read_only_grant_forbids_writes() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/team", &[("group", "team_a", true, false)])
        .await;
    let carol = caller(&app, "carol", &["team_a"], READ_WRITE_SCOPES);
    assert_eq!(
        check_path(&app, &carol, "/team/x.md", Need::Read).await,
        Ok(())
    );
    assert_eq!(
        check_path(&app, &carol, "/team/x.md", Need::Write).await,
        Err(ErrorCode::Forbidden)
    );
}

#[tokio::test]
async fn carrier_without_entries_is_admin_only() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/system", &[]).await;
    let alice = caller(&app, "alice", &[], READ_WRITE_SCOPES);
    let admin = caller(&app, "ops", &[], "fs:admin");
    assert_eq!(
        check_path(&app, &alice, "/system/x", Need::Read).await,
        Err(ErrorCode::NotFound)
    );
    assert_eq!(
        check_path(&app, &admin, "/system/x", Need::Write).await,
        Ok(())
    );
}

#[tokio::test]
async fn scopes_cap_the_acl() {
    let app = TestApp::spawn().await;
    let reader = caller(&app, "alice", &[], "fs:read");
    assert_eq!(
        check_path(&app, &reader, "/a.md", Need::Write).await,
        Err(ErrorCode::Forbidden)
    );
}

#[tokio::test]
async fn paths_restriction_applies_to_admins_too() {
    let app = TestApp::spawn().await;
    let mut admin = caller(&app, "ops", &[], "fs:admin");
    admin.paths = Some(vec![FsPath::parse("/conv/c1").unwrap()]);
    assert_eq!(
        check_path(&app, &admin, "/conv/c1/x.md", Need::Write).await,
        Ok(())
    );
    assert_eq!(
        check_path(&app, &admin, "/conv/c2/x.md", Need::Read).await,
        Err(ErrorCode::Forbidden)
    );
}

#[tokio::test]
async fn empty_paths_restriction_allows_nothing() {
    let app = TestApp::spawn().await;
    let mut admin = caller(&app, "ops", &[], "fs:admin");
    admin.paths = Some(Vec::new());
    assert!(!paths_allow(&admin, &[&FsPath::root()]));
    assert_eq!(
        check_path(&app, &admin, "/a.md", Need::Read).await,
        Err(ErrorCode::Forbidden)
    );
}

#[tokio::test]
async fn principal_named_root_gets_no_root_powers() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    let impostor = caller(&app, "root", &[], READ_WRITE_SCOPES);
    assert_eq!(
        check_path(&app, &impostor, "/private/x.md", Need::Read).await,
        Err(ErrorCode::NotFound)
    );
    let mut real_root = caller(&app, "root", &[], READ_WRITE_SCOPES);
    real_root.root = true;
    assert_eq!(
        check_path(&app, &real_root, "/private/x.md", Need::Write).await,
        Ok(())
    );
}

#[tokio::test]
async fn unreadable_link_hides_a_readable_target() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    add_shared_dir(&app).await;
    add_link_to_shared(&app, "/private/alias", "/private").await;
    let alice = caller(&app, "alice", &[], READ_WRITE_SCOPES);
    assert_eq!(
        check_path(&app, &alice, "/shared/doc.md", Need::Read).await,
        Ok(())
    );
    assert_eq!(
        check_path(&app, &alice, "/private/alias/doc.md", Need::Read).await,
        Err(ErrorCode::NotFound)
    );
}

#[tokio::test]
async fn hidden_link_resolving_outside_paths_is_not_found_not_forbidden() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    add_shared_dir(&app).await;
    add_link_to_shared(&app, "/private/alias", "/private").await;
    add_link_to_shared(&app, "/open-alias", "/").await;

    let mut alice = caller(&app, "alice", &[], READ_WRITE_SCOPES);
    alice.paths = Some(vec![FsPath::parse("/private/alias").unwrap()]);
    assert_eq!(
        check_path(&app, &alice, "/private/alias/doc.md", Need::Read).await,
        Err(ErrorCode::NotFound)
    );

    alice.paths = Some(vec![FsPath::parse("/open-alias").unwrap()]);
    assert_eq!(
        check_path(&app, &alice, "/open-alias/doc.md", Need::Read).await,
        Err(ErrorCode::Forbidden)
    );
}

#[tokio::test]
async fn readable_ids_list_root_and_group_carriers() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/team", &[("group", "team_a", true, false)])
        .await;
    app.db_make_carrier("/other", &[("user", "zed", true, true)])
        .await;
    let tenant = app.tenant_uuid().await;
    let carol = caller(&app, "carol", &["team_a"], READ_WRITE_SCOPES);
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let ids = readable_carrier_ids(&mut tx, tenant, &carol)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ids.len(), 2, "root (tenant:*) and /team");
    let admin = caller(&app, "ops", &[], "fs:admin");
    assert!(
        readable_carrier_ids(&mut tx, tenant, &admin)
            .await
            .unwrap()
            .is_none()
    );
}
