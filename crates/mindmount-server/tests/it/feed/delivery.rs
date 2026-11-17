//! The check task's inbox and delivery (spec Design §3): connections send commands, the task
//! owns the hub, and each connection gets its frames through its own bounded queue. Each
//! test drives a task of its own `Feed`, not the test server's, so no other check runs it.

use crate::common;

use common::{TestApp, p, reset_statements_of, spawn_counting, statements_of};
use mindmount_proto::feed::{Line, ServerMessage};
use mindmount_proto::path::FsPath;
use mindmount_server::app::AppState;
use mindmount_server::auth::{Caller, Scopes};
use mindmount_server::db::Db;
use mindmount_server::feed::hub::ConnectionId;
use mindmount_server::feed::rows::FeedSnapshot;
use mindmount_server::feed::task::{
    CheckTask, Command, FAILED_CHECKS_BEFORE_RESTART, Feed, GROUP_FAILURES_BEFORE_CLOSE, Outbound,
    SEND_QUEUE_MESSAGES, queue,
};
use tokio::sync::mpsc;

const ALICE: ConnectionId = ConnectionId(1);
const ALICE_AGAIN: ConnectionId = ConnectionId(2);

fn reader(principal: &str) -> Caller {
    Caller {
        principal: principal.to_owned(),
        groups: Vec::new(),
        scopes: Scopes::parse("fs:read fs:write"),
        paths: None,
    }
}

struct Driven {
    feed: Feed,
    task: CheckTask,
}

impl Driven {
    fn new() -> Self {
        let feed = Feed::new();
        let task = feed.take_task().expect("a new feed has its task");
        Self { feed, task }
    }

    async fn register(&self, app: &TestApp, conn: ConnectionId) -> mpsc::Receiver<Outbound> {
        self.register_as(app, conn, reader("alice")).await
    }

    async fn register_as(
        &self,
        app: &TestApp,
        conn: ConnectionId,
        caller: Caller,
    ) -> mpsc::Receiver<Outbound> {
        let (sender, receiver) = queue();
        self.feed.send(Command::Register {
            conn,
            tenant: app.tenant_id().await,
            caller,
            queue: sender,
        });
        receiver
    }

    async fn subscribe(&self, app: &TestApp, conn: ConnectionId, folders: &[&str]) {
        let cursor = self.feed.hello_cursor(app.state.db.pool()).await.unwrap();
        self.feed.send(Command::Subscribe {
            conn,
            folders: folders.iter().map(|folder| p(folder)).collect(),
            cursor,
        });
    }

    /// The mount subscribes `folder` again from the `start_over` cursor in `got`.
    async fn resubscribe(&self, app: &TestApp, conn: ConnectionId, got: &[Outbound], folder: &str) {
        let Some(ServerMessage::StartOver { cursor }) = messages(got)
            .into_iter()
            .find(|message| matches!(message, ServerMessage::StartOver { .. }))
        else {
            panic!("no start_over in {got:?}")
        };
        let cursor = FeedSnapshot::parse(app.state.db.pool(), &cursor)
            .await
            .unwrap()
            .unwrap();
        self.feed.send(Command::Subscribe {
            conn,
            folders: vec![p(folder)],
            cursor,
        });
    }
}

/// An app state whose database pool is closed: every statement fails, a snapshot included.
async fn closed_pool(app: &TestApp) -> AppState {
    let broken_db = Db::connect(&common::env().app_db_url, 1).await.unwrap();
    broken_db.pool().close().await;
    AppState {
        db: broken_db,
        ..app.state.clone()
    }
}

/// Catch-up statements of `role` so far.
async fn catch_ups(app: &TestApp, role: u32) -> i64 {
    statements_of(app, role)
        .await
        .iter()
        .filter(|(query, _)| query.contains("pg_visible_in_snapshot"))
        .map(|(_, calls)| calls)
        .sum()
}

/// Everything queued so far.
fn queued(receiver: &mut mpsc::Receiver<Outbound>) -> Vec<Outbound> {
    let mut items = Vec::new();
    while let Ok(item) = receiver.try_recv() {
        items.push(item);
    }
    items
}

fn messages(items: &[Outbound]) -> Vec<ServerMessage> {
    items
        .iter()
        .map(|item| match item {
            Outbound::Frame(bytes) => serde_json::from_str(bytes.as_str()).unwrap(),
            Outbound::Cursor { cursor, .. } => ServerMessage::Cursor {
                cursor: cursor.clone(),
                age_ms: 0,
            },
            Outbound::Slow | Outbound::Failed => panic!("unexpected end in {items:?}"),
        })
        .collect()
}

fn kinds(items: &[Outbound]) -> Vec<&'static str> {
    messages(items)
        .iter()
        .map(|message| match message {
            ServerMessage::Hello { .. } => "hello",
            ServerMessage::Lines { .. } => "lines",
            ServerMessage::Confirmed { .. } => "confirmed",
            ServerMessage::Cursor { .. } => "cursor",
            ServerMessage::StartOver { .. } => "start_over",
            ServerMessage::GoingAway { .. } => "going_away",
        })
        .collect()
}

#[tokio::test]
async fn a_check_queues_lines_then_confirmed_then_cursor_and_shares_the_bytes() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/before.md", "x").await;
    let mut driven = Driven::new();
    let cursor_before = driven.feed.hello_cursor(app.state.db.pool()).await.unwrap();
    let mut alice = driven.register(&app, ALICE).await;
    let mut again = driven.register(&app, ALICE_AGAIN).await;
    app.root().seed_text("/p/caught-up.md", "x").await;
    for conn in [ALICE, ALICE_AGAIN] {
        driven.feed.send(Command::Subscribe {
            conn,
            folders: vec![p("/p")],
            cursor: cursor_before.clone(),
        });
    }
    driven.task.check(&app.state).await;

    let first = queued(&mut alice);
    assert_eq!(kinds(&first), ["lines", "confirmed", "cursor"]);
    let ServerMessage::Lines { lines } = &messages(&first)[0] else {
        unreachable!()
    };
    assert!(
        matches!(&lines[..], [Line::Entry { path, .. }] if path.as_str() == "/p/caught-up.md"),
        "{lines:?}"
    );
    let second = queued(&mut again);
    assert_eq!(kinds(&second), ["lines", "confirmed", "cursor"]);
    let shared = |items: &[Outbound], at: usize| match &items[at] {
        Outbound::Frame(bytes) => bytes.as_str().as_ptr(),
        Outbound::Cursor { .. } | Outbound::Slow | Outbound::Failed => unreachable!(),
    };
    assert_eq!(
        shared(&first, 0),
        shared(&second, 0),
        "one lines frame per caller"
    );
    // The cursor is serialized by each connection as it writes it, from one snapshot.
    assert_eq!(first[2], second[2], "one cursor per check");

    app.root().seed_text("/p/next.md", "x").await;
    driven.feed.send(Command::Unsubscribe {
        conn: ALICE_AGAIN,
        folders: vec![p("/p")],
    });
    driven.task.check(&app.state).await;
    assert_eq!(kinds(&queued(&mut alice)), ["lines", "cursor"]);
    assert_eq!(
        kinds(&queued(&mut again)),
        ["cursor"],
        "an unsubscribed folder gets nothing"
    );

    driven.feed.send(Command::Drop { conn: ALICE_AGAIN });
    driven.task.check(&app.state).await;
    assert_eq!(kinds(&queued(&mut alice)), ["cursor"]);
    assert!(queued(&mut again).is_empty());
    assert!(
        again.recv().await.is_none(),
        "a dropped connection's queue closes"
    );
}

#[tokio::test]
async fn a_full_queue_gets_slow_and_the_connection_is_dropped() {
    let app = TestApp::spawn().await;
    let mut driven = Driven::new();
    let (sender, mut receiver) = queue();
    let filler = sender.clone();
    driven.feed.send(Command::Register {
        conn: ALICE,
        tenant: app.tenant_id().await,
        caller: reader("alice"),
        queue: sender,
    });
    driven.subscribe(&app, ALICE, &["/p"]).await;
    for _ in 0..SEND_QUEUE_MESSAGES {
        filler.try_send(Outbound::Frame("x".into())).unwrap();
    }
    drop(filler);

    driven.task.check(&app.state).await;
    let items = queued(&mut receiver);
    assert_eq!(items.len(), SEND_QUEUE_MESSAGES + 1);
    assert_eq!(items.last(), Some(&Outbound::Slow));
    assert_eq!(driven.task.hub().connection_count(), 0);
    assert!(receiver.recv().await.is_none(), "nothing more is sent");
}

#[tokio::test]
async fn a_failed_check_keeps_the_pending_subscribes() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/seed.md", "x").await;
    let mut driven = Driven::new();
    let mut alice = driven.register(&app, ALICE).await;
    driven.subscribe(&app, ALICE, &["/p"]).await;

    driven.task.check(&closed_pool(&app).await).await;
    assert!(
        queued(&mut alice).is_empty(),
        "a failed check sends nothing"
    );

    driven.task.check(&app.state).await;
    let items = queued(&mut alice);
    assert_eq!(kinds(&items), ["confirmed", "cursor"]);
    assert_eq!(
        messages(&items)[0],
        ServerMessage::Confirmed {
            folders: vec![p("/p")],
            refused: Vec::new(),
        }
    );
}

#[tokio::test]
async fn hello_keeps_one_snapshot_until_the_hub_empties() {
    let app = TestApp::spawn().await;
    let mut driven = Driven::new();
    let pool = app.state.db.pool();
    let first = driven.feed.hello_cursor(pool).await.unwrap();
    app.root().seed_text("/moved-on.md", "x").await;
    assert_eq!(driven.feed.hello_cursor(pool).await.unwrap(), first);

    driven.task.check(&app.state).await;
    let after = driven.feed.hello_cursor(pool).await.unwrap();
    assert!(
        after.xmax() > first.xmax(),
        "an empty hub forgets its snapshot"
    );
}

/// The catch-up is one statement per subscribe, whatever its folder count, and subscribes of
/// one connection from one cursor merge into one.
#[tokio::test]
async fn a_subscribe_of_fifty_folders_runs_one_catch_up() {
    let (app, role) = spawn_counting().await;
    let mut driven = Driven::new();
    let mut alice = driven.register(&app, ALICE).await;
    let folders: Vec<FsPath> = (0..50).map(|at| p(&format!("/f{at}"))).collect();
    // The first run of a statement on a connection may look up types first.
    driven.subscribe(&app, ALICE, &["/warm"]).await;
    driven.task.check(&app.state).await;

    let cursor = driven.feed.hello_cursor(app.state.db.pool()).await.unwrap();
    reset_statements_of(&app, role).await;
    driven.feed.send(Command::Subscribe {
        conn: ALICE,
        folders: folders.clone(),
        cursor: cursor.clone(),
    });
    driven.task.check(&app.state).await;
    assert_eq!(catch_ups(&app, role).await, 1);

    reset_statements_of(&app, role).await;
    for half in folders.chunks(25) {
        driven.feed.send(Command::Subscribe {
            conn: ALICE,
            folders: half.to_vec(),
            cursor: cursor.clone(),
        });
    }
    driven.task.check(&app.state).await;
    assert_eq!(
        catch_ups(&app, role).await,
        1,
        "two subscribes from one cursor merge"
    );
    let confirmed: Vec<ServerMessage> = messages(&queued(&mut alice))
        .into_iter()
        .filter(|message| matches!(message, ServerMessage::Confirmed { .. }))
        .collect();
    assert_eq!(
        confirmed.len(),
        3,
        "warm-up, the fifty, the merged two halves"
    );
}

/// A token whose group claim holds a NUL character: Postgres cannot take the value, so every
/// read of this caller's group fails, and only this group's.
fn failing_caller() -> Caller {
    Caller {
        groups: vec!["bad\0group".to_owned()],
        ..reader("mallory")
    }
}

/// A group whose reads fail gets `start_over` twice, then its connection is closed with 1011
/// at the third failure in a row, while another caller's connection gets its lines and every
/// cursor. The failing caller's reads fail at its subscribe already (its folders' stat), so
/// each resubscribe is one failed check of its group.
#[tokio::test]
async fn a_group_that_fails_three_checks_in_a_row_is_closed_with_1011() {
    const MALLORY: ConnectionId = ConnectionId(3);
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/seed.md", "x").await;
    let mut driven = Driven::new();
    let mut alice = driven.register(&app, ALICE).await;
    let mut mallory = driven.register_as(&app, MALLORY, failing_caller()).await;
    driven.subscribe(&app, ALICE, &["/p"]).await;
    driven.task.check(&app.state).await;
    assert_eq!(kinds(&queued(&mut alice)), ["confirmed", "cursor"]);
    queued(&mut mallory);
    driven.subscribe(&app, MALLORY, &["/p"]).await;

    for round in 1..=GROUP_FAILURES_BEFORE_CLOSE {
        app.root().seed_text(&format!("/p/f{round}.md"), "x").await;
        driven.task.check(&app.state).await;
        assert_eq!(
            kinds(&queued(&mut alice)),
            ["lines", "cursor"],
            "round {round}: the other caller is served"
        );
        let got = queued(&mut mallory);
        if round < GROUP_FAILURES_BEFORE_CLOSE {
            assert_eq!(kinds(&got), ["start_over", "cursor"], "round {round}");
            assert!(driven.task.hub().folders_of(MALLORY).is_empty());
            driven.resubscribe(&app, MALLORY, &got, "/p").await;
        } else {
            assert!(
                matches!(&got[..], [.., Outbound::Failed]),
                "round {round}: closed with 1011, got {got:?}"
            );
            assert!(driven.task.hub().connection(MALLORY).is_none());
        }
    }
    app.root().seed_text("/p/after.md", "x").await;
    driven.task.check(&app.state).await;
    assert_eq!(kinds(&queued(&mut alice)), ["lines", "cursor"]);
}

/// A check whose read is over `feed.check_row_limit` does nothing else: the instance takes the
/// check's fresh snapshot, and every connection is answered `start_over` from it, with its
/// folders and pending subscribes dropped.
#[tokio::test]
async fn a_read_over_the_row_limit_starts_every_connection_over_from_a_fresh_snapshot() {
    /// Rows past the limit: other tests' rows come in too, so only the floor is known.
    const OVER: usize = 3;
    let app = TestApp::spawn_with(|config| config.feed.check_row_limit = OVER).await;
    app.root().seed_text("/p/seed.md", "x").await;
    app.root().seed_text("/q/seed.md", "x").await;
    let mut driven = Driven::new();
    let mut alice = driven.register(&app, ALICE).await;
    let mut again = driven.register(&app, ALICE_AGAIN).await;
    driven.subscribe(&app, ALICE, &["/p"]).await;
    driven.subscribe(&app, ALICE_AGAIN, &["/q"]).await;
    driven.task.check(&app.state).await;
    queued(&mut alice);
    queued(&mut again);
    let before = driven.feed.hello_cursor(app.state.db.pool()).await.unwrap();

    for n in 0..=OVER {
        app.root().seed_text(&format!("/p/f{n}.md"), "x").await;
    }
    driven.task.check(&app.state).await;

    let fresh = driven.feed.hello_cursor(app.state.db.pool()).await.unwrap();
    assert!(
        fresh.xmax() > before.xmax(),
        "a fresh snapshot: {before:?} → {fresh:?}"
    );
    for receiver in [&mut alice, &mut again] {
        let got = queued(receiver);
        assert_eq!(kinds(&got), ["start_over"], "{got:?}");
        assert_eq!(
            messages(&got)[0],
            ServerMessage::StartOver {
                cursor: fresh.as_str().to_owned()
            }
        );
    }
    assert!(driven.task.hub().folders_of(ALICE).is_empty());
    assert!(driven.task.hub().folders_of(ALICE_AGAIN).is_empty());
}

/// A subscribe left with no folder (every one unsubscribed before its check), or sent with
/// none, runs no catch-up and gets no `confirmed`.
#[tokio::test]
async fn a_subscribe_with_no_folders_left_runs_no_catch_up() {
    let (app, role) = spawn_counting().await;
    app.root().seed_text("/held/seed.md", "x").await;
    let mut driven = Driven::new();
    let mut alice = driven.register(&app, ALICE).await;
    driven.subscribe(&app, ALICE, &["/held"]).await;
    driven.task.check(&app.state).await;
    queued(&mut alice);

    reset_statements_of(&app, role).await;
    driven.subscribe(&app, ALICE, &["/p"]).await;
    driven.feed.send(Command::Unsubscribe {
        conn: ALICE,
        folders: vec![p("/p")],
    });
    driven.subscribe(&app, ALICE, &[]).await;
    driven.task.check(&app.state).await;
    assert_eq!(catch_ups(&app, role).await, 0);
    assert_eq!(kinds(&queued(&mut alice)), ["cursor"]);
}

/// A group can fail more than once in one check (here two subscribes of one connection,
/// from two cursors, each fail their reads): that is one failed check of the group, not two,
/// so a close with 1011 still takes three checks in a row.
#[tokio::test]
async fn a_group_failing_twice_in_one_check_counts_one_failure() {
    const MALLORY: ConnectionId = ConnectionId(3);
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/seed.md", "x").await;
    let mut driven = Driven::new();
    let mut alice = driven.register(&app, ALICE).await;
    driven.subscribe(&app, ALICE, &["/p"]).await;
    driven.task.check(&app.state).await;
    queued(&mut alice);
    let mut mallory = driven.register_as(&app, MALLORY, failing_caller()).await;
    let older = driven.feed.hello_cursor(app.state.db.pool()).await.unwrap();
    app.root().seed_text("/q/seed.md", "x").await;
    let newer = FeedSnapshot::current(app.state.db.pool()).await.unwrap();
    for (folder, cursor) in [("/p", older), ("/q", newer)] {
        driven.feed.send(Command::Subscribe {
            conn: MALLORY,
            folders: vec![p(folder)],
            cursor,
        });
    }
    driven.task.check(&app.state).await;
    let got = queued(&mut mallory);
    assert_eq!(kinds(&got), ["start_over", "cursor"]);

    driven.resubscribe(&app, MALLORY, &got, "/p").await;
    driven.task.check(&app.state).await;
    let got = queued(&mut mallory);
    assert!(
        !got.contains(&Outbound::Failed),
        "the second failed check is not the third failure: {got:?}"
    );
    assert_eq!(kinds(&got), ["start_over", "cursor"]);
}

/// A restart that cannot take a snapshot changes nothing, and the next failed check tries it
/// again: otherwise the failures would go on with no restart and no cursor.
#[tokio::test]
async fn a_restart_that_could_not_take_a_snapshot_is_tried_again_at_the_next_failure() {
    let (database_url, _) = common::counting_role().await;
    let role = reqwest::Url::parse(&database_url)
        .unwrap()
        .username()
        .to_owned();
    let app = TestApp::spawn_with(|config| config.database_url = database_url).await;
    app.root().seed_text("/p/seed.md", "x").await;
    let mut driven = Driven::new();
    let mut alice = driven.register(&app, ALICE).await;
    driven.subscribe(&app, ALICE, &["/p"]).await;
    driven.task.check(&app.state).await;
    assert_eq!(kinds(&queued(&mut alice)), ["confirmed", "cursor"]);

    let closed = closed_pool(&app).await;
    for _ in 0..FAILED_CHECKS_BEFORE_RESTART {
        driven.task.check(&closed).await;
    }
    assert!(queued(&mut alice).is_empty(), "no snapshot, so no restart");

    // The check fails without its rights, while a snapshot can be taken.
    let owner = |sql: String| async {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(app.owner_pool().await)
            .await
            .unwrap();
    };
    owner(format!("REVOKE mindmount_app FROM {role}")).await;
    driven.task.check(&app.state).await;
    let got = queued(&mut alice);
    owner(format!("GRANT mindmount_app TO {role}")).await;
    assert_eq!(kinds(&got), ["start_over"]);
}

/// The end the task decides always fits: a group's third failure in a row on a full queue
/// closes it with 1011, not 1013.
#[tokio::test]
async fn a_full_queue_at_a_groups_third_failure_still_closes_with_1011() {
    const MALLORY: ConnectionId = ConnectionId(3);
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/seed.md", "x").await;
    let mut driven = Driven::new();
    let (sender, mut mallory) = queue();
    let filler = sender.clone();
    driven.feed.send(Command::Register {
        conn: MALLORY,
        tenant: app.tenant_id().await,
        caller: failing_caller(),
        queue: sender,
    });
    driven.subscribe(&app, MALLORY, &["/p"]).await;

    for round in 1..=GROUP_FAILURES_BEFORE_CLOSE {
        app.root().seed_text(&format!("/p/f{round}.md"), "x").await;
        let last = round == GROUP_FAILURES_BEFORE_CLOSE;
        if last {
            for _ in 0..SEND_QUEUE_MESSAGES {
                filler.try_send(Outbound::Frame("x".into())).unwrap();
            }
        }
        driven.task.check(&app.state).await;
        let got = queued(&mut mallory);
        if !last {
            driven.resubscribe(&app, MALLORY, &got, "/p").await;
            continue;
        }
        assert_eq!(got.len(), SEND_QUEUE_MESSAGES + 1);
        assert_eq!(got.last(), Some(&Outbound::Failed));
    }
}
