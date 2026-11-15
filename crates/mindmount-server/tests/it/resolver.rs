use crate::common;

use common::{TestApp, p};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::NodeId;
use mindmount_proto::types::NodeKind;
use mindmount_server::store::resolver::{FollowFinal, resolve, resolve_each};

const HOPS: u8 = 8;

async fn node_id(app: &TestApp, path: &str) -> NodeId {
    let tenant = app.tenant_id().await;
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
    let tenant = app.tenant_id().await;
    let root = node_id(&app, "/").await.as_carrier();
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let resolved = resolve(&mut tx, tenant, &p("/a/b.md"), FollowFinal::Yes, HOPS)
        .await
        .unwrap();
    assert_eq!(resolved.physical, p("/a/b.md"));
    assert!(resolved.node.is_none());
    assert_eq!(resolved.carrier_id, root);
    assert!(!resolved.keeps_snapshots);
    assert!(resolved.traversed_links.is_empty());
}

#[tokio::test]
async fn file_ancestor_is_not_a_directory() {
    let app = TestApp::spawn().await;
    app.db_insert_file("/a.md").await;
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let error = resolve(&mut tx, tenant, &p("/a.md/x"), FollowFinal::Yes, HOPS)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotADirectory);
    let obstruction = error.obstruction.expect("obstruction attached");
    assert_eq!(
        obstruction.node_carrier,
        node_id(&app, "/").await.as_carrier(),
        "the file's carrier travels with the error"
    );
    assert!(obstruction.link_carriers.is_empty());
    assert_eq!(obstruction.path, p("/a.md"));
    assert_eq!(obstruction.physical, p("/a.md/x"));
}

#[tokio::test]
async fn file_ancestor_behind_a_link_carries_the_link_carrier_too() {
    let app = TestApp::spawn().await;
    app.db_insert_anchor("/conv/c1").await;
    app.db_insert_file("/conv/c1/notes.md").await;
    app.db_insert_link("/l", "/conv/c1", true).await;
    app.db_make_carrier("/conv/c1", &[("group", "team_a", true, true)])
        .await;
    let tenant = app.tenant_id().await;
    let root = node_id(&app, "/").await.as_carrier();
    let folder_carrier = node_id(&app, "/conv/c1").await.as_carrier();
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
    app.db_insert_anchor("/conv/c1").await;
    app.db_insert_link("/personal/alice/c1", "/conv/c1", true)
        .await;
    app.db_insert_file("/conv/c1/notes.md").await;
    let tenant = app.tenant_id().await;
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
    assert_eq!(resolved.node.unwrap().path, p("/conv/c1/notes.md"));
    assert_eq!(resolved.traversed_links.len(), 1);
    assert_eq!(
        resolved.traversed_links[0].link_path,
        p("/personal/alice/c1")
    );
}

#[tokio::test]
async fn final_link_is_returned_when_not_followed() {
    let app = TestApp::spawn().await;
    app.db_insert_anchor("/conv/c1").await;
    app.db_insert_link("/l", "/conv/c1", true).await;
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let resolved = resolve(&mut tx, tenant, &p("/l"), FollowFinal::No, HOPS)
        .await
        .unwrap();
    assert_eq!(resolved.node.unwrap().kind, NodeKind::Link);
    let followed = resolve(&mut tx, tenant, &p("/l"), FollowFinal::Yes, HOPS)
        .await
        .unwrap();
    assert_eq!(followed.physical, p("/conv/c1"));
}

#[tokio::test]
async fn self_referencing_link_is_a_loop() {
    let app = TestApp::spawn().await;
    app.db_insert_anchor("/loop").await;
    app.owner_sql(
        "UPDATE nodes SET kind = 'link', traverse = true, target_id = id WHERE tenant_id = $1 AND path = '/loop'",
    )
    .await;
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let error = resolve(&mut tx, tenant, &p("/loop/x"), FollowFinal::Yes, HOPS)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::LinkLoop);
    let obstruction = error.obstruction.expect("the loop names the first link");
    assert_eq!(obstruction.path, p("/loop"));
    assert_eq!(
        obstruction.node_carrier,
        node_id(&app, "/").await.as_carrier()
    );
}

#[tokio::test]
async fn nearest_carrier_and_snapshot_policy_win() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/team", &[("group", "team_a", true, true)])
        .await;
    let team = node_id(&app, "/team").await.as_carrier();
    app.owner_sql("UPDATE nodes SET snapshots = true WHERE tenant_id = $1 AND path = '/team'")
        .await;
    app.db_insert_anchor("/team/raw").await;
    app.owner_sql("UPDATE nodes SET snapshots = false WHERE tenant_id = $1 AND path = '/team/raw'")
        .await;

    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let inside = resolve(&mut tx, tenant, &p("/team/x/y.md"), FollowFinal::Yes, HOPS)
        .await
        .unwrap();
    assert_eq!(inside.carrier_id, team);
    assert!(inside.keeps_snapshots);
    let raw = resolve(
        &mut tx,
        tenant,
        &p("/team/raw/z.md"),
        FollowFinal::Yes,
        HOPS,
    )
    .await
    .unwrap();
    assert!(!raw.keeps_snapshots);
}

#[tokio::test]
async fn batch_resolution_matches_single_resolution() {
    let app = TestApp::spawn().await;
    app.db_insert_anchor("/projects/p-1").await;
    app.db_insert_link("/l", "/projects/p-1", true).await;
    app.db_insert_file("/projects/p-1/notes.md").await;
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let paths = [
        p("/a/b.md"),
        p("/l/notes.md"),
        p("/l"),
        p("/projects/p-1/new.md"),
    ];
    let batch = resolve_each(&mut tx, tenant, &paths, HOPS).await.unwrap();
    for (path, batched) in paths.iter().zip(batch) {
        let batched = batched.unwrap();
        let single = resolve(&mut tx, tenant, path, FollowFinal::Yes, HOPS)
            .await
            .unwrap();
        assert_eq!(batched.requested, single.requested);
        assert_eq!(batched.physical, single.physical, "{path}");
        assert_eq!(batched.carrier_id, single.carrier_id, "{path}");
        assert_eq!(
            batched.node.as_ref().map(|n| n.id),
            single.node.as_ref().map(|n| n.id),
            "{path}"
        );
        assert_eq!(
            batched.traversed_links.len(),
            single.traversed_links.len(),
            "{path}"
        );
    }
}

#[tokio::test]
async fn batch_resolution_errors_keep_their_obstruction_and_their_item() {
    let app = TestApp::spawn().await;
    app.db_insert_file("/a.md").await;
    app.db_insert_anchor("/loop").await;
    app.owner_sql(
        "UPDATE nodes SET kind = 'link', traverse = true, target_id = id WHERE tenant_id = $1 AND path = '/loop'",
    )
    .await;
    let tenant = app.tenant_id().await;
    let root = node_id(&app, "/").await.as_carrier();
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();

    let mut items = resolve_each(&mut tx, tenant, &[p("/ok.md"), p("/a.md/x")], HOPS)
        .await
        .unwrap();
    assert!(items[0].is_ok());
    let error = items.remove(1).unwrap_err();
    assert_eq!(error.code, ErrorCode::NotADirectory);
    let obstruction = error.obstruction.expect("obstruction attached");
    assert_eq!(obstruction.node_carrier, root);
    assert_eq!(obstruction.path, p("/a.md"));

    let mut items = resolve_each(
        &mut tx,
        tenant,
        &[p("/ok.md"), p("/x.md"), p("/loop/x")],
        HOPS,
    )
    .await
    .unwrap();
    assert!(items[0].is_ok() && items[1].is_ok());
    let error = items.remove(2).unwrap_err();
    assert_eq!(error.code, ErrorCode::LinkLoop);
    let obstruction = error.obstruction.expect("the loop names the first link");
    assert_eq!(obstruction.path, p("/loop"));
}
