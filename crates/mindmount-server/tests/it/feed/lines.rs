//! The check task's lines (spec Design §3, check task steps 3 to 6; decisions 2, 5, 6, 13 and
//! 14): `run_once` with a hub filled in-process, no sockets. Every check reads the rows of all
//! tenants; each test's hub holds only its own tenant, so other tests' rows are dropped.

use crate::common;

use common::{TestApp, p, reset_statements_of, spawn_counting, statements_of};
use mindmount_proto::api::{
    AclEntry, CreateLinkRequest, MoveRequest, PrincipalType, PutAnchorRequest, SetAclRequest,
};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::feed::{Line, RefuseReason, Refused};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};
use mindmount_server::auth::{Caller, Scopes};
use mindmount_server::feed::check::{CheckOutcome, PendingSubscribe, run_once};
use mindmount_server::feed::hub::{ConnectionId, Hub};
use mindmount_server::feed::rows::FeedSnapshot;
use mindmount_server::store::ids::TenantId;
use mindmount_server::store::stat::{stat, stat_many};
use reqwest::Method;

/// The collapse threshold of the spec (decision 13).
const COLLAPSE_ABOVE: usize = 100;

fn caller(principal: &str, scopes: &str) -> Caller {
    Caller {
        principal: principal.to_owned(),
        groups: Vec::new(),
        scopes: Scopes::parse(scopes),
        paths: None,
    }
}

fn reader(principal: &str) -> Caller {
    caller(principal, "fs:read fs:write")
}

fn admin(principal: &str) -> Caller {
    caller(principal, "fs:read fs:write fs:admin")
}

fn paths(raw: &[&str]) -> Vec<FsPath> {
    raw.iter().map(|path| p(path)).collect()
}

/// One instance's feed for one test tenant: its hub and its last snapshot.
struct Feed<'a> {
    app: &'a TestApp,
    tenant: TenantId,
    hub: Hub,
    since: FeedSnapshot,
    next_conn: u64,
}

impl<'a> Feed<'a> {
    async fn new(app: &'a TestApp) -> Self {
        Self {
            app,
            tenant: app.tenant_id().await,
            hub: Hub::new(),
            since: FeedSnapshot::current(app.state.db.pool()).await.unwrap(),
            next_conn: 1,
        }
    }

    /// A connection of `caller` that holds `folders` already (confirmed before this test's
    /// changes).
    fn connect(&mut self, caller: Caller, folders: &[&str]) -> ConnectionId {
        let conn = self.register(caller);
        self.hub.subscribe(conn, &paths(folders));
        conn
    }

    fn register(&mut self, caller: Caller) -> ConnectionId {
        let conn = ConnectionId(self.next_conn);
        self.next_conn += 1;
        self.hub.register(conn, self.tenant, caller);
        conn
    }

    async fn check(&mut self) -> CheckOutcome {
        self.check_with(Vec::new()).await
    }

    async fn check_with(&mut self, pending: Vec<PendingSubscribe>) -> CheckOutcome {
        let outcome = run_once(&self.app.state, &mut self.hub, &self.since, pending)
            .await
            .unwrap();
        self.since = outcome.snapshot.clone();
        outcome
    }
}

fn lines_of(outcome: &CheckOutcome, conn: ConnectionId) -> &[Line] {
    outcome.lines.get(&conn).map_or(&[], Vec::as_slice)
}

/// A line as `kind path`, sorted: rows of one check come in no fixed order across
/// transactions.
fn summary(outcome: &CheckOutcome, conn: ConnectionId) -> Vec<String> {
    let mut lines: Vec<String> = lines_of(outcome, conn).iter().map(describe).collect();
    lines.sort();
    lines
}

fn describe(line: &Line) -> String {
    match line {
        Line::Entry { path, meta } if meta.implicit => format!("entry {path} implicit"),
        Line::Entry { path, .. } => format!("entry {path}"),
        Line::Gone { path } => format!("gone {path}"),
        Line::Relist { folder } => format!("relist {folder}"),
        Line::Ended { folder, reason } => format!("ended {folder} {reason:?}"),
    }
}

fn none() -> Vec<String> {
    Vec::new()
}

fn entry_meta<'o>(outcome: &'o CheckOutcome, conn: ConnectionId, at: &str) -> &'o EntryMeta {
    lines_of(outcome, conn)
        .iter()
        .find_map(|line| match line {
            Line::Entry { path, meta } if path.as_str() == at => Some(meta),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no entry line for {at}"))
}

async fn set_acl(app: &TestApp, path: &str, readers: &[&str]) {
    let entries = readers
        .iter()
        .map(|reader| AclEntry {
            principal_type: PrincipalType::User,
            principal_id: (*reader).to_owned(),
            can_read: true,
            can_write: false,
        })
        .collect();
    let response = app
        .root()
        .request(Method::PUT, "/v1/acl")
        .json(&SetAclRequest {
            path: p(path),
            entries,
        })
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
}

async fn put_anchor(app: &TestApp, path: &str) {
    let response = app
        .root()
        .request(Method::PUT, "/v1/anchors")
        .json(&PutAnchorRequest {
            path: p(path),
            history: None,
            window_days: None,
        })
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
}

async fn delete_anchor(app: &TestApp, path: &str) {
    let response = app
        .root()
        .request(Method::DELETE, "/v1/anchors")
        .query(&[("path", path)])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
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

async fn move_path(app: &TestApp, from: &str, to: &str) {
    let response = app
        .root()
        .move_path(&MoveRequest {
            from: p(from),
            to: p(to),
            overwrite: false,
            target_if_match: None,
        })
        .await;
    assert!(response.status().is_success(), "{}", response.status());
}

#[tokio::test]
async fn stat_many_answers_several_paths_in_one_batch() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_id().await;
    app.root().seed_text("/f.md", "x").await;
    link(&app, "/l.md", "/f.md").await;
    app.db_make_carrier("/anchor", &[("tenant", "*", true, true)])
        .await;
    app.db_make_carrier("/locked", &[]).await;
    app.db_make_carrier("/locked/open", &[("tenant", "*", true, false)])
        .await;
    app.root().seed_text("/implicit/x.md", "x").await;
    app.root().seed_text("/closed/a.md", "x").await;
    app.db_make_carrier("/closed/a.md", &[]).await;

    let alice = reader("alice");
    let asked = paths(&[
        "/f.md",
        "/l.md",
        "/anchor",
        "/locked",
        "/implicit",
        "/closed",
        "/missing",
    ]);
    let mut tx = app.state.db.tenant_read_tx(tenant).await.unwrap();
    let answers = stat_many(&app.state, &mut tx, tenant, &alice, &asked)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let answered: Vec<&FsPath> = answers.iter().map(|(path, _)| path).collect();
    assert_eq!(answered, asked.iter().collect::<Vec<_>>(), "in order");
    let meta = |at: usize| answers[at].1.as_ref().unwrap();
    assert_eq!(meta(0).kind, NodeKind::File);
    assert_eq!(meta(1).kind, NodeKind::Link);
    assert!(meta(2).kind == NodeKind::Dir && !meta(2).implicit);
    assert!(
        meta(3).implicit,
        "an unreadable anchor shows as an implicit folder"
    );
    assert!(meta(4).implicit);
    for at in [5, 6] {
        let error = answers[at].1.as_ref().unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound, "{}", asked[at]);
    }
    for (path, answer) in &answers {
        let alone = stat(&app.state, tenant, &alice, path).await;
        match (answer, alone) {
            (Ok(batched), Ok(alone)) => assert_eq!(batched, &alone, "{path}"),
            (Err(batched), Err(alone)) => assert_eq!(batched.code, alone.code, "{path}"),
            (batched, alone) => panic!("{path}: {batched:?} alone {alone:?}"),
        }
    }
}

#[tokio::test]
async fn write_create_delete_and_move_give_entry_and_gone_lines() {
    let app = TestApp::spawn().await;
    for path in ["/p/w.md", "/p/old.md", "/p/m.md"] {
        app.root().seed_text(path, "x").await;
    }
    let mut feed = Feed::new(&app).await;
    let alice = feed.connect(reader("alice"), &["/p", "/q"]);

    app.root().seed_text("/p/w.md", "y").await;
    app.root().seed_text("/p/new.md", "x").await;
    assert_eq!(app.root().delete_file("/p/old.md").await.status(), 204);
    move_path(&app, "/p/m.md", "/q/m.md").await;
    let outcome = feed.check().await;

    assert_eq!(
        summary(&outcome, alice),
        [
            "entry /p/new.md",
            "entry /p/w.md",
            "entry /q/m.md",
            "gone /p/m.md",
            "gone /p/old.md",
        ]
    );
    let stat_now = stat(&app.state, feed.tenant, &reader("alice"), &p("/p/w.md"))
        .await
        .unwrap();
    assert_eq!(entry_meta(&outcome, alice, "/p/w.md"), &stat_now);
    let metrics = mindmount_server::telemetry::metrics_handle().render();
    assert!(
        metrics.contains("mindmount_feed_check_seconds_bucket"),
        "{metrics}"
    );
    assert!(metrics.contains("mindmount_feed_rows_read_total"));
    assert!(metrics.contains("mindmount_feed_lines_total{kind=\"entry\"}"));

    let outcome = feed.check().await;
    assert_eq!(summary(&outcome, alice), none(), "each change once");
}

#[tokio::test]
async fn a_deep_create_and_last_delete_give_the_ancestor_its_implicit_child() {
    let app = TestApp::spawn().await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.connect(reader("alice"), &["/p"]);

    app.root().seed_text("/p/a/b/f.md", "x").await;
    let outcome = feed.check().await;
    assert_eq!(summary(&outcome, alice), ["entry /p/a implicit"]);

    app.root().seed_text("/p/a/b/f.md", "y").await;
    let outcome = feed.check().await;
    assert_eq!(summary(&outcome, alice), none(), "a write deep below");

    assert_eq!(app.root().delete_file("/p/a/b/f.md").await.status(), 204);
    let outcome = feed.check().await;
    assert_eq!(summary(&outcome, alice), ["gone /p/a"]);
}

#[tokio::test]
async fn no_line_for_a_path_the_token_cannot_read_not_even_gone() {
    let app = TestApp::spawn().await;
    for path in ["/p/secret/s.md", "/p/secret/x.md", "/p/pub/g.md"] {
        app.root().seed_text(path, "x").await;
    }
    app.db_make_carrier("/p/secret", &[]).await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.connect(reader("alice"), &["/p", "/p/secret", "/p/pub"]);
    let root = feed.connect(admin("root"), &["/p/secret"]);

    app.root().seed_text("/p/secret/s.md", "y").await;
    app.root().seed_text("/p/secret/new.md", "x").await;
    assert_eq!(app.root().delete_file("/p/secret/s.md").await.status(), 204);
    let outcome = feed.check().await;
    assert_eq!(summary(&outcome, alice), none());
    assert_eq!(
        summary(&outcome, root),
        ["entry /p/secret/new.md", "gone /p/secret/s.md"],
        "the admin token sees them"
    );

    move_path(&app, "/p/secret/x.md", "/p/pub/x.md").await;
    move_path(&app, "/p/pub/g.md", "/p/secret/g.md").await;
    let outcome = feed.check().await;
    assert_eq!(
        summary(&outcome, alice),
        [
            "entry /p/pub implicit",
            "entry /p/pub/x.md",
            "gone /p/pub/g.md",
        ],
        "in from the unreadable folder: an entry, no gone; out to it: a gone, no entry"
    );
}

#[tokio::test]
async fn token_paths_filter_lines() {
    let app = TestApp::spawn().await;
    let mut feed = Feed::new(&app).await;
    let mut narrow = reader("alice");
    narrow.paths = Some(paths(&["/p/a"]));
    // Registered past the subscribe's refusal, so only the line filter stands between.
    let past_refusal = feed.connect(narrow.clone(), &["/p"]);
    let subscriber = feed.register(narrow);
    let cursor = feed.since.clone();
    let outcome = feed
        .check_with(vec![PendingSubscribe {
            conn: subscriber,
            folders: paths(&["/p", "/p/a"]),
            cursor,
        }])
        .await;
    assert_eq!(
        outcome.confirmed,
        [(
            subscriber,
            paths(&["/p/a"]),
            vec![Refused {
                path: p("/p"),
                reason: RefuseReason::OutsidePaths,
            }],
        )]
    );

    app.root().seed_text("/p/a/x.md", "x").await;
    app.root().seed_text("/p/b.md", "x").await;
    let outcome = feed.check().await;
    assert_eq!(summary(&outcome, past_refusal), ["entry /p/a implicit"]);
    assert_eq!(summary(&outcome, subscriber), ["entry /p/a/x.md"]);
}

#[tokio::test]
async fn a_subscribe_is_refused_past_a_link_and_past_the_limit() {
    let app = TestApp::spawn_with(|config| config.feed.max_folders = 3).await;
    app.root().seed_text("/real/x.md", "x").await;
    link(&app, "/l", "/real").await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.connect(reader("alice"), &["/held"]);
    let cursor = feed.since.clone();
    let outcome = feed
        .check_with(vec![PendingSubscribe {
            conn: alice,
            folders: paths(&["/l", "/l/sub", "/held", "/a", "/b", "/c"]),
            cursor,
        }])
        .await;

    let refused = |path: &str, reason| Refused {
        path: p(path),
        reason,
    };
    assert_eq!(
        outcome.confirmed,
        [(
            alice,
            paths(&["/held", "/a", "/b"]),
            vec![
                refused("/l", RefuseReason::Link),
                refused("/l/sub", RefuseReason::Link),
                refused("/c", RefuseReason::Limit),
            ],
        )]
    );
    assert_eq!(feed.hub.folders_of(alice).len(), 3);
}

#[tokio::test]
async fn a_grant_relists_above_and_ends_below() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/team/doc.md", "x").await;
    app.db_make_carrier("/p/team", &[]).await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.connect(reader("alice"), &["/p", "/p/team"]);
    let carol = feed.connect(reader("carol"), &["/p", "/p/team"]);

    set_acl(&app, "/p/team", &["alice"]).await;
    let outcome = feed.check().await;

    assert_eq!(
        summary(&outcome, alice),
        ["ended /p/team AccessChanged", "relist /p"]
    );
    assert_eq!(
        summary(&outcome, carol),
        ["ended /p/team AccessChanged"],
        "a relist only where the token's stat shows the folder"
    );
    assert!(
        !feed.hub.holds(alice, &p("/p/team")),
        "the ending is applied"
    );
    assert!(feed.hub.holds(alice, &p("/p")));
}

#[tokio::test]
async fn a_revoke_ends_below() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/team/doc.md", "x").await;
    app.root().seed_text("/p/other.md", "x").await;
    set_acl(&app, "/p/team", &["alice"]).await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.connect(reader("alice"), &["/p/team", "/p/team/sub"]);

    set_acl(&app, "/p/team", &["bob"]).await;
    let outcome = feed.check().await;
    assert_eq!(
        summary(&outcome, alice),
        [
            "ended /p/team AccessChanged",
            "ended /p/team/sub AccessChanged"
        ]
    );
    assert!(feed.hub.folders_of(alice).is_empty());
}

#[tokio::test]
async fn removing_an_anchor_with_an_acl_does_the_same() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/team/doc.md", "x").await;
    app.root().seed_text("/p/other.md", "x").await;
    set_acl(&app, "/p/team", &["bob"]).await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.connect(reader("alice"), &["/p", "/p/team"]);

    delete_anchor(&app, "/p/team").await;
    let outcome = feed.check().await;
    assert_eq!(
        summary(&outcome, alice),
        ["ended /p/team AccessChanged", "relist /p"]
    );
}

#[tokio::test]
async fn an_anchor_created_or_removed_under_a_subscribed_folder_relists_it() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/f.md", "x").await;
    set_acl(&app, "/p", &["alice"]).await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.connect(reader("alice"), &["/p"]);
    let carol = feed.connect(reader("carol"), &["/p"]);

    put_anchor(&app, "/p/new").await;
    let outcome = feed.check().await;
    assert_eq!(summary(&outcome, alice), ["relist /p"]);
    assert_eq!(summary(&outcome, carol), none(), "carol cannot see /p");

    delete_anchor(&app, "/p/new").await;
    let outcome = feed.check().await;
    assert_eq!(summary(&outcome, alice), ["relist /p"]);
    assert_eq!(summary(&outcome, carol), none());
}

#[tokio::test]
async fn acl_policy_and_purge_rows_give_no_content_lines() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/d/f.md", "x").await;
    let mut feed = Feed::new(&app).await;
    let root = feed.connect(admin("root"), &["/p", "/p/d"]);

    set_acl(&app, "/p/d", &["alice"]).await;
    put_anchor(&app, "/p/anchor").await;
    app.owner_sql(
        "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id, actor)
         VALUES ($1, gen_random_uuid(), gen_random_uuid(), 'purge', '/p/d/f.md',
                 gen_random_uuid(), 'test')",
    )
    .await;
    let outcome = feed.check().await;

    let content: Vec<&Line> = lines_of(&outcome, root)
        .iter()
        .filter(|line| matches!(line, Line::Entry { .. } | Line::Gone { .. }))
        .collect();
    assert!(content.is_empty(), "{content:?}");
    assert_eq!(
        summary(&outcome, root),
        ["ended /p/d AccessChanged", "relist /p"]
    );
}

#[tokio::test]
async fn relist_counts_only_lines_that_passed_the_filter() {
    const UNREADABLE: usize = COLLAPSE_ABOVE + 1;
    let app = TestApp::spawn().await;
    app.db_make_carrier("/p", &[]).await;
    for name in ["r1.md", "r2.md"] {
        let path = format!("/p/{name}");
        app.root().seed_text(&path, "x").await;
        app.db_make_carrier(&path, &[("tenant", "*", true, false)])
            .await;
    }
    let mut feed = Feed::new(&app).await;
    let alice = feed.connect(reader("alice"), &["/p"]);
    let root = feed.connect(admin("root"), &["/p"]);

    app.root().seed_text("/p/r1.md", "y").await;
    app.root().seed_text("/p/r2.md", "y").await;
    for at in 0..UNREADABLE {
        app.root().seed_text(&format!("/p/h{at}.md"), "x").await;
    }
    let outcome = feed.check().await;
    assert_eq!(
        summary(&outcome, alice),
        ["entry /p/r1.md", "entry /p/r2.md"]
    );
    assert_eq!(summary(&outcome, root), ["relist /p"]);
}

#[tokio::test]
async fn two_tokens_of_one_principal_get_their_own_lines() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/secret/old.md", "x").await;
    app.db_make_carrier("/p/secret", &[]).await;
    let mut feed = Feed::new(&app).await;
    let as_admin = feed.connect(admin("alice"), &["/p/secret"]);
    let as_reader = feed.connect(reader("alice"), &["/p/secret"]);

    app.root().seed_text("/p/secret/f.md", "x").await;
    let outcome = feed.check().await;
    assert_eq!(summary(&outcome, as_admin), ["entry /p/secret/f.md"]);
    assert_eq!(summary(&outcome, as_reader), none());
}

#[tokio::test]
async fn ten_connections_of_one_caller_cost_one_stat() {
    const CONNECTIONS: usize = 10;
    let (app, role) = spawn_counting().await;
    app.root().seed_text("/p/warm.md", "x").await;
    let mut feed = Feed::new(&app).await;
    let conns: Vec<ConnectionId> = (0..CONNECTIONS)
        .map(|_| feed.connect(reader("alice"), &["/p"]))
        .collect();
    // The first run of a statement on a connection may look up types first.
    app.root().seed_text("/p/warm.md", "y").await;
    feed.check().await;

    app.root().seed_text("/p/f.md", "x").await;
    reset_statements_of(&app, role).await;
    let outcome = feed.check().await;
    for conn in &conns {
        assert_eq!(summary(&outcome, *conn), ["entry /p/f.md"]);
    }
    // Every group's stat runs inside one call of the group function; one group means one
    // stat.
    assert_eq!(outcome.groups_read.len(), 1, "one caller, one group");
    let statements = statements_of(&app, role).await;
    let calls: i64 = statements
        .iter()
        .filter(|(query, _)| query.contains("mindmount_feed_groups"))
        .map(|(_, calls)| calls)
        .sum();
    assert_eq!(calls, 1, "{statements:#?}");
}

#[tokio::test]
async fn a_change_between_the_cursor_and_the_subscribe_comes_in_the_catch_up_and_not_twice() {
    let app = TestApp::spawn().await;
    let mut feed = Feed::new(&app).await;
    feed.connect(reader("bob"), &["/elsewhere"]);
    let alice = feed.register(reader("alice"));
    let cursor = feed.since.clone();

    app.root().seed_text("/p/f.md", "x").await;
    let outcome = feed.check().await;
    assert_eq!(summary(&outcome, alice), none(), "not subscribed yet");

    let outcome = feed
        .check_with(vec![PendingSubscribe {
            conn: alice,
            folders: paths(&["/p"]),
            cursor,
        }])
        .await;
    assert_eq!(summary(&outcome, alice), ["entry /p/f.md"]);
    assert_eq!(outcome.confirmed, [(alice, paths(&["/p"]), Vec::new())]);
    assert!(outcome.start_overs.is_empty());

    let outcome = feed.check().await;
    assert_eq!(summary(&outcome, alice), none(), "not twice");
}

#[tokio::test]
async fn a_cursor_ahead_of_the_database_is_start_over() {
    let app = TestApp::spawn().await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.connect(reader("alice"), &["/held"]);
    let xmax = feed.since.xmax() + 1_000_000;
    let future = FeedSnapshot::parse(app.state.db.pool(), &format!("{xmax}:{xmax}:"))
        .await
        .unwrap()
        .unwrap();

    let outcome = feed
        .check_with(vec![PendingSubscribe {
            conn: alice,
            folders: paths(&["/p"]),
            cursor: future,
        }])
        .await;
    assert_eq!(outcome.start_overs, [alice]);
    assert!(outcome.confirmed.is_empty());
    assert!(
        feed.hub.folders_of(alice).is_empty(),
        "the mount drops every subscription"
    );
}

#[tokio::test]
async fn after_a_check_the_connection_has_no_tenant_set() {
    let app = TestApp::spawn_with(|config| config.limits.database.db_max_connections = 1).await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.connect(reader("alice"), &["/p"]);
    app.root().seed_text("/p/f.md", "x").await;
    let outcome = feed.check().await;
    assert_eq!(
        summary(&outcome, alice),
        ["entry /p/f.md"],
        "the check set a tenant"
    );

    let tenant: Option<String> =
        sqlx::query_scalar("SELECT nullif(current_setting('mindmount.tenant', true), '')")
            .fetch_one(app.state.db.pool())
            .await
            .unwrap();
    assert_eq!(tenant, None);
}

/// A token whose group claim holds a NUL character: Postgres cannot take the value, so the
/// reads of this caller's group fail, and only this group's.
fn failing_reader(principal: &str) -> Caller {
    Caller {
        groups: vec!["bad\0group".to_owned()],
        ..reader(principal)
    }
}

/// One call reads every group; a group whose reads fail gets no lines and loses its folders,
/// and the other groups get theirs.
#[tokio::test]
async fn a_group_whose_reads_fail_gets_no_lines_and_the_others_get_theirs() {
    let app = TestApp::spawn().await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.connect(reader("alice"), &["/p"]);
    let mallory = feed.connect(failing_reader("mallory"), &["/p"]);
    app.root().seed_text("/p/f.md", "x").await;
    let outcome = feed.check().await;

    assert_eq!(summary(&outcome, alice), ["entry /p/f.md"]);
    assert_eq!(summary(&outcome, mallory), none());
    let [failed] = &outcome.failed_groups[..] else {
        panic!("one failed group: {:?}", outcome.failed_groups)
    };
    assert_eq!(failed.conns, [mallory]);
    assert_eq!(failed.sqlstate, "22P05", "an untranslatable character");
    assert!(
        feed.hub.folders_of(mallory).is_empty(),
        "its folders are dropped"
    );
    assert_eq!(feed.hub.folders_of(alice), paths(&["/p"]));
    assert_eq!(outcome.groups_read.len(), 1);
}

/// The group call sets each group's tenant and puts the setting back, even when a group
/// fails; the check's transaction ends with a rollback.
#[tokio::test]
async fn after_a_check_whose_group_failed_the_connection_has_no_tenant_set() {
    let app = TestApp::spawn_with(|config| config.limits.database.db_max_connections = 1).await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.connect(reader("alice"), &["/p"]);
    feed.connect(failing_reader("mallory"), &["/p"]);
    app.root().seed_text("/p/f.md", "x").await;
    let outcome = feed.check().await;
    assert_eq!(summary(&outcome, alice), ["entry /p/f.md"]);
    assert_eq!(outcome.failed_groups.len(), 1);

    let tenant: Option<String> =
        sqlx::query_scalar("SELECT nullif(current_setting('mindmount.tenant', true), '')")
            .fetch_one(app.state.db.pool())
            .await
            .unwrap();
    assert_eq!(tenant, None);
}

/// A `link` refusal would tell that a link exists where the stat route answers "not found",
/// so it is given only to a token that can see the link.
#[tokio::test]
async fn a_link_the_token_cannot_see_is_not_refused() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/pub/x.md", "x").await;
    app.root().seed_text("/secret/s.md", "x").await;
    link(&app, "/secret/l", "/pub").await;
    app.db_make_carrier("/secret", &[]).await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.register(reader("alice"));
    let root = feed.register(admin("root"));
    let cursor = feed.since.clone();
    let subscribe = |conn| PendingSubscribe {
        conn,
        folders: paths(&["/secret/l/x"]),
        cursor: cursor.clone(),
    };

    let outcome = feed
        .check_with(vec![subscribe(alice), subscribe(root)])
        .await;
    assert_eq!(
        outcome.confirmed,
        [
            (alice, paths(&["/secret/l/x"]), Vec::new()),
            (
                root,
                Vec::new(),
                vec![Refused {
                    path: p("/secret/l/x"),
                    reason: RefuseReason::Link,
                }],
            ),
        ],
        "accepted like any unreadable folder for alice, refused for the admin"
    );
}

/// A cursor from another instance can be ahead of this instance's last snapshot and behind
/// the check's: the check's own read from that last snapshot covers every row after it.
#[tokio::test]
async fn a_cursor_between_the_last_check_and_this_one_needs_no_catch_up() {
    let app = TestApp::spawn().await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.register(reader("alice"));
    app.root().seed_text("/p/a.md", "x").await;
    let cursor = FeedSnapshot::current(app.state.db.pool()).await.unwrap();
    app.root().seed_text("/p/b.md", "x").await;
    assert!(cursor.xmax() > feed.since.xmax());

    let outcome = feed
        .check_with(vec![PendingSubscribe {
            conn: alice,
            folders: paths(&["/p"]),
            cursor,
        }])
        .await;
    let lines = summary(&outcome, alice);
    assert_eq!(
        lines.iter().filter(|line| *line == "entry /p/b.md").count(),
        1,
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .all(|line| line == "entry /p/b.md" || line == "entry /p/a.md"),
        "{lines:?}"
    );
    assert!(outcome.start_overs.is_empty());
    assert_eq!(outcome.confirmed, [(alice, paths(&["/p"]), Vec::new())]);
}

/// An ending tells a token that something changed at a path, so it goes only to a token that
/// could read the affected node before or after the change: the row's carrier, its old
/// carrier or the node's current carrier. Any other token gets nothing, not even an ending,
/// and keeps its subscription: nothing it can see changed below the row, and its later lines
/// are filtered by carrier as usual.
#[tokio::test]
async fn an_ending_reaches_only_a_token_that_can_read_the_row_before_or_after() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/pub/y/p.md", "x").await;
    app.root().seed_text("/secret/x/f.md", "x").await;
    app.db_make_carrier("/secret", &[]).await;
    let mut feed = Feed::new(&app).await;
    let folders = ["/secret/x", "/secret/l/y"];
    let alice = feed.connect(reader("alice"), &folders);
    let root = feed.connect(admin("root"), &folders);

    link(&app, "/secret/l", "/pub").await;
    set_acl(&app, "/secret/x", &["bob"]).await;
    let outcome = feed.check().await;
    assert_eq!(
        summary(&outcome, alice),
        none(),
        "a token that can read neither carrier learns nothing"
    );
    for folder in folders {
        assert!(feed.hub.holds(alice, &p(folder)), "{folder} is kept");
    }
    assert_eq!(
        summary(&outcome, root),
        ["ended /secret/l/y Link", "ended /secret/x AccessChanged"],
        "the admin token sees both"
    );

    set_acl(&app, "/secret", &["alice"]).await;
    let outcome = feed.check().await;
    assert_eq!(
        summary(&outcome, alice),
        [
            "ended /secret/l/y AccessChanged",
            "ended /secret/x AccessChanged"
        ],
        "the grant makes the new carrier readable: the kept subscriptions end now"
    );
}

/// A link under a folder the token cannot read cannot be followed (a link's own carrier must
/// be readable to use it), so it changes nothing the token sees there, through the real
/// routes, and the feed tells it nothing either.
#[tokio::test]
async fn a_link_under_an_unreadable_folder_to_a_readable_one_ends_nothing_for_the_token() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/pub/x/a.md", "x").await;
    app.root().seed_text("/secret/s.md", "x").await;
    app.db_make_carrier("/secret", &[]).await;
    let alice = app.user("alice");
    let seen = async || {
        let stat = alice.stat("/secret/l/x").await.status().as_u16();
        let list = alice
            .request(Method::GET, "/v1/list")
            .query(&[("path", "/secret/l/x")])
            .send()
            .await
            .unwrap()
            .status()
            .as_u16();
        (stat, list)
    };
    assert_eq!(seen().await, (404, 404), "before the link");
    let mut feed = Feed::new(&app).await;
    let subscribed = feed.connect(reader("alice"), &["/secret/l/x"]);

    link(&app, "/secret/l", "/pub").await;
    assert_eq!(seen().await, (404, 404), "after the link: no change");
    let outcome = feed.check().await;
    assert_eq!(summary(&outcome, subscribed), none());
    assert!(feed.hub.holds(subscribed, &p("/secret/l/x")));
}

/// A link created, moved or removed at or above a subscribed folder ends the subscription
/// with `ended {link}` (decision 4). Such a folder gets nothing else from that check.
#[tokio::test]
async fn a_link_created_moved_or_removed_at_or_above_a_subscribed_folder_ends_it() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/real/sub/a.md", "x").await;
    app.root().seed_text("/m/keep.md", "x").await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.connect(reader("alice"), &["/l", "/l/sub"]);

    link(&app, "/l", "/real").await;
    let outcome = feed.check().await;
    assert_eq!(
        summary(&outcome, alice),
        ["ended /l Link", "ended /l/sub Link"],
        "created"
    );
    assert!(feed.hub.folders_of(alice).is_empty());

    feed.hub.subscribe(alice, &paths(&["/l", "/m/l/sub"]));
    move_path(&app, "/l", "/m/l").await;
    let outcome = feed.check().await;
    assert_eq!(
        summary(&outcome, alice),
        ["ended /l Link", "ended /m/l/sub Link"],
        "moved: from its old path and onto the new one"
    );

    feed.hub.subscribe(alice, &paths(&["/m/l"]));
    let removed = app
        .root()
        .request(Method::DELETE, "/v1/links")
        .query(&[("path", "/m/l")])
        .send()
        .await
        .unwrap();
    assert!(removed.status().is_success(), "{}", removed.status());
    let outcome = feed.check().await;
    assert_eq!(summary(&outcome, alice), ["ended /m/l Link"], "removed");
}

/// A folder the connection holds already and its own catch-up ends leaves the hub with the
/// ending, so no later line goes to it.
#[tokio::test]
async fn a_held_folder_ended_by_its_own_catch_up_leaves_the_hub() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/team/doc.md", "x").await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.register(reader("alice"));
    let cursor = feed.since.clone();
    set_acl(&app, "/p/team", &["alice"]).await;
    feed.check().await;
    feed.hub.subscribe(alice, &paths(&["/p/team"]));

    let outcome = feed
        .check_with(vec![PendingSubscribe {
            conn: alice,
            folders: paths(&["/p/team"]),
            cursor,
        }])
        .await;
    assert_eq!(summary(&outcome, alice), ["ended /p/team AccessChanged"]);
    assert_eq!(outcome.confirmed, [(alice, Vec::new(), Vec::new())]);
    assert!(!feed.hub.holds(alice, &p("/p/team")));
}

/// An ACL edited in place keeps its carrier: the token that loses access reads none of the
/// row's carriers now, but could at its last read (its subscribe), so it hears of it. A token
/// that never could is told nothing and keeps its subscription.
#[tokio::test]
async fn a_revoke_in_place_ends_only_for_the_token_that_could_read_before() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/team/doc.md", "x").await;
    set_acl(&app, "/p/team", &["alice"]).await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.register(reader("alice"));
    let carol = feed.register(reader("carol"));
    let cursor = feed.since.clone();
    let subscribe = |conn| PendingSubscribe {
        conn,
        folders: paths(&["/p/team"]),
        cursor: cursor.clone(),
    };
    feed.check_with(vec![subscribe(alice), subscribe(carol)])
        .await;

    set_acl(&app, "/p/team", &["bob"]).await;
    let outcome = feed.check().await;
    assert_eq!(summary(&outcome, alice), ["ended /p/team AccessChanged"]);
    assert_eq!(summary(&outcome, carol), none());
    assert!(feed.hub.holds(carol, &p("/p/team")));
}
