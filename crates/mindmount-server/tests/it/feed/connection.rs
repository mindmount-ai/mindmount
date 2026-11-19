//! The feed websocket, `GET /v1/feed` (spec Design §2 and §3, "Connection lifetime"): what a
//! mount sees on the wire. Each test has its own tenant; a test that changes the instance's
//! settings or its database role runs an instance of its own.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use mindmount_proto::api::{AclEntry, PrincipalType, SetAclRequest};
use mindmount_proto::error::{ApiError, ErrorCode};
use mindmount_proto::feed::{
    GoingAwayReason, Line, MountMessage, RefuseReason, Refused, ServerMessage, close_code,
};
use mindmount_proto::wire::routes;
use mindmount_server::auth::ROOT_PRINCIPAL;
use mindmount_server::db::Db;
use mindmount_server::feed::check::CATCH_UP_ROW_LIMIT;
use tokio::net::{TcpSocket, TcpStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{self, Message};

use super::rows::insert_change;
use crate::common::{self, ADMIN_SCOPES, READ_WRITE_SCOPES, TestApp, p};

/// How long a test waits for one message. Generous: the box running the tests is small and
/// busy.
const WAIT: Duration = Duration::from_secs(30);
/// How long a test waits for a full send queue: thousands of checks must run first.
const SLOW_WAIT: Duration = Duration::from_secs(90);
const POLL: Duration = Duration::from_millis(10);
/// Long folder paths for the full-queue test: 14 segments of 250 bytes, about 3.5 KB.
const LONG_PATH_SEGMENTS: usize = 14;
/// Folders of that test, and rows per batch: at most 100 lines per folder, so none collapse,
/// and about 3.5 MB of lines per batch.
const BIG_FOLDERS: usize = 10;
const BIG_ROWS: usize = 1_000;
const BIG_BATCH_PAUSE: Duration = Duration::from_secs(2);
/// A receive buffer small enough that a reader who stops reading fills it at once.
const SMALL_RECEIVE_BUFFER: u32 = 4096;

/// Who opens the feed: `Root` and `User` send a token minted for them (root with
/// `fs:admin`, a user with `fs:read fs:write`), `Bearer` the given one.
pub(crate) enum Who<'a> {
    Root,
    User(&'a str),
    Bearer(&'a str),
}

enum Got {
    Message(ServerMessage),
    Closed(u16),
}

pub(crate) struct FeedClient {
    pub(crate) socket: WebSocketStream<TcpStream>,
}

/// A refused upgrade: its status and error body.
#[derive(Debug)]
struct Refusal {
    status: u16,
    body: Option<ApiError>,
}

fn request(app: &TestApp, who: &Who<'_>) -> tungstenite::handshake::client::Request {
    let url = format!("{}{}", app.base_url.replacen("http", "ws", 1), routes::FEED);
    let mut request = url.into_client_request().unwrap();
    let token = match who {
        Who::Root => app
            .issuer()
            .token(&app.tenant, ROOT_PRINCIPAL, ADMIN_SCOPES, None),
        Who::User(principal) => app
            .issuer()
            .token(&app.tenant, principal, READ_WRITE_SCOPES, None),
        Who::Bearer(token) => (*token).to_owned(),
    };
    request.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
    );
    request
}

impl FeedClient {
    pub(crate) async fn open(app: &TestApp, who: Who<'_>) -> Self {
        Self::try_open(app, who, TcpSocket::new_v4().unwrap())
            .await
            .expect("the feed opens")
    }

    async fn try_open(app: &TestApp, who: Who<'_>, socket: TcpSocket) -> Result<Self, Refusal> {
        let address: SocketAddr = app.base_url.trim_start_matches("http://").parse().unwrap();
        let stream = socket.connect(address).await.unwrap();
        match tokio_tungstenite::client_async(request(app, &who), stream).await {
            Ok((socket, _)) => Ok(Self { socket }),
            Err(tungstenite::Error::Http(response)) => Err(Refusal {
                status: response.status().as_u16(),
                body: response
                    .body()
                    .as_deref()
                    .and_then(|body| serde_json::from_slice(body).ok()),
            }),
            Err(other) => panic!("the feed upgrade failed: {other}"),
        }
    }

    async fn next(&mut self) -> Got {
        loop {
            let item = tokio::time::timeout(WAIT, self.socket.next())
                .await
                .expect("waited for a feed message");
            match item {
                Some(Ok(Message::Text(text))) => {
                    return Got::Message(serde_json::from_str(text.as_str()).unwrap());
                }
                Some(Ok(Message::Close(frame))) => {
                    return Got::Closed(frame.map_or(0, |frame| frame.code.into()));
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    pub(crate) async fn message(&mut self) -> ServerMessage {
        match self.next().await {
            Got::Message(message) => message,
            Got::Closed(code) => panic!("the feed closed with {code}"),
        }
    }

    pub(crate) async fn hello(&mut self) -> String {
        match self.message().await {
            ServerMessage::Hello { cursor, .. } => cursor,
            other => panic!("expected hello first, got {other:?}"),
        }
    }

    async fn send_text(&mut self, text: &str) {
        self.socket.send(Message::text(text)).await.unwrap();
    }

    pub(crate) async fn subscribe(&mut self, folders: &[&str], cursor: &str) {
        let message = MountMessage::Subscribe {
            folders: folders.iter().map(|folder| p(folder)).collect(),
            cursor: cursor.to_owned(),
        };
        self.send_text(&serde_json::to_string(&message).unwrap())
            .await;
    }

    /// The messages up to and including the first one `stop` matches, within `WAIT`.
    pub(crate) async fn until(
        &mut self,
        stop: impl Fn(&ServerMessage) -> bool,
    ) -> Vec<ServerMessage> {
        let started = Instant::now();
        let mut got = Vec::new();
        loop {
            assert!(started.elapsed() < WAIT, "waited {WAIT:?}; got {got:?}");
            let message = self.message().await;
            let done = stop(&message);
            got.push(message);
            if done {
                return got;
            }
        }
    }

    /// The messages before the close, cursors left out, and the close code.
    async fn closed(&mut self) -> (Vec<ServerMessage>, u16) {
        let started = Instant::now();
        let mut got = Vec::new();
        loop {
            assert!(
                started.elapsed() < WAIT,
                "waited {WAIT:?} for the close; got {got:?}"
            );
            match self.next().await {
                Got::Message(ServerMessage::Cursor { .. }) => {}
                Got::Message(message) => got.push(message),
                Got::Closed(code) => return (got, code),
            }
        }
    }
}

impl FeedClient {
    /// Whether no message arrives within `quiet`.
    async fn silent_for(&mut self, quiet: Duration) -> bool {
        tokio::time::timeout(quiet, self.socket.next())
            .await
            .is_err()
    }
}

pub(crate) fn is_cursor(message: &ServerMessage) -> bool {
    matches!(message, ServerMessage::Cursor { .. })
}

pub(crate) fn is_confirmed(message: &ServerMessage) -> bool {
    matches!(message, ServerMessage::Confirmed { .. })
}

fn is_start_over(message: &ServerMessage) -> bool {
    matches!(message, ServerMessage::StartOver { .. })
}

pub(crate) fn is_lines(message: &ServerMessage) -> bool {
    matches!(message, ServerMessage::Lines { .. })
}

fn kind(message: &ServerMessage) -> &'static str {
    match message {
        ServerMessage::Hello { .. } => "hello",
        ServerMessage::Lines { .. } => "lines",
        ServerMessage::Confirmed { .. } => "confirmed",
        ServerMessage::Cursor { .. } => "cursor",
        ServerMessage::StartOver { .. } => "start_over",
        ServerMessage::GoingAway { .. } => "going_away",
    }
}

fn kinds(messages: &[ServerMessage]) -> Vec<&'static str> {
    messages.iter().map(kind).collect()
}

fn without_cursors(messages: Vec<ServerMessage>) -> Vec<ServerMessage> {
    messages.into_iter().filter(|m| !is_cursor(m)).collect()
}

/// Each line as `kind path`.
fn described(messages: &[ServerMessage]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|message| match message {
            ServerMessage::Lines { lines } => Some(lines),
            _ => None,
        })
        .flatten()
        .map(|line| match line {
            Line::Entry { path, .. } => format!("entry {path}"),
            Line::Gone { path } => format!("gone {path}"),
            Line::Relist { folder } => format!("relist {folder}"),
            Line::Ended { folder, .. } => format!("ended {folder}"),
        })
        .collect()
}

fn confirmed(message: &ServerMessage) -> (Vec<String>, Vec<Refused>) {
    match message {
        ServerMessage::Confirmed { folders, refused } => (
            folders.iter().map(|f| f.as_str().to_owned()).collect(),
            refused.clone(),
        ),
        other => panic!("expected confirmed, got {other:?}"),
    }
}

fn going_away(reason: GoingAwayReason) -> ServerMessage {
    ServerMessage::GoingAway { reason }
}

/// The snapshot's xmax: the first transaction it does not see.
pub(crate) fn xmax(cursor: &str) -> u64 {
    cursor.split(':').nth(1).unwrap().parse().unwrap()
}

/// The database's snapshot now.
pub(crate) async fn database_snapshot(app: &TestApp) -> String {
    sqlx::query_scalar("SELECT pg_current_snapshot()::text")
        .fetch_one(app.state.db.pool())
        .await
        .unwrap()
}

/// Waits up to `limit` for `ready`.
async fn wait_for_or_not(limit: Duration, mut ready: impl FnMut() -> bool) {
    let started = Instant::now();
    while !ready() && started.elapsed() < limit {
        tokio::time::sleep(POLL).await;
    }
}

#[tokio::test]
async fn hello_then_subscribe_then_confirmed_then_cursors() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/seed.md", "x").await;
    let mut feed = FeedClient::open(&app, Who::Root).await;
    let ServerMessage::Hello {
        cursor,
        max_folders,
        idle_secs,
    } = feed.message().await
    else {
        panic!("hello comes first");
    };
    assert_eq!((max_folders, idle_secs), (2_000, 20));

    feed.subscribe(&["/p"], &cursor).await;
    let first = feed.until(is_cursor).await;
    assert_eq!(kinds(&first), ["confirmed", "cursor"]);
    assert_eq!(confirmed(&first[0]), (vec!["/p".to_owned()], vec![]));
    assert_eq!(
        kinds(&feed.until(is_cursor).await),
        ["cursor"],
        "the heartbeat"
    );

    app.root().seed_text("/p/a.md", "x").await;
    let got = feed.until(is_lines).await;
    assert_eq!(described(&got), ["entry /p/a.md"]);
    assert!(
        is_cursor(&feed.message().await),
        "a cursor follows the lines"
    );
}

#[tokio::test]
async fn a_change_between_the_cursor_and_confirmed_arrives_before_confirmed() {
    let app = TestApp::spawn().await;
    let mut feed = FeedClient::open(&app, Who::Root).await;
    let cursor = feed.hello().await;
    app.root().seed_text("/p/between.md", "x").await;

    feed.subscribe(&["/p"], &cursor).await;
    let got = feed.until(is_cursor).await;
    assert_eq!(kinds(&got), ["lines", "confirmed", "cursor"]);
    assert_eq!(described(&got), ["entry /p/between.md"]);
}

#[tokio::test]
async fn resume_on_the_other_instance_from_the_cursor_loses_nothing() {
    let first = TestApp::spawn().await;
    first.root().seed_text("/p/seed.md", "x").await;
    let second = first.spawn_instance().await;
    let tenant = first.tenant_id().await;
    let mut feed = FeedClient::open(&first, Who::Root).await;
    let cursor = feed.hello().await;
    feed.subscribe(&["/p"], &cursor).await;
    feed.until(is_confirmed).await;

    let writers = Db::connect(&common::env().app_db_url, 2).await.unwrap();
    let mut long = writers.tenant_tx(tenant).await.unwrap();
    insert_change(&mut long, tenant, "/p/long.md").await;
    let mut short = writers.tenant_tx(tenant).await.unwrap();
    insert_change(&mut short, tenant, "/p/short.md").await;
    short.commit().await.unwrap();
    let got = feed.until(is_lines).await;
    assert_eq!(described(&got), ["gone /p/short.md"]);
    let ServerMessage::Cursor { cursor: last, .. } = feed.message().await else {
        panic!("a cursor follows the lines");
    };
    feed.socket.close(None).await.unwrap();

    long.commit().await.unwrap();
    let mut resumed = FeedClient::open(&second, Who::Root).await;
    resumed.hello().await;
    resumed.subscribe(&["/p"], &last).await;
    let got = resumed.until(is_confirmed).await;
    assert_eq!(
        described(&got),
        ["gone /p/long.md"],
        "the late commit arrives, the early one not again"
    );
}

/// Sets the ACL at `path` to read access for `readers` (an ACL edited in place when `path`
/// is a carrier already).
async fn set_readers(app: &TestApp, path: &str, readers: &[&str]) {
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
        .request(reqwest::Method::PUT, "/v1/acl")
        .json(&SetAclRequest {
            path: p(path),
            entries,
        })
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
}

/// The last cursor `feed` sent before it is closed.
async fn last_cursor(feed: &mut FeedClient) -> String {
    let ServerMessage::Cursor { cursor, .. } = feed.until(is_cursor).await.pop().unwrap() else {
        unreachable!()
    };
    cursor
}

/// A token revoked by an ACL edited in place while its connection was down reconnects to an
/// instance that never served it: that instance cannot know what the token could read
/// before, but it confirms only folders the token can see now. The revoked token's folder is
/// refused `not_visible`, with no line about it. A token still allowed gets `ended
/// {access_changed}` from its catch-up, which holds the ACL row it missed, and is not
/// confirmed on that subscribe: its mount drops what it held there and subscribes again at
/// the next use, as after any access change.
#[tokio::test]
async fn a_token_revoked_while_away_is_refused_not_visible_on_a_fresh_instance() {
    let first = TestApp::spawn().await;
    first.root().seed_text("/team/doc.md", "x").await;
    set_readers(&first, "/team", &["alice", "bob"]).await;
    let mut cursors = Vec::new();
    for who in ["alice", "bob"] {
        let mut feed = FeedClient::open(&first, Who::User(who)).await;
        let cursor = feed.hello().await;
        feed.subscribe(&["/team"], &cursor).await;
        let got = feed.until(is_confirmed).await;
        assert_eq!(confirmed(got.last().unwrap()).0, ["/team"], "{who}");
        cursors.push(last_cursor(&mut feed).await);
        feed.socket.close(None).await.unwrap();
    }

    set_readers(&first, "/team", &["bob"]).await;
    let fresh = first.spawn_instance().await;
    let mut alice = FeedClient::open(&fresh, Who::User("alice")).await;
    alice.hello().await;
    alice.subscribe(&["/team"], &cursors[0]).await;
    let got = alice.until(is_confirmed).await;
    assert_eq!(described(&got), Vec::<String>::new(), "no line about /team");
    assert_eq!(
        confirmed(got.last().unwrap()),
        (
            Vec::new(),
            vec![Refused {
                path: p("/team"),
                reason: RefuseReason::NotVisible,
            }]
        )
    );

    let mut bob = FeedClient::open(&fresh, Who::User("bob")).await;
    bob.hello().await;
    bob.subscribe(&["/team"], &cursors[1]).await;
    let got = bob.until(is_confirmed).await;
    assert_eq!(described(&got), ["ended /team"]);
    assert_eq!(confirmed(got.last().unwrap()), (Vec::new(), Vec::new()));
}

#[tokio::test]
async fn start_over_carries_a_fresh_cursor_above_the_rows_read_limit() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/seed.md", "x").await;
    app.root().seed_text("/q/seed.md", "x").await;
    // Another feed keeps the instance checking, so its snapshot moves past the rows below
    // and the subscribe must catch up across all of them.
    let mut other = FeedClient::open(&app, Who::Root).await;
    let other_cursor = other.hello().await;
    other.subscribe(&["/q"], &other_cursor).await;
    other.until(is_confirmed).await;
    let mut feed = FeedClient::open(&app, Who::Root).await;
    let hello = feed.hello().await;
    app.owner_sql(&format!(
        "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id,
                              principal, actor)
         SELECT $1, gen_random_uuid(), gen_random_uuid(), 'create', '/bulk/' || g || '.md',
                gen_random_uuid(), 't', 't'
         FROM generate_series(1, {}) g",
        CATCH_UP_ROW_LIMIT + 1
    ))
    .await;
    let after_rows = database_snapshot(&app).await;
    other
        .until(|message| {
            matches!(message, ServerMessage::Cursor { cursor, .. } if xmax(cursor) >= xmax(&after_rows))
        })
        .await;

    feed.subscribe(&["/p"], &hello).await;
    let got = without_cursors(feed.until(is_start_over).await);
    assert_eq!(kinds(&got), ["start_over"]);
    let ServerMessage::StartOver { cursor: fresh } = &got[0] else {
        unreachable!()
    };
    assert!(xmax(fresh) > xmax(&hello), "{fresh} is newer than {hello}");

    feed.subscribe(&["/p"], fresh).await;
    let got = without_cursors(feed.until(is_confirmed).await);
    assert_eq!(kinds(&got), ["confirmed"]);
}

#[tokio::test]
async fn an_unparsable_cursor_is_start_over() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/seed.md", "x").await;
    let mut feed = FeedClient::open(&app, Who::Root).await;
    feed.hello().await;

    feed.subscribe(&["/p"], "not a snapshot").await;
    let ServerMessage::StartOver { cursor } = feed.message().await else {
        panic!("an unparsable cursor is answered start_over");
    };
    feed.subscribe(&["/p"], &cursor).await;
    let got = without_cursors(feed.until(is_confirmed).await);
    assert_eq!(confirmed(&got[0]), (vec!["/p".to_owned()], vec![]));
}

/// The start-over drops the folders held before it, as a check's start-over does: they no
/// longer count against `max_folders` and get no lines.
#[tokio::test]
async fn an_unparsable_cursor_drops_the_folders_held_before() {
    let app = TestApp::spawn_with(|config| config.feed.max_folders = 1).await;
    app.root().seed_text("/a/seed.md", "x").await;
    app.root().seed_text("/b/seed.md", "x").await;
    let mut feed = FeedClient::open(&app, Who::Root).await;
    let cursor = feed.hello().await;
    feed.subscribe(&["/a"], &cursor).await;
    let got = without_cursors(feed.until(is_confirmed).await);
    assert_eq!(confirmed(&got[0]), (vec!["/a".to_owned()], vec![]));

    feed.subscribe(&["/b"], "not a snapshot").await;
    let got = without_cursors(feed.until(is_start_over).await);
    let [ServerMessage::StartOver { cursor }] = &got[..] else {
        panic!("only start_over: {got:?}");
    };
    feed.subscribe(&["/b"], cursor).await;
    let got = without_cursors(feed.until(is_confirmed).await);
    assert_eq!(
        confirmed(&got[0]),
        (vec!["/b".to_owned()], vec![]),
        "/a no longer counts"
    );

    app.root().seed_text("/a/x.md", "x").await;
    app.root().seed_text("/b/y.md", "y").await;
    let got = feed
        .until(|message| matches!(message, ServerMessage::Lines { lines } if lines.iter().any(|line| matches!(line, Line::Entry { path, .. } if path.as_str() == "/b/y.md"))))
        .await;
    assert_eq!(described(&got), ["entry /b/y.md"], "no line for /a");
}

#[tokio::test]
async fn refusals_never_tell_existence() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/secret/dir/a.md", "x").await;
    app.restrict("/secret", "bob").await;
    let mut feed = FeedClient::open(&app, Who::User("alice")).await;
    let cursor = feed.hello().await;

    feed.subscribe(&["/secret/dir", "/missing/dir"], &cursor)
        .await;
    let got = without_cursors(feed.until(is_confirmed).await);
    assert_eq!(
        confirmed(&got[0]),
        (
            Vec::new(),
            ["/secret/dir", "/missing/dir"]
                .into_iter()
                .map(|path| Refused {
                    path: p(path),
                    reason: RefuseReason::NotVisible,
                })
                .collect()
        ),
        "an unreadable folder and a missing one get the same answer"
    );
}

#[tokio::test]
async fn a_folder_under_a_link_is_refused_with_link() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/target/f.md", "x").await;
    app.root().seed_text("/target/sub/f.md", "x").await;
    app.link("/l", "/target", true).await;
    let mut feed = FeedClient::open(&app, Who::Root).await;
    let cursor = feed.hello().await;

    feed.subscribe(&["/l/sub", "/target"], &cursor).await;
    let got = without_cursors(feed.until(is_confirmed).await);
    assert_eq!(
        confirmed(&got[0]),
        (
            vec!["/target".to_owned()],
            vec![Refused {
                path: p("/l/sub"),
                reason: RefuseReason::Link
            }]
        )
    );
}

#[tokio::test]
async fn limits_max_folders_and_max_connections_503() {
    let app = TestApp::spawn_with(|config| {
        config.feed.max_folders = 2;
        config.feed.max_connections = 1;
    })
    .await;
    app.root().seed_text("/a/seed.md", "x").await;
    app.root().seed_text("/b/seed.md", "x").await;
    app.root().seed_text("/c/seed.md", "x").await;
    let mut feed = FeedClient::open(&app, Who::Root).await;
    let cursor = feed.hello().await;
    feed.subscribe(&["/a", "/b", "/c"], &cursor).await;
    let got = without_cursors(feed.until(is_confirmed).await);
    assert_eq!(
        confirmed(&got[0]),
        (
            vec!["/a".to_owned(), "/b".to_owned()],
            vec![Refused {
                path: p("/c"),
                reason: RefuseReason::Limit
            }]
        ),
        "the folders past max_folders are refused, the rest held"
    );

    let refused = FeedClient::try_open(&app, Who::Root, TcpSocket::new_v4().unwrap()).await;
    let refusal = refused
        .err()
        .expect("one connection past the cap is refused");
    assert_eq!(refusal.status, 503);
    assert_eq!(refusal.body.unwrap().code, ErrorCode::Unavailable);

    let closed = TestApp::spawn_with(|config| config.feed.max_connections = 0).await;
    let refused = FeedClient::try_open(&closed, Who::Root, TcpSocket::new_v4().unwrap()).await;
    assert_eq!(refused.err().expect("0 refuses every feed").status, 503);
}

#[tokio::test]
async fn a_full_send_queue_closes_with_1013() {
    let app = TestApp::spawn_with(|config| {
        config.feed.check_interval = Duration::from_millis(2);
    })
    .await;
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(SMALL_RECEIVE_BUFFER).unwrap();
    let mut feed = FeedClient::try_open(&app, Who::Root, socket).await.unwrap();
    let cursor = feed.hello().await;
    // Folders with long paths, so their lines fill the socket's buffers in a few frames;
    // the cursors after them fill the queue.
    let long_segment = format!("/{}", "a".repeat(250));
    let deep = long_segment.repeat(LONG_PATH_SEGMENTS);
    let folders: Vec<String> = (0..BIG_FOLDERS).map(|k| format!("{deep}/f{k}")).collect();
    let folder_refs: Vec<&str> = folders.iter().map(String::as_str).collect();
    for folder in &folders {
        app.root()
            .seed_text(&format!("{folder}/seed.md"), "x")
            .await;
    }
    feed.subscribe(&folder_refs, &cursor).await;
    feed.until(is_confirmed).await;

    // The mount stops reading: the socket fills, then the queue, and the instance lets go.
    let started = Instant::now();
    while app.state.feed.open_connections() > 0 {
        assert!(
            started.elapsed() < SLOW_WAIT,
            "waited {SLOW_WAIT:?} for the instance to drop the slow feed"
        );
        app.owner_sql(&format!(
            "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id,
                                  principal, actor)
             SELECT $1, gen_random_uuid(), gen_random_uuid(), 'create',
                    '{deep}/f' || (g % {BIG_FOLDERS}) || '/x' || g || '.md', gen_random_uuid(),
                    't', 't'
             FROM generate_series(1, {BIG_ROWS}) g"
        ))
        .await;
        wait_for_or_not(BIG_BATCH_PAUSE, || app.state.feed.open_connections() == 0).await;
    }
    let (got, code) = feed.closed().await;
    assert_eq!(code, close_code::TRY_AGAIN_LATER);
    assert_eq!(got.last(), Some(&going_away(GoingAwayReason::Slow)));
}

/// Decision 8: a cursor queued behind a write the mount is slow to read counts that wait in
/// its `age_ms`: the connection stamps the age as it writes the cursor, not as it is queued.
/// Building a large `lines` frame takes time too, so the test compares the age with the time
/// since the rows were written: the check that reads them takes its snapshot within one check
/// interval after that, and the cursor's age must cover the rest, the stall included.
#[tokio::test]
async fn a_cursor_queued_behind_a_slow_write_counts_the_wait_in_its_age() {
    /// How long the mount stops reading while a large `lines` frame is being written.
    const STALL: Duration = Duration::from_secs(3);
    /// Room between the rows' insert and the snapshot of the check that reads them: one check
    /// interval (250 ms), and the short check that may be running at the insert.
    const SNAPSHOT_LATER_BY: Duration = Duration::from_millis(750);
    let app = TestApp::spawn().await;
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(SMALL_RECEIVE_BUFFER).unwrap();
    let mut feed = FeedClient::try_open(&app, Who::Root, socket).await.unwrap();
    let cursor = feed.hello().await;
    let long_segment = format!("/{}", "a".repeat(250));
    let deep = long_segment.repeat(LONG_PATH_SEGMENTS);
    let folders: Vec<String> = (0..BIG_FOLDERS).map(|k| format!("{deep}/f{k}")).collect();
    let folder_refs: Vec<&str> = folders.iter().map(String::as_str).collect();
    for folder in &folders {
        app.root()
            .seed_text(&format!("{folder}/seed.md"), "x")
            .await;
    }
    feed.subscribe(&folder_refs, &cursor).await;
    feed.until(is_confirmed).await;

    // About 3.5 MB of lines: the next check's frame fills the socket while the mount waits.
    app.owner_sql(&format!(
        "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id,
                              principal, actor)
         SELECT $1, gen_random_uuid(), gen_random_uuid(), 'create',
                '{deep}/f' || (g % {BIG_FOLDERS}) || '/x' || g || '.md', gen_random_uuid(),
                't', 't'
         FROM generate_series(1, {BIG_ROWS}) g"
    ))
    .await;
    let inserted = Instant::now();
    tokio::time::sleep(STALL).await;

    feed.until(|message| matches!(message, ServerMessage::Lines { lines } if lines.len() > 1))
        .await;
    let after = feed.until(is_cursor).await;
    let since_insert = inserted.elapsed();
    let Some(ServerMessage::Cursor { age_ms, .. }) = after.last() else {
        unreachable!("until stops at a cursor")
    };
    let least = since_insert.saturating_sub(SNAPSHOT_LATER_BY);
    assert!(
        Duration::from_millis((*age_ms).into()) >= least,
        "the cursor behind the slow write says {age_ms} ms, {since_insert:?} after the insert"
    );
}

#[tokio::test]
async fn the_token_exp_closes_with_1008() {
    let app = TestApp::spawn().await;
    let issuer = app.issuer();
    let token = issuer.token_expiring_in(&app.tenant, "alice", READ_WRITE_SCOPES, 2);
    let mut feed = FeedClient::open(&app, Who::Bearer(&token)).await;
    feed.hello().await;

    let (got, code) = feed.closed().await;
    assert_eq!(code, close_code::POLICY);
    assert_eq!(got, [going_away(GoingAwayReason::Token)]);
}

/// A token past its `exp` but inside the clock-skew leeway is refused like an expired one:
/// a connection would close at once with 1008, and the mount would reconnect, again and again.
#[tokio::test]
async fn a_token_past_its_exp_within_the_clock_skew_leeway_is_refused_with_401() {
    const SECONDS_PAST_EXP: i64 = 5;
    let app = TestApp::spawn().await;
    let issuer = app.issuer();
    let token =
        issuer.token_expiring_in(&app.tenant, "alice", READ_WRITE_SCOPES, -SECONDS_PAST_EXP);
    let refused =
        FeedClient::try_open(&app, Who::Bearer(&token), TcpSocket::new_v4().unwrap()).await;
    let refusal = refused.err().expect("a token past its exp is refused");
    assert_eq!(refusal.status, 401);
    assert_eq!(refusal.body.unwrap().code, ErrorCode::Unauthenticated);
}

/// A connection with no subscription gets no cursor: the pongs to the mount's pings are all
/// it hears, and the instance keeps it open past the mount's 10 s silence limit.
#[tokio::test]
async fn an_idle_connection_answered_by_pongs_outlives_the_silence_limit() {
    /// The mount's ping interval, and a time past its 10 s silence limit.
    const PING_EVERY: Duration = Duration::from_secs(5);
    const WATCHED: Duration = Duration::from_secs(12);
    let app = TestApp::spawn().await;
    let mut feed = FeedClient::open(&app, Who::Root).await;
    feed.hello().await;

    let started = Instant::now();
    let mut next_ping = started;
    let mut pongs = 0;
    while started.elapsed() < WATCHED {
        if Instant::now() >= next_ping {
            feed.socket
                .send(Message::Ping(Default::default()))
                .await
                .unwrap();
            next_ping += PING_EVERY;
        }
        let until = next_ping.min(started + WATCHED);
        match tokio::time::timeout(
            until.saturating_duration_since(Instant::now()),
            feed.socket.next(),
        )
        .await
        {
            Err(_) | Ok(Some(Ok(Message::Ping(_)))) => {}
            Ok(Some(Ok(Message::Pong(_)))) => pongs += 1,
            Ok(other) => panic!("an idle connection got {other:?}"),
        }
    }
    assert!(pongs >= 2, "pongs: {pongs}");
}

#[tokio::test]
async fn the_age_limit_sends_going_away_age() {
    let app = TestApp::spawn_with(|config| {
        config.feed.connection_age_min = Duration::from_secs(1);
        config.feed.connection_age_max = Duration::from_secs(1);
    })
    .await;
    let opened = Instant::now();
    let mut feed = FeedClient::open(&app, Who::Root).await;
    let cursor = feed.hello().await;
    feed.subscribe(&["/p"], &cursor).await;

    let (got, code) = feed.closed().await;
    assert!(opened.elapsed() >= Duration::from_millis(900));
    assert_eq!(code, close_code::GOING_AWAY);
    assert_eq!(got.last(), Some(&going_away(GoingAwayReason::Age)));
}

#[tokio::test]
async fn a_drain_sends_going_away_drain_then_1001() {
    let app = TestApp::spawn().await;
    let mut feed = FeedClient::open(&app, Who::Root).await;
    let cursor = feed.hello().await;
    feed.subscribe(&["/p"], &cursor).await;
    feed.until(is_confirmed).await;

    app.shut_down();
    let (got, code) = feed.closed().await;
    assert_eq!(code, close_code::GOING_AWAY);
    assert_eq!(got, [going_away(GoingAwayReason::Drain)]);
}

#[tokio::test]
async fn a_malformed_mount_message_closes_with_1002() {
    let app = TestApp::spawn().await;
    for text in [
        "not json",
        r#"{"type":"bogus"}"#,
        r#"{"type":"subscribe","folders":["relative"],"cursor":"1:1:"}"#,
    ] {
        let mut feed = FeedClient::open(&app, Who::Root).await;
        feed.hello().await;
        feed.send_text(text).await;
        let (got, code) = feed.closed().await;
        assert_eq!(code, close_code::PROTOCOL, "{text}");
        assert_eq!(got, [], "{text}");
    }
}

/// A message naming more than twice `max_folders` folders ends the connection (1002) before
/// any folder is looked at, for a subscribe and an unsubscribe alike.
#[tokio::test]
async fn a_message_naming_too_many_folders_closes_with_1002() {
    let app = TestApp::spawn_with(|config| config.feed.max_folders = 1).await;
    for kind in ["subscribe", "unsubscribe"] {
        let mut feed = FeedClient::open(&app, Who::Root).await;
        let cursor = feed.hello().await;
        feed.send_text(&format!(
            r#"{{"type":"{kind}","folders":["/a","/b","/c"],"cursor":"{cursor}"}}"#
        ))
        .await;
        let (got, code) = feed.closed().await;
        assert_eq!(code, close_code::PROTOCOL, "{kind}");
        assert_eq!(got, [], "{kind}");
    }
}

/// The instance's check fails while its database role may not read: only this instance's
/// role loses `mindmount_app` for a while, so no other test's check is touched. A failed check
/// sends no cursor; after `FAILED_CHECKS_BEFORE_RESTART` failures in a row every connection
/// starts over from a fresh snapshot, once: while the failures go on, the resubscribe fails
/// too and gets nothing more. Once the checks succeed, the cursors come again.
#[tokio::test]
async fn a_failed_check_sends_no_cursor_and_repeated_failures_start_over_once() {
    /// Six check intervals: a restart at every further failure would show in this time.
    const STILL_FAILING: Duration = Duration::from_millis(1_500);
    let (database_url, _) = common::counting_role().await;
    let role = reqwest::Url::parse(&database_url)
        .unwrap()
        .username()
        .to_owned();
    let app = TestApp::spawn_with(|config| config.database_url = database_url).await;
    app.root().seed_text("/p/seed.md", "x").await;
    let mut feed = FeedClient::open(&app, Who::Root).await;
    let cursor = feed.hello().await;
    feed.subscribe(&["/p"], &cursor).await;
    feed.until(is_confirmed).await;
    feed.until(is_cursor).await;

    let owner = |sql: String| async {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(app.owner_pool().await)
            .await
            .unwrap();
    };
    owner(format!("REVOKE mindmount_app FROM {role}")).await;
    // A check that started before the revoke may still finish, late on a busy box: its
    // cursor may come first. Then no cursor, only the start_over.
    let mut seen = feed.until(is_start_over).await;
    let Some(ServerMessage::StartOver { cursor: fresh }) = seen.pop() else {
        unreachable!()
    };
    assert!(seen.iter().all(is_cursor), "{seen:?}");
    feed.subscribe(&["/p"], &fresh).await;
    assert!(
        feed.silent_for(STILL_FAILING).await,
        "one start_over per streak of failures, and no cursor while they last"
    );
    owner(format!("GRANT mindmount_app TO {role}")).await;

    feed.until(is_confirmed).await;
    assert!(
        is_cursor(&feed.message().await),
        "cursors come again once the checks succeed"
    );
}
