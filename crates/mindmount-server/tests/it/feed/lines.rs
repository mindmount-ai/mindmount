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
use mindmount_proto::path::{FsPath, MAX_PATH_DEPTH};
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

    /// A connection of `caller` that subscribed `folders` through a check, as a mount does:
    /// only the folders its stat shows are confirmed, each with the carrier its view came
    /// through.
    async fn connect_seen(&mut self, caller: Caller, folders: &[&str]) -> ConnectionId {
        let conn = self.register(caller);
        let cursor = self.since.clone();
        self.check_with(vec![PendingSubscribe {
            conn,
            folders: paths(folders),
            cursor,
        }])
        .await;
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
    // Keeps `/p` itself visible once `/p/a` is gone.
    app.root().seed_text("/p/keep.md", "x").await;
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
    app.root().seed_text("/p/a/seed.md", "x").await;
    let mut feed = Feed::new(&app).await;
    let mut narrow = reader("alice");
    narrow.paths = Some(paths(&["/p/a"]));
    // Registered past the subscribe's refusal: its folder, which its stat does not show,
    // ends at its first line.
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
    assert_eq!(
        summary(&outcome, past_refusal),
        ["ended /p AccessChanged"],
        "outside its paths, its stat does not show `/p`: the folder ends, with no line in it"
    );
    assert_eq!(summary(&outcome, subscriber), ["entry /p/a/x.md"]);
}

#[tokio::test]
async fn a_subscribe_is_refused_past_a_link_and_past_the_limit() {
    let app = TestApp::spawn_with(|config| config.feed.max_folders = 3).await;
    app.root().seed_text("/real/x.md", "x").await;
    app.root().seed_text("/real/sub/x.md", "x").await;
    for folder in ["/held", "/a", "/b", "/c"] {
        app.root().seed_text(&format!("{folder}/x.md"), "x").await;
    }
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

/// A grant relists the folders above it (the anchor's own entry changes there). Who is told
/// `ended` below it is the endings table's (`feed::endings`).
#[tokio::test]
async fn a_grant_relists_the_folders_above() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/team/doc.md", "x").await;
    app.root().seed_text("/p/other.md", "x").await;
    set_acl(&app, "/p/team", &["bob"]).await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.connect_seen(reader("alice"), &["/p"]).await;
    assert!(feed.hub.holds(alice, &p("/p")));

    set_acl(&app, "/p/team", &["alice", "bob"]).await;
    let outcome = feed.check().await;
    assert_eq!(summary(&outcome, alice), ["relist /p"]);
}

#[tokio::test]
async fn removing_an_anchor_with_an_acl_ends_below_and_relists_above() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/team/doc.md", "x").await;
    app.root().seed_text("/p/other.md", "x").await;
    set_acl(&app, "/p/team", &["alice"]).await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.connect_seen(reader("alice"), &["/p", "/p/team"]).await;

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
    let alice = feed.connect_seen(reader("alice"), &["/p"]).await;
    let carol = feed.connect_seen(reader("carol"), &["/p"]).await;
    assert!(!feed.hub.holds(carol, &p("/p")), "carol cannot see /p");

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
    let root = feed.connect_seen(admin("root"), &["/p", "/p/d"]).await;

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
/// so it is given only to a token that can see the link; the others get `not_visible`, as
/// for any folder they cannot see.
#[tokio::test]
async fn a_link_the_token_cannot_see_is_refused_not_visible() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/pub/x/a.md", "x").await;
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
            (
                alice,
                Vec::new(),
                vec![Refused {
                    path: p("/secret/l/x"),
                    reason: RefuseReason::NotVisible,
                }],
            ),
            (
                root,
                Vec::new(),
                vec![Refused {
                    path: p("/secret/l/x"),
                    reason: RefuseReason::Link,
                }],
            ),
        ],
        "not visible to alice, like any unreadable folder; refused for the admin"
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

/// A link under a folder the token cannot read cannot be followed (a link's own carrier must
/// be readable to use it), so it changes nothing the token sees there, through the real
/// routes: the folder is `not_visible` before and after, and the feed tells it nothing.
#[tokio::test]
async fn a_link_under_an_unreadable_folder_to_a_readable_one_stays_not_visible() {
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
    let alice_conn = feed.register(reader("alice"));
    let not_visible = vec![Refused {
        path: p("/secret/l/x"),
        reason: RefuseReason::NotVisible,
    }];
    let subscribe = |cursor: FeedSnapshot| PendingSubscribe {
        conn: alice_conn,
        folders: paths(&["/secret/l/x"]),
        cursor,
    };
    let outcome = feed.check_with(vec![subscribe(feed.since.clone())]).await;
    assert_eq!(
        outcome.confirmed,
        [(alice_conn, Vec::new(), not_visible.clone())]
    );

    link(&app, "/secret/l", "/pub").await;
    assert_eq!(seen().await, (404, 404), "after the link: no change");
    let outcome = feed.check_with(vec![subscribe(feed.since.clone())]).await;
    assert_eq!(summary(&outcome, alice_conn), none());
    assert_eq!(outcome.confirmed, [(alice_conn, Vec::new(), not_visible)]);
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

/// A burst like `npm ci` extracting packages: thousands of new files in hundreds of held
/// folders, all in one check.
const BURST_FOLDERS: usize = 500;
const FILES_PER_BURST_FOLDER: usize = 10;

/// The files and their `create` rows of a burst, written in one transaction as the owner.
const SEED_BURST_SQL: &str = "
    WITH files AS (
        INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content_text, content_hash,
                           size_bytes, created_by, modified_by)
        SELECT $1, '/burst/pkg' || i || '/f' || j || '.js', 'file',
               (SELECT acl_node_id FROM nodes WHERE tenant_id = $1 AND path = '/'),
               'x', sha256('x'::bytea), 1, 's', 's'
        FROM generate_series(1, $2) i CROSS JOIN generate_series(1, $3) j
        RETURNING tenant_id, id, path, acl_node_id)
    INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id, actor)
    SELECT tenant_id, gen_random_uuid(), id, 'create', path, acl_node_id, 's' FROM files";

/// The two tests below time a check against the database's statement timeout, and the test
/// binary shares one Postgres: the slow tenant's 50,000-file seed made the burst's check pass
/// its 1 s timeout on a CI runner. They take this lock so they never overlap.
static TIMING_SENSITIVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The stat of a check is linear in its paths: a burst of thousands of new entries in one
/// tenant is read in one check, inside the check's statement timeout (the guard: the
/// group's read fails past it). Comparing every
/// path with every row of its chain made the group call quadratic, and a burst of a few
/// thousand entries passed the timeout and failed every check that retried it.
#[tokio::test]
async fn a_burst_of_thousands_of_new_entries_in_one_tenant_is_read_in_one_check() {
    let _alone = TIMING_SENSITIVE.lock().await;
    let app = TestApp::spawn_with(|config| {
        config.feed.check_statement_timeout = std::time::Duration::from_secs(30)
    })
    .await; // DIAG
    let mut feed = Feed::new(&app).await;
    let folders: Vec<String> = (1..=BURST_FOLDERS)
        .map(|i| format!("/burst/pkg{i}"))
        .collect();
    let folders: Vec<&str> = folders.iter().map(String::as_str).collect();
    let alice = feed.connect(reader("alice"), &folders);
    sqlx::query(SEED_BURST_SQL)
        .bind(feed.tenant)
        .bind(i32::try_from(BURST_FOLDERS).unwrap())
        .bind(i32::try_from(FILES_PER_BURST_FOLDER).unwrap())
        .execute(app.owner_pool().await)
        .await
        .unwrap();

    let started = std::time::Instant::now();
    let outcome = run_once(&app.state, &mut feed.hub, &feed.since, Vec::new()).await;
    let took = started.elapsed();
    assert!(
        took < std::time::Duration::from_millis(900),
        "DIAG burst check took {took:?}"
    ); // DIAG

    let outcome = outcome
        .unwrap_or_else(|error| panic!("the burst's check failed after {took:?}: {error:?}"));
    assert!(
        outcome.failed_groups.is_empty(),
        "the burst's group failed after {took:?}: {:?}",
        outcome.failed_groups
    );
    let entries = lines_of(&outcome, alice)
        .iter()
        .filter(|line| matches!(line, Line::Entry { .. }))
        .count();
    assert_eq!(entries, BURST_FOLDERS * FILES_PER_BURST_FOLDER);
}

/// A statement timeout short enough that the slow tenant's group passes it (its check took
/// about 1 s with a long timeout), and long enough for the check's other statements (the
/// first check, planning them all, took about 130 ms).
const CONTAINED_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);
/// The slow tenant's connection subscribes this many nested folders under an anchor its
/// caller cannot read, above `SEALED_FILES` files it cannot read either: the stat looks below
/// each folder for something readable and reads every file each time, past
/// `CONTAINED_TIMEOUT`, for a handful of paths and no row.
/// The deepest folder the path limit allows, counting `/sealed` itself.
const SEALED_DEPTH: usize = MAX_PATH_DEPTH - 1;
const SEALED_FILES: i64 = 50_000;
/// `$2` files under `$3`, carried by the anchor `/sealed`. Named `z…` to sort after `sealed`: a
/// key check that walks the `(tenant_id, name, path)` index then finds the carrier first.
const SEED_SEALED_SQL: &str = "
    INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content_text, content_hash,
                       size_bytes, created_by, modified_by)
    SELECT $1, $3 || '/z' || i, 'file',
           (SELECT id FROM nodes WHERE tenant_id = $1 AND path = '/sealed'),
           'x', sha256('x'::bytea), 1, 's', 's'
    FROM generate_series(1, $2) i";

fn group_timeouts() -> f64 {
    mindmount_server::telemetry::metrics_handle()
        .render()
        .lines()
        .find_map(|line| {
            line.strip_prefix("mindmount_feed_group_failures_total{reason=\"timeout\"} ")?
                .parse()
                .ok()
        })
        .unwrap_or(0.0)
}

/// One tenant whose group's read passes the statement timeout fails alone. The call reads
/// every subscribing group at once; after the timeout it is read again group by group on the
/// same snapshot: the slow group fails (its connection starts over), and the other tenant's
/// subscribe is confirmed, its held folder gets its lines, and the check ends with a cursor.
#[tokio::test]
async fn a_slow_tenant_fails_only_its_own_group_and_the_others_get_their_lines() {
    let _alone = TIMING_SENSITIVE.lock().await;
    // One pooled connection, warmed by a first check: planning the check's statements on a
    // fresh connection alone could pass `CONTAINED_TIMEOUT`.
    let app = TestApp::spawn_with(|config| {
        config.feed.check_statement_timeout = CONTAINED_TIMEOUT;
        config.limits.database.db_max_connections = 1;
    })
    .await;
    let neighbour = TestApp::spawn().await;
    neighbour.root().seed_text("/q/x.md", "x").await;
    let mut feed = Feed::new(&app).await;
    let slow = feed.register(reader("alice"));
    let quick = ConnectionId(feed.next_conn);
    feed.next_conn += 1;
    feed.hub
        .register(quick, neighbour.tenant_id().await, reader("bob"));
    feed.hub.subscribe(quick, &paths(&["/p"]));
    neighbour.root().seed_text("/p/warm.md", "x").await;
    feed.check().await;
    neighbour.root().seed_text("/p/f.md", "x").await;
    let cursor = feed.since.clone();
    app.db_make_carrier("/sealed", &[]).await;
    let slow_folders: Vec<FsPath> = (1..=SEALED_DEPTH)
        .map(|depth| p(&format!("/sealed{}", "/d".repeat(depth))))
        .collect();
    sqlx::query(SEED_SEALED_SQL)
        .bind(feed.tenant)
        .bind(SEALED_FILES)
        .bind(slow_folders.last().unwrap().as_str())
        .execute(app.owner_pool().await)
        .await
        .unwrap();
    let timeouts_before = group_timeouts();

    let outcome = feed
        .check_with(vec![
            PendingSubscribe {
                conn: slow,
                folders: slow_folders,
                cursor: cursor.clone(),
            },
            PendingSubscribe {
                conn: quick,
                folders: paths(&["/q"]),
                cursor,
            },
        ])
        .await;

    assert_eq!(summary(&outcome, quick), ["entry /p/f.md"]);
    assert!(
        outcome
            .confirmed
            .contains(&(quick, paths(&["/q"]), Vec::new())),
        "{:?}",
        outcome.confirmed
    );
    let [failed] = &outcome.failed_groups[..] else {
        panic!("one failed group: {:?}", outcome.failed_groups)
    };
    assert_eq!(failed.conns, [slow]);
    assert_eq!(failed.sqlstate, "57014", "the statement timeout");
    assert!(group_timeouts() > timeouts_before);
}
