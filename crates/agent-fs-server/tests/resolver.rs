mod common;

use agent_fs_proto::error::ErrorCode;
use agent_fs_proto::path::FsPath;
use agent_fs_server::store::resolver::{FollowFinal, resolve};
use common::TestApp;
use uuid::Uuid;

const HOPS: u8 = 8;

fn p(raw: &str) -> FsPath {
    FsPath::parse(raw).unwrap()
}

async fn add_dir(app: &TestApp, path: &str) {
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, created_by, modified_by)
         SELECT $1, '{path}', 'dir', acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'"
    ))
    .await;
}

async fn add_file(app: &TestApp, path: &str) {
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content, content_sha256, size_bytes, created_by, modified_by)
         SELECT $1, '{path}', 'file', acl_node_id, 'x', '\\x00', 1, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'"
    ))
    .await;
}

async fn add_link(app: &TestApp, path: &str, target: &str) {
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
         SELECT $1, '{path}', 'link', (SELECT id FROM nodes WHERE tenant_id = $1 AND path = '{target}'), true,
                acl_node_id, 't', 't'
         FROM nodes WHERE tenant_id = $1 AND path = '/'"
    ))
    .await;
}

async fn node_id(app: &TestApp, path: &str) -> Uuid {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT id FROM nodes WHERE path = $1")
        .bind(path)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
}

#[tokio::test]
async fn plain_path_resolves_to_itself_with_root_carrier() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_uuid().await;
    let root = node_id(&app, "/").await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let resolved = resolve(&mut tx, tenant, &p("/a/b.md"), FollowFinal::Yes, HOPS)
        .await
        .unwrap();
    assert_eq!(resolved.physical, p("/a/b.md"));
    assert!(resolved.node.is_none());
    assert_eq!(resolved.carrier_id, root);
    assert!(!resolved.snapshots);
    assert!(resolved.traversed_links.is_empty());
}

#[tokio::test]
async fn file_ancestor_is_not_a_directory() {
    let app = TestApp::spawn().await;
    add_file(&app, "/a.md").await;
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let error = resolve(&mut tx, tenant, &p("/a.md/x"), FollowFinal::Yes, HOPS)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotADirectory);
    let obstruction = error.obstruction.expect("obstruction attached");
    assert_eq!(
        obstruction.node_carrier,
        node_id(&app, "/").await,
        "the file's carrier travels with the error"
    );
    assert!(obstruction.link_carriers.is_empty());
    assert_eq!(obstruction.path, p("/a.md"));
    assert_eq!(obstruction.physical, p("/a.md/x"));
}

#[tokio::test]
async fn file_ancestor_behind_a_link_carries_the_link_carrier_too() {
    let app = TestApp::spawn().await;
    add_dir(&app, "/conv/c1").await;
    add_file(&app, "/conv/c1/notes.md").await;
    add_link(&app, "/l", "/conv/c1").await;
    app.make_carrier("/conv/c1", &[("group", "team_a", true, true)])
        .await;
    let tenant = app.tenant_uuid().await;
    let root = node_id(&app, "/").await;
    let folder_carrier = node_id(&app, "/conv/c1").await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let error = resolve(&mut tx, tenant, &p("/l/notes.md/x"), FollowFinal::Yes, HOPS)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotADirectory);
    let obstruction = error.obstruction.expect("obstruction attached");
    assert_eq!(obstruction.link_carriers, vec![root], "the link's carrier");
    assert_eq!(
        obstruction.node_carrier, folder_carrier,
        "the file's carrier"
    );
    assert_eq!(obstruction.path, p("/conv/c1/notes.md"));
    assert_eq!(obstruction.physical, p("/conv/c1/notes.md/x"));
    assert_eq!(obstruction.requested, p("/l/notes.md/x"));
    assert_eq!(error.path.as_deref(), Some("/l/notes.md/x"));
}

#[tokio::test]
async fn folder_link_rewrites_to_the_target() {
    let app = TestApp::spawn().await;
    add_dir(&app, "/conv/c1").await;
    add_link(&app, "/personal/alice/c1", "/conv/c1").await;
    add_file(&app, "/conv/c1/notes.md").await;
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let resolved = resolve(
        &mut tx,
        tenant,
        &p("/personal/alice/c1/notes.md"),
        FollowFinal::Yes,
        HOPS,
    )
    .await
    .unwrap();
    assert_eq!(resolved.physical, p("/conv/c1/notes.md"));
    assert_eq!(resolved.node.unwrap().path, "/conv/c1/notes.md");
    assert_eq!(resolved.traversed_links.len(), 1);
    assert_eq!(
        resolved.traversed_links[0].link_path,
        p("/personal/alice/c1")
    );
}

#[tokio::test]
async fn final_link_is_returned_when_not_followed() {
    let app = TestApp::spawn().await;
    add_dir(&app, "/conv/c1").await;
    add_link(&app, "/l", "/conv/c1").await;
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let resolved = resolve(&mut tx, tenant, &p("/l"), FollowFinal::No, HOPS)
        .await
        .unwrap();
    assert_eq!(resolved.node.unwrap().kind, "link");
    let followed = resolve(&mut tx, tenant, &p("/l"), FollowFinal::Yes, HOPS)
        .await
        .unwrap();
    assert_eq!(followed.physical, p("/conv/c1"));
}

#[tokio::test]
async fn self_referencing_link_is_a_loop() {
    let app = TestApp::spawn().await;
    add_dir(&app, "/loop").await;
    app.owner_sql(
        "UPDATE nodes SET kind = 'link', traverse = true, target_id = id WHERE tenant_id = $1 AND path = '/loop'",
    )
    .await;
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let error = resolve(&mut tx, tenant, &p("/loop/x"), FollowFinal::Yes, HOPS)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::LinkLoop);
    let obstruction = error.obstruction.expect("the loop names the first link");
    assert_eq!(obstruction.path, p("/loop"));
    assert_eq!(obstruction.node_carrier, node_id(&app, "/").await);
}

#[tokio::test]
async fn nearest_carrier_and_snapshot_policy_win() {
    let app = TestApp::spawn().await;
    app.make_carrier("/team", &[("group", "team_a", true, true)])
        .await;
    let team = node_id(&app, "/team").await;
    app.owner_sql("UPDATE nodes SET snapshots = true WHERE tenant_id = $1 AND path = '/team'")
        .await;
    add_dir(&app, "/team/raw").await;
    app.owner_sql("UPDATE nodes SET snapshots = false WHERE tenant_id = $1 AND path = '/team/raw'")
        .await;

    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let inside = resolve(&mut tx, tenant, &p("/team/x/y.md"), FollowFinal::Yes, HOPS)
        .await
        .unwrap();
    assert_eq!(inside.carrier_id, team);
    assert!(inside.snapshots);
    let raw = resolve(
        &mut tx,
        tenant,
        &p("/team/raw/z.md"),
        FollowFinal::Yes,
        HOPS,
    )
    .await
    .unwrap();
    assert!(!raw.snapshots);
}
