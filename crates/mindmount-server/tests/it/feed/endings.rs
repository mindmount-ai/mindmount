//! Who is told that a subscription ends (spec, "Access changes end subscriptions" and
//! decision 4), as one table: each kind of change, for a caller who can see the folder before
//! the change only, after it only, both or neither, and for a connection that stays on its
//! instance or reconnects to a fresh one between the change and its next check.
//!
//! The rule under test: a subscribe confirms only a folder the caller's stat shows (`not
//! visible` otherwise, missing or unreadable alike), and an `ended` reaches a subscriber
//! only when the row changes the carrier its view of the folder came through. So a caller
//! that cannot see the folder is never told anything about it, and one whose view changed
//! always is.
//!
//! A fresh instance is a fresh hub: the subscribe arrives with the cursor taken before the
//! change, and the catch-up covers the change. Each row works under its own top folder.

use crate::common;

use common::{TestApp, p};
use mindmount_proto::api::{
    AclEntry, CreateLinkRequest, DeleteFolderRequest, PrincipalType, SetAclRequest,
};
use mindmount_proto::feed::{EndReason, Line, RefuseReason};
use mindmount_proto::path::FsPath;
use mindmount_server::auth::{Caller, Scopes};
use mindmount_server::feed::check::{CheckOutcome, PendingSubscribe, run_once};
use mindmount_server::feed::hub::{ConnectionId, Hub};
use mindmount_server::feed::rows::FeedSnapshot;
use mindmount_server::store::ids::TenantId;
use reqwest::Method;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    /// An ACL set on a folder that was no carrier: its carrier moves to the new anchor.
    Grant,
    /// An anchor with its ACL removed: its folders inherit the carrier above again.
    Revoke,
    /// An ACL edited on an existing carrier: the carrier stays the same.
    EditInPlace,
    /// The folder is deleted and a link is created at its path.
    LinkCreated,
    /// A link at the folder's path is removed and a real folder is made there.
    LinkRemoved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The same instance runs the check after the change.
    Stays,
    /// The connection reconnects to a fresh instance between the change and its next check.
    Reconnects,
}

/// The folder's standing for the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Confirmed,
    /// Neither confirmed nor refused: its subscription ended in that check.
    Unconfirmed,
    NotVisible,
    RefusedLink,
}

use Change::*;
use Mode::*;
use State::*;

const ACCESS: Option<EndReason> = Some(EndReason::AccessChanged);
const LINK: Option<EndReason> = Some(EndReason::Link);
const Y: bool = true;
const N: bool = false;

/// One row: the caller can see the folder `before` and `after` the change; it is told
/// `ended`; the folder's state `then` (after the check that follows the change: on a fresh
/// instance, the answer to the resubscribe) and `next` (at a subscribe after that, as the
/// mount sends at its next use).
struct Row {
    change: Change,
    before: bool,
    after: bool,
    mode: Mode,
    ended: Option<EndReason>,
    then: State,
    next: State,
}

const fn row(
    change: Change,
    before: bool,
    after: bool,
    mode: Mode,
    ended: Option<EndReason>,
    then: State,
    next: State,
) -> Row {
    Row {
        change,
        before,
        after,
        mode,
        ended,
        then,
        next,
    }
}

#[rustfmt::skip]
const TABLE: &[Row] = &[
    //   change       before after mode        ended   then          next
    row(Grant,       Y, Y, Stays,      ACCESS, Unconfirmed, Confirmed),
    row(Grant,       Y, N, Stays,      ACCESS, Unconfirmed, NotVisible),
    row(Grant,       N, Y, Stays,      None,   NotVisible,  Confirmed),
    row(Grant,       N, N, Stays,      None,   NotVisible,  NotVisible),
    row(Grant,       Y, Y, Reconnects, ACCESS, Unconfirmed, Confirmed),
    row(Grant,       Y, N, Reconnects, None,   NotVisible,  NotVisible),
    row(Grant,       N, Y, Reconnects, ACCESS, Unconfirmed, Confirmed),
    row(Grant,       N, N, Reconnects, None,   NotVisible,  NotVisible),
    row(Revoke,      Y, Y, Stays,      ACCESS, Unconfirmed, Confirmed),
    row(Revoke,      Y, N, Stays,      ACCESS, Unconfirmed, NotVisible),
    row(Revoke,      N, Y, Stays,      None,   NotVisible,  Confirmed),
    row(Revoke,      N, N, Stays,      None,   NotVisible,  NotVisible),
    row(Revoke,      Y, Y, Reconnects, ACCESS, Unconfirmed, Confirmed),
    row(Revoke,      Y, N, Reconnects, None,   NotVisible,  NotVisible),
    row(Revoke,      N, Y, Reconnects, ACCESS, Unconfirmed, Confirmed),
    row(Revoke,      N, N, Reconnects, None,   NotVisible,  NotVisible),
    row(EditInPlace, Y, Y, Stays,      ACCESS, Unconfirmed, Confirmed),
    row(EditInPlace, Y, N, Stays,      ACCESS, Unconfirmed, NotVisible),
    row(EditInPlace, N, Y, Stays,      None,   NotVisible,  Confirmed),
    row(EditInPlace, N, N, Stays,      None,   NotVisible,  NotVisible),
    row(EditInPlace, Y, Y, Reconnects, ACCESS, Unconfirmed, Confirmed),
    row(EditInPlace, Y, N, Reconnects, None,   NotVisible,  NotVisible),
    row(EditInPlace, N, Y, Reconnects, ACCESS, Unconfirmed, Confirmed),
    row(EditInPlace, N, N, Reconnects, None,   NotVisible,  NotVisible),
    // A link row changes no ACL: the caller can read the place before and after alike, so
    // "before only" and "after only" cannot occur for links (not listed).
    row(LinkCreated, Y, Y, Stays,      LINK,   Unconfirmed, RefusedLink),
    row(LinkCreated, N, N, Stays,      None,   NotVisible,  NotVisible),
    row(LinkCreated, Y, Y, Reconnects, None,   RefusedLink, RefusedLink),
    row(LinkCreated, N, N, Reconnects, None,   NotVisible,  NotVisible),
    row(LinkRemoved, Y, Y, Stays,      None,   RefusedLink, Confirmed),
    row(LinkRemoved, N, N, Stays,      None,   NotVisible,  NotVisible),
    row(LinkRemoved, Y, Y, Reconnects, LINK,   Unconfirmed, Confirmed),
    row(LinkRemoved, N, N, Reconnects, None,   NotVisible,  NotVisible),
];

const ALICE: &str = "alice";
/// Someone else, so an ACL that leaves the caller out is never empty.
const OTHER: &str = "bob";

fn reader(principal: &str) -> Caller {
    Caller {
        principal: principal.to_owned(),
        groups: Vec::new(),
        scopes: Scopes::parse("fs:read fs:write"),
        paths: None,
    }
}

/// The readers of an ACL that lets the caller in, or not.
fn readers(caller: bool) -> &'static [&'static str] {
    if caller { &[ALICE, OTHER] } else { &[OTHER] }
}

#[tokio::test]
async fn an_ending_reaches_exactly_the_callers_whose_view_of_the_folder_changed() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/pub/p.md", "x").await;
    for (at, row) in TABLE.iter().enumerate() {
        let top = format!("/r{at}");
        run_row(&app, &top, row).await;
    }
}

async fn run_row(app: &TestApp, top: &str, row: &Row) {
    let label = format!(
        "{:?} before={} after={} {:?}",
        row.change, row.before, row.after, row.mode
    );
    let folder = p(&format!("{top}/s/x"));
    set_up(app, top, row).await;
    let (ended, then, next) = match row.mode {
        Stays => {
            let mut feed = Feed::new(app).await;
            let alice = feed.hub_register(reader(ALICE));
            let first = feed.subscribe(alice, &folder, None).await;
            let initial = state_in(&first, alice, &folder);
            change(app, top, row).await;
            let outcome = feed.check(Vec::new()).await;
            let ended = ended_for(&outcome, alice, &folder, &label);
            let then = if feed.hub.holds(alice, &folder) {
                Confirmed
            } else if ended.is_some() {
                Unconfirmed
            } else {
                initial
            };
            let next = feed.subscribe(alice, &folder, None).await;
            (ended, then, state_in(&next, alice, &folder))
        }
        Reconnects => {
            let before = FeedSnapshot::current(app.state.db.pool()).await.unwrap();
            change(app, top, row).await;
            let mut fresh = Feed::new(app).await;
            let alice = fresh.hub_register(reader(ALICE));
            let first = fresh.subscribe(alice, &folder, Some(before)).await;
            let ended = ended_for(&first, alice, &folder, &label);
            let then = state_in(&first, alice, &folder);
            let next = fresh.subscribe(alice, &folder, None).await;
            (ended, then, state_in(&next, alice, &folder))
        }
    };
    assert_eq!(
        (ended, then, next),
        (row.ended, row.then, row.next),
        "{label}: (ended, then, next)"
    );
}

/// The ACLs and the folder (or link) before the change. `T` is the top folder's carrier,
/// `S` the anchor at `top/s`, and the folder is `top/s/x`.
async fn set_up(app: &TestApp, top: &str, row: &Row) {
    let s = format!("{top}/s");
    let x = format!("{s}/x");
    match row.change {
        Grant => {
            set_acl(app, top, readers(row.before)).await;
            app.root().seed_text(&format!("{x}/f.md"), "x").await;
        }
        Revoke => {
            set_acl(app, top, readers(row.after)).await;
            set_acl(app, &s, readers(row.before)).await;
            app.root().seed_text(&format!("{x}/f.md"), "x").await;
        }
        EditInPlace => {
            set_acl(app, top, readers(false)).await;
            set_acl(app, &s, readers(row.before)).await;
            app.root().seed_text(&format!("{x}/f.md"), "x").await;
        }
        LinkCreated => {
            set_acl(app, top, readers(false)).await;
            set_acl(app, &s, readers(row.before)).await;
            app.root().seed_text(&format!("{x}/f.md"), "x").await;
        }
        LinkRemoved => {
            set_acl(app, top, readers(false)).await;
            set_acl(app, &s, readers(row.before)).await;
            link(app, &x, "/pub").await;
        }
    }
}

async fn change(app: &TestApp, top: &str, row: &Row) {
    let s = format!("{top}/s");
    let x = format!("{s}/x");
    match row.change {
        Grant => set_acl(app, &s, readers(row.after)).await,
        Revoke => {
            let response = app
                .root()
                .request(Method::DELETE, "/v1/anchors")
                .query(&[("path", s.as_str())])
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 204);
        }
        EditInPlace => {
            // Always a real edit: someone else comes in.
            let mut edited = readers(row.after).to_vec();
            edited.push("carol");
            set_acl(app, &s, &edited).await;
        }
        LinkCreated => {
            let response = app
                .root()
                .request(Method::POST, "/v1/delete-folder")
                .json(&DeleteFolderRequest { path: p(&x) })
                .send()
                .await
                .unwrap();
            assert!(response.status().is_success(), "{}", response.status());
            link(app, &x, "/pub").await;
        }
        LinkRemoved => {
            let response = app
                .root()
                .request(Method::DELETE, "/v1/links")
                .query(&[("path", x.as_str())])
                .send()
                .await
                .unwrap();
            assert!(response.status().is_success(), "{}", response.status());
            app.root().seed_text(&format!("{x}/f.md"), "x").await;
        }
    }
}

/// The `ended` the caller got for `folder`, if any. A caller not told gets no line at all;
/// one told gets nothing else about the folder.
fn ended_for(
    outcome: &CheckOutcome,
    conn: ConnectionId,
    folder: &FsPath,
    label: &str,
) -> Option<EndReason> {
    let lines = outcome.lines.get(&conn).map_or(&[][..], Vec::as_slice);
    let ended = lines.iter().find_map(|line| match line {
        Line::Ended { folder: at, reason } if at == folder => Some(*reason),
        _ => None,
    });
    match ended {
        None => assert!(lines.is_empty(), "{label}: no line, got {lines:?}"),
        Some(_) => assert_eq!(lines.len(), 1, "{label}: only the ending, got {lines:?}"),
    }
    ended
}

/// The folder's state in the `confirmed` answer the caller got.
fn state_in(outcome: &CheckOutcome, conn: ConnectionId, folder: &FsPath) -> State {
    let Some((_, confirmed, refused)) = outcome.confirmed.iter().find(|c| c.0 == conn) else {
        return Unconfirmed;
    };
    if confirmed.contains(folder) {
        return Confirmed;
    }
    match refused.iter().find(|refused| &refused.path == folder) {
        Some(refused) if refused.reason == RefuseReason::NotVisible => NotVisible,
        Some(refused) if refused.reason == RefuseReason::Link => RefusedLink,
        Some(refused) => panic!("unexpected refusal {refused:?}"),
        None => Unconfirmed,
    }
}

/// One instance's feed: its hub and its last snapshot.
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

    fn hub_register(&mut self, caller: Caller) -> ConnectionId {
        let conn = ConnectionId(self.next_conn);
        self.next_conn += 1;
        self.hub.register(conn, self.tenant, caller);
        conn
    }

    /// One check with `folder` subscribed from `cursor` (the instance's last snapshot when
    /// none).
    async fn subscribe(
        &mut self,
        conn: ConnectionId,
        folder: &FsPath,
        cursor: Option<FeedSnapshot>,
    ) -> CheckOutcome {
        let cursor = cursor.unwrap_or_else(|| self.since.clone());
        self.check(vec![PendingSubscribe {
            conn,
            folders: vec![folder.clone()],
            cursor,
        }])
        .await
    }

    async fn check(&mut self, pending: Vec<PendingSubscribe>) -> CheckOutcome {
        let outcome = run_once(&self.app.state, &mut self.hub, &self.since, pending)
            .await
            .unwrap();
        self.since = outcome.snapshot.clone();
        outcome
    }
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

/// The reviewer's case against a per-connection memory of readable carriers: the caller's
/// carriers are read (its subscribe of `/pub`) before an in-place grant lets it into `/s`;
/// it then subscribes `/s/x` from a cursor after the grant, and an in-place revoke follows. The folder's own carrier at
/// its confirmation is `/s`'s, so the revoke reaches it.
#[tokio::test]
async fn an_in_place_revoke_after_an_in_place_grant_reaches_the_caller() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/pub/p.md", "x").await;
    app.root().seed_text("/s/x/f.md", "x").await;
    set_acl(&app, "/s", &[OTHER]).await;
    let mut feed = Feed::new(&app).await;
    let alice = feed.hub_register(reader(ALICE));
    let pub_folder = p("/pub");
    let first = feed.subscribe(alice, &pub_folder, None).await;
    assert_eq!(state_in(&first, alice, &pub_folder), Confirmed);

    set_acl(&app, "/s", &[ALICE, OTHER]).await;
    // The instance's next check moves past the grant; the mount subscribes from its cursor.
    feed.check(Vec::new()).await;
    let folder = p("/s/x");
    let confirmed = feed.subscribe(alice, &folder, None).await;
    assert_eq!(state_in(&confirmed, alice, &folder), Confirmed);

    set_acl(&app, "/s", &[OTHER]).await;
    let outcome = feed.check(Vec::new()).await;
    assert_eq!(
        ended_for(&outcome, alice, &folder, "revoke"),
        Some(EndReason::AccessChanged)
    );
    assert!(!feed.hub.holds(alice, &folder));
}
