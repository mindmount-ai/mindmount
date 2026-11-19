//! The feed's reads of `changes` (spec Design §1): the check read across tenants through
//! `mindmount_feed_rows`, and the catch-up read of one tenant.

use crate::common;

use common::{TestApp, p};
use mindmount_proto::api::{CreateLinkRequest, MoveRequest};
use mindmount_proto::ids::CarrierId;
use mindmount_proto::types::ChangeOp;
use mindmount_server::db::Db;
use mindmount_server::feed::rows::{
    CatchUp, FeedRow, FeedSnapshot, new_rows, open_check, tenant_rows_between, with_node_facts,
};
use mindmount_server::store::ids::TenantId;
use reqwest::Method;

/// Big enough for every catch-up here that is not about the limit.
const LIMIT: usize = 100;
/// Big enough for every check read here: other tests' rows come in too.
const READ_LIMIT: usize = 1_000_000;
/// Connections of the pool the open-transaction test writes through: one per transaction.
const WRITERS: u32 = 2;

/// A check's snapshot, taken and let go.
async fn snapshot(app: &TestApp) -> FeedSnapshot {
    let (tx, snapshot) = open_check(
        app.state.db.pool(),
        app.state.config.feed.check_statement_timeout,
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    snapshot
}

/// One check from `since`: the rows it reads, every tenant's with its nodes' facts, and its
/// snapshot, the next check's `since`.
async fn check(app: &TestApp, since: &FeedSnapshot) -> (Vec<FeedRow>, FeedSnapshot) {
    let (mut tx, snapshot) = open_check(
        app.state.db.pool(),
        app.state.config.feed.check_statement_timeout,
    )
    .await
    .unwrap();
    let read = new_rows(&mut tx, since, READ_LIMIT).await.unwrap();
    let rows = with_node_facts(&mut tx, read, |_| true).await.unwrap();
    tx.rollback().await.unwrap();
    (rows, snapshot)
}

fn of_tenant(rows: &[FeedRow], tenant: TenantId) -> Vec<&FeedRow> {
    rows.iter().filter(|row| row.tenant == tenant).collect()
}

/// `(op, path)` of each of `tenant`'s rows.
fn ops(rows: &[FeedRow], tenant: TenantId) -> Vec<(ChangeOp, String)> {
    of_tenant(rows, tenant)
        .into_iter()
        .map(|row| (row.op, row.path.as_str().to_owned()))
        .collect()
}

fn none() -> Vec<(ChangeOp, String)> {
    Vec::new()
}

fn only_row<'r>(rows: &'r [FeedRow], tenant: TenantId, op: ChangeOp, path: &str) -> &'r FeedRow {
    let matching: Vec<&FeedRow> = of_tenant(rows, tenant)
        .into_iter()
        .filter(|row| row.op == op && row.path.as_str() == path)
        .collect();
    assert_eq!(matching.len(), 1, "one {op:?} row at {path} in {rows:#?}");
    matching[0]
}

/// The snapshot `xmax:xmax:` of `snapshot`: no transaction in progress.
async fn with_nothing_in_progress(app: &TestApp, snapshot: &FeedSnapshot) -> FeedSnapshot {
    let xmax = snapshot.as_str().split(':').nth(1).unwrap();
    FeedSnapshot::parse(app.state.db.pool(), &format!("{xmax}:{xmax}:"))
        .await
        .unwrap()
        .unwrap()
}

async fn carrier_of(app: &TestApp, path: &str) -> CarrierId {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let carrier = sqlx::query_scalar("SELECT acl_node_id FROM nodes WHERE path = $1")
        .bind(path)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    carrier
}

async fn link(app: &TestApp, path: &str, target: &str) {
    let response = app
        .root()
        .request(Method::POST, "/v1/links")
        .json(&CreateLinkRequest {
            path: p(path),
            target: p(target),
            traverse: false,
        })
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
}

async fn catch_up(
    app: &TestApp,
    tenant: TenantId,
    from: &FeedSnapshot,
    until: &FeedSnapshot,
    limit: usize,
) -> CatchUp {
    let (mut tx, _) = open_check(
        app.state.db.pool(),
        app.state.config.feed.check_statement_timeout,
    )
    .await
    .unwrap();
    let answer = tenant_rows_between(&mut tx, tenant, from, until, limit)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    answer
}

#[tokio::test]
async fn new_rows_returns_rows_committed_between_two_snapshots() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    app.root().seed_text("/before.md", "x").await;
    let first = snapshot(&app).await;
    app.root().seed_text("/a.md", "x").await;

    let (rows, second) = check(&app, &first).await;
    assert_eq!(ops(&rows, tenant), [(ChangeOp::Create, "/a.md".to_owned())]);
    let (rows, _) = check(&app, &second).await;
    assert_eq!(ops(&rows, tenant), none());

    let quiet = with_nothing_in_progress(&app, &second).await;
    assert!(quiet.as_str().ends_with(':'), "{quiet:?}");
    app.root().seed_text("/b.md", "x").await;
    let (rows, _) = check(&app, &quiet).await;
    assert_eq!(ops(&rows, tenant), [(ChangeOp::Create, "/b.md".to_owned())]);
}

#[tokio::test]
async fn current_carrier_is_the_nodes_carrier_now_and_none_when_it_is_gone() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    app.root().seed_text("/d/a.md", "x").await;
    app.root().seed_text("/gone.md", "x").await;
    let root = carrier_of(&app, "/").await;
    let since = snapshot(&app).await;
    app.root().seed_text("/d/a.md", "y").await;
    assert_eq!(app.root().delete_file("/gone.md").await.status(), 204);
    app.db_make_carrier("/d", &[("user", "alice", true, false)])
        .await;
    let folder = carrier_of(&app, "/d").await;
    assert_ne!(folder, root);

    let (rows, _) = check(&app, &since).await;
    let write = only_row(&rows, tenant, ChangeOp::Write, "/d/a.md");
    assert_eq!(write.carrier, root);
    assert_eq!(write.current_carrier, Some(folder));
    let delete = only_row(&rows, tenant, ChangeOp::Delete, "/gone.md");
    assert_eq!(delete.carrier, root);
    assert_eq!(delete.current_carrier, None);
}

/// Writes a change row of `tenant` at `path` in `tx` and returns its change id.
pub(super) async fn insert_change(
    tx: &mut sqlx::PgConnection,
    tenant: TenantId,
    path: &str,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id,
                              principal, actor)
         VALUES ($1, gen_random_uuid(), gen_random_uuid(), 'create', $2, gen_random_uuid(),
                 't', 't')
         RETURNING id",
    )
    .bind(tenant)
    .bind(path)
    .fetch_one(tx)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_transaction_open_across_checks_is_read_once_when_it_commits() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    let writers = Db::connect(&common::env().app_db_url, WRITERS)
        .await
        .unwrap();
    let start = snapshot(&app).await;

    let mut long = writers.tenant_tx(tenant).await.unwrap();
    let long_id = insert_change(&mut long, tenant, "/long.md").await;
    let mut short = writers.tenant_tx(tenant).await.unwrap();
    let short_id = insert_change(&mut short, tenant, "/short.md").await;
    short.commit().await.unwrap();
    assert!(long_id < short_id, "the change ids are not the cursor");

    let (rows, mut since) = check(&app, &start).await;
    assert_eq!(
        ops(&rows, tenant),
        [(ChangeOp::Create, "/short.md".to_owned())]
    );
    for _ in 0..2 {
        let (rows, next) = check(&app, &since).await;
        assert_eq!(ops(&rows, tenant), none(), "nothing new while it is open");
        since = next;
    }

    long.commit().await.unwrap();
    let (rows, next) = check(&app, &since).await;
    assert_eq!(
        ops(&rows, tenant),
        [(ChangeOp::Create, "/long.md".to_owned())]
    );
    let (rows, _) = check(&app, &next).await;
    assert_eq!(ops(&rows, tenant), none(), "read once");
}

#[tokio::test]
async fn feed_rows_isolation() {
    let a = TestApp::spawn().await;
    let b = TestApp::spawn().await;
    let (tenant_a, tenant_b) = (a.tenant_id().await, b.tenant_id().await);
    let since = snapshot(&a).await;
    a.root().seed_text("/only-a.md", "x").await;
    b.root().seed_text("/only-b.md", "x").await;

    let (rows, _) = check(&a, &since).await;
    let ours: Vec<(TenantId, &str)> = rows
        .iter()
        .filter(|row| row.tenant == tenant_a || row.tenant == tenant_b)
        .map(|row| (row.tenant, row.path.as_str()))
        .collect();
    assert_eq!(ours.len(), 2, "{ours:?}");
    assert!(ours.contains(&(tenant_a, "/only-a.md")), "{ours:?}");
    assert!(ours.contains(&(tenant_b, "/only-b.md")), "{ours:?}");

    let owner = a.owner_pool().await;
    let (public, app_role, definer, config, owned_by_table_owner): (
        bool,
        bool,
        bool,
        Vec<String>,
        bool,
    ) = sqlx::query_as(
        "SELECT has_function_privilege('public', f.oid, 'EXECUTE'),
                has_function_privilege('mindmount_app', f.oid, 'EXECUTE'),
                f.prosecdef, f.proconfig,
                f.proowner = (SELECT relowner FROM pg_class WHERE oid = 'changes'::regclass)
         FROM pg_proc f WHERE f.oid = 'mindmount_feed_rows(pg_snapshot, bigint)'::regprocedure",
    )
    .fetch_one(owner)
    .await
    .unwrap();
    assert!(!public, "PUBLIC must not execute the function");
    assert!(app_role);
    assert!(definer && owned_by_table_owner);
    assert!(
        config.contains(&"search_path=pg_catalog, pg_temp".to_owned()),
        "{config:?}"
    );
    // The node facts and the groups' reads run with the caller's rights, under row-level
    // security, and PUBLIC cannot run them.
    for function in [
        "mindmount_feed_nodes(text[])",
        "mindmount_feed_groups(text[])",
    ] {
        let (public, definer): (bool, bool) = sqlx::query_as(
            "SELECT has_function_privilege('public', f.oid, 'EXECUTE'), f.prosecdef
             FROM pg_proc f WHERE f.oid = $1::regprocedure",
        )
        .bind(function)
        .fetch_one(owner)
        .await
        .unwrap();
        assert!(
            !public && !definer,
            "{function} is the caller's, not PUBLIC's"
        );
    }

    let pool = a.state.db.pool();
    assert_eq!(
        FeedSnapshot::parse(pool, "not a snapshot").await.unwrap(),
        None
    );
    assert_eq!(
        FeedSnapshot::parse(pool, since.as_str()).await.unwrap(),
        Some(since.clone())
    );

    let mut tx = a.state.db.tenant_tx(tenant_a).await.unwrap();
    let others: i64 = sqlx::query_scalar("SELECT count(*) FROM changes WHERE tenant_id = $1")
        .bind(tenant_b)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(others, 0, "the app role reads no other tenant's changes");
    let without_tenant: i64 = sqlx::query_scalar("SELECT count(*) FROM changes")
        .fetch_one(&common::app_pool().await)
        .await
        .unwrap();
    assert_eq!(without_tenant, 0);
}

#[tokio::test]
async fn a_delete_row_with_its_node_gone_is_read_with_is_link_none() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    app.root().seed_text("/x.md", "x").await;
    let since = snapshot(&app).await;
    assert_eq!(app.root().delete_file("/x.md").await.status(), 204);

    let (rows, _) = check(&app, &since).await;
    let delete = only_row(&rows, tenant, ChangeOp::Delete, "/x.md");
    assert_eq!(delete.is_link, None);
    assert_eq!(delete.current_carrier, None);
    assert!(!delete.is_link_row());
}

#[tokio::test]
async fn an_unlink_row_is_a_link_row() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    app.root().seed_text("/real.md", "x").await;
    let since = snapshot(&app).await;
    link(&app, "/alias.md", "/real.md").await;
    let response = app
        .root()
        .request(Method::DELETE, "/v1/links")
        .query(&[("path", "/alias.md")])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);

    let (rows, _) = check(&app, &since).await;
    let unlink = only_row(&rows, tenant, ChangeOp::Unlink, "/alias.md");
    assert_eq!(unlink.is_link, None, "the link node is gone");
    assert!(unlink.is_link_row());
    assert!(only_row(&rows, tenant, ChangeOp::Link, "/alias.md").is_link_row());
}

#[tokio::test]
async fn a_link_node_row_is_a_link_row() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    app.root().seed_text("/real.md", "x").await;
    link(&app, "/alias.md", "/real.md").await;
    let since = snapshot(&app).await;
    let moved = app
        .root()
        .move_path(&MoveRequest {
            from: p("/alias.md"),
            to: p("/moved.md"),
            overwrite: false,
            target_if_match: None,
        })
        .await;
    assert!(moved.status().is_success(), "{}", moved.status());
    app.root().seed_text("/real.md", "y").await;

    let (rows, _) = check(&app, &since).await;
    let link_move = only_row(&rows, tenant, ChangeOp::Move, "/moved.md");
    assert_eq!(link_move.is_link, Some(true));
    assert!(link_move.is_link_row());
    let write = only_row(&rows, tenant, ChangeOp::Write, "/real.md");
    assert_eq!(write.is_link, Some(false));
    assert!(!write.is_link_row());
}

#[tokio::test]
async fn catch_up_reads_one_tenant_between_two_snapshots() {
    let a = TestApp::spawn().await;
    let b = TestApp::spawn().await;
    let tenant = a.tenant_id().await;
    a.root().seed_text("/before.md", "x").await;
    let from = snapshot(&a).await;
    a.root().seed_text("/a.md", "x").await;
    b.root().seed_text("/b.md", "x").await;
    let until = snapshot(&a).await;
    a.root().seed_text("/after.md", "x").await;

    let CatchUp::Rows(rows) = catch_up(&a, tenant, &from, &until, LIMIT).await else {
        panic!("one row is within the limit");
    };
    assert_eq!(ops(&rows, tenant), [(ChangeOp::Create, "/a.md".to_owned())]);
    assert_eq!(rows.len(), 1, "only this tenant's rows: {rows:#?}");
}

#[tokio::test]
async fn catch_up_answers_start_over_above_the_rows_read_limit() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    let from = snapshot(&app).await;
    for path in ["/in/a.md", "/out/b.md", "/out/c.md"] {
        app.root().seed_text(path, "x").await;
    }
    let until = snapshot(&app).await;

    assert_eq!(
        catch_up(&app, tenant, &from, &until, 2).await,
        CatchUp::StartOver,
        "rows outside the subscribed folders count too"
    );
    let CatchUp::Rows(rows) = catch_up(&app, tenant, &from, &until, 3).await else {
        panic!("three rows are within a limit of three");
    };
    assert_eq!(rows.len(), 3);
}

#[tokio::test]
async fn catch_up_answers_start_over_for_a_cursor_ahead_of_until() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    let until = snapshot(&app).await;
    app.root().seed_text("/a.md", "x").await;
    let from = snapshot(&app).await;

    assert_eq!(
        catch_up(&app, tenant, &from, &until, LIMIT).await,
        CatchUp::StartOver,
        "a cursor from a newer database state than the instance's"
    );
}

/// The check read is `STRICT`: a NULL row limit returns no rows, never every row.
#[tokio::test]
async fn the_check_read_with_a_null_row_limit_returns_no_rows() {
    let app = TestApp::spawn().await;
    let since = snapshot(&app).await;
    app.root().seed_text("/after.md", "x").await;
    let count = async |limit: Option<i64>| -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM mindmount_feed_rows($1::text::pg_snapshot, $2)")
            .bind(since.as_str())
            .bind(limit)
            .fetch_one(app.state.db.pool())
            .await
            .unwrap()
    };
    assert!(
        count(Some(i64::try_from(READ_LIMIT).unwrap())).await >= 1,
        "the row is there"
    );
    assert_eq!(count(None).await, 0);
}
