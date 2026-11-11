use crate::common;

use common::{READ_WRITE_SCOPES, TestApp};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::path::FsPath;
use mindmount_server::auth::{Caller, Scopes};
use mindmount_server::store::access::{Need, Readable, check, paths_allow, readable_carrier_ids};
use mindmount_server::store::resolver::{FollowFinal, resolve};

fn caller(principal: &str, groups: &[&str], scope: &str) -> Caller {
    Caller {
        principal: principal.into(),
        groups: groups.iter().map(|g| g.to_string()).collect(),
        scopes: Scopes::parse(scope),
        paths: None,
    }
}

async fn check_path(app: &TestApp, who: &Caller, path: &str, need: Need) -> Result<(), ErrorCode> {
    let tenant = app.tenant_id().await;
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

#[tokio::test]
async fn default_root_acl_lets_tenant_members_read_and_write() {
    let app = TestApp::spawn().await;
    let alice = caller("alice", &[], READ_WRITE_SCOPES);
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
    let alice = caller("alice", &[], READ_WRITE_SCOPES);
    let bob = caller("bob", &[], READ_WRITE_SCOPES);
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
    let carol = caller("carol", &["team_a"], READ_WRITE_SCOPES);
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
    let alice = caller("alice", &[], READ_WRITE_SCOPES);
    let admin = caller("ops", &[], "fs:admin");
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
    let reader = caller("alice", &[], "fs:read");
    assert_eq!(
        check_path(&app, &reader, "/a.md", Need::Write).await,
        Err(ErrorCode::Forbidden)
    );
}

#[tokio::test]
async fn paths_restriction_applies_to_admins_too() {
    let app = TestApp::spawn().await;
    let mut admin = caller("ops", &[], "fs:admin");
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
    let mut admin = caller("ops", &[], "fs:admin");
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
    let impostor = caller("root", &[], READ_WRITE_SCOPES);
    assert_eq!(
        check_path(&app, &impostor, "/private/x.md", Need::Read).await,
        Err(ErrorCode::NotFound)
    );
    let real_root = Caller::root();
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
    app.db_insert_anchor("/shared").await;
    app.db_insert_link("/private/alias", "/shared", true).await;
    let alice = caller("alice", &[], READ_WRITE_SCOPES);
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
    app.db_insert_anchor("/shared").await;
    app.db_insert_link("/private/alias", "/shared", true).await;
    app.db_insert_link("/open-alias", "/shared", true).await;

    let mut alice = caller("alice", &[], READ_WRITE_SCOPES);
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
    let tenant = app.tenant_id().await;
    let carol = caller("carol", &["team_a"], READ_WRITE_SCOPES);
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let Readable::Only(ids) = readable_carrier_ids(&mut tx, tenant, &carol).await.unwrap() else {
        panic!("carol does not bypass the ACL");
    };
    assert_eq!(ids.as_slice().len(), 2, "root (tenant:*) and /team");
    let admin = caller("ops", &[], "fs:admin");
    assert!(matches!(
        readable_carrier_ids(&mut tx, tenant, &admin).await.unwrap(),
        Readable::All
    ));
}
