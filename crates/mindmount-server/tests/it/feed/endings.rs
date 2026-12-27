//! Who is told that a subscription ends (spec, "Access changes end subscriptions" and
//! decision 4), as one table: each kind of change, for a caller who can see the folder before
//! the change only, after it only, both or neither, and for a connection that stays on its
//! instance or reconnects to a fresh one between the change and its next check.
//!
//! The rule under test (decision 6): a subscribe confirms only a folder the caller's stat
//! shows (`not_visible` otherwise, missing or unreadable alike), and an access row or a link
//! row ends every confirmed subscription at or below it, whatever the carriers. So a caller
//! that cannot see the folder is never told anything about it, one whose view changed always
//! is, and one that can see the folder may learn when an access rule above it changed (the
//! accepted limitation; its rows say so).
//!
//! A fresh instance is a fresh hub: the subscribe arrives with the cursor taken before the
//! change, and the catch-up covers the change. Each row works under its own top folder.

use crate::common;

use common::{TestApp, p};
use mindmount_proto::api::{
    AclEntry, CreateLinkRequest, DeleteFolderRequest, HistorySetting, MoveRequest, PrincipalType,
    PutAnchorRequest, SetAclRequest,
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
    /// The anchor at `top/s` goes with its folder (deleted), the folder is made again under
    /// the top carrier, and the top carrier is revoked in place: a carrier kept from the
    /// folder's confirmation would be stale here.
    AnchorDeletedThenRevoke,
    /// The same with the anchor moved away instead of deleted.
    AnchorMovedThenRevoke,
    /// The folder is seen through the anchor at `top/s` only; the unreadable top carrier is
    /// edited in place. Told: the accepted limitation.
    OuterEditDeeperAnchor,
    /// The folder is `top/s`, seen only as an implicit folder through the readable anchor
    /// below it; the unreadable top carrier is edited in place. Told: the accepted limitation.
    OuterEditImplicit,
    /// The folder `top/s/l/x` is below a link whose target the caller cannot see. No change:
    /// the subscribe is answered as the stat route answers, `not_visible`.
    LinkToHiddenTarget,
    /// The folder is `top/s`, implicit through the readable anchor below it, which is revoked:
    /// its `relist` would go nowhere, as the caller's stat no longer shows the folder, so it is
    /// ended instead.
    RevokeBelowImplicit,
    /// The folder is deleted (no access row); then, after its check, made again as an anchor
    /// the caller cannot read.
    DeletedThenHiddenAnchor,
    /// A history policy set on an anchor below the folder that the caller cannot read.
    HistoryPolicyBelowHidden,
    /// The same on an anchor the caller can read.
    HistoryPolicyBelowReadable,
    /// The file `top/s/x/f.md` carries its own ACL, revoked in place for the caller.
    FileAclRevoke,
    /// A history policy set on the held folder `top/s/x/h` itself, an anchor the caller cannot
    /// read: it sees the folder only as implicit, through a readable anchor below it.
    HistoryPolicyOnHiddenFolder,
    /// The same on a held anchor folder the caller can read.
    HistoryPolicyOnReadableFolder,
    /// An admin purges the history of the held folder `top/s/x/h`, an anchor the caller
    /// cannot read (seen as implicit, as above): one `purge` row at its path.
    PurgeOnHiddenFolder,
    /// The same on a held anchor folder the caller can read.
    PurgeOnReadableFolder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The same instance runs the check after the change.
    Stays,
    /// The connection reconnects to a fresh instance between the change and its next check.
    Reconnects,
    /// The subscribe arrives in the check that reads the change (from a cursor before it):
    /// the folder is confirmed by its stat and ended by the same check's rows.
    SameCheck,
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

/// What the caller gets about its folder in the check after the change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Got {
    Nothing,
    Ended(EndReason),
    /// A `relist` of the folder, and nothing else.
    Relist,
}

const NOTHING: Got = Got::Nothing;
const ACCESS: Got = Got::Ended(EndReason::AccessChanged);
const LINK: Got = Got::Ended(EndReason::Link);
const RELIST: Got = Got::Relist;
const Y: bool = true;
const N: bool = false;

/// One row: the caller can see the folder `before` and `after` the change; what it `got`
/// (`ended`, a `relist`, or nothing); the folder's state `then` (after the check that follows the change: on a fresh
/// instance, the answer to the resubscribe) and `next` (at a subscribe after that, as the
/// mount sends at its next use).
struct Row {
    change: Change,
    before: bool,
    after: bool,
    mode: Mode,
    got: Got,
    then: State,
    next: State,
}

const fn row(
    change: Change,
    before: bool,
    after: bool,
    mode: Mode,
    got: Got,
    then: State,
    next: State,
) -> Row {
    Row {
        change,
        before,
        after,
        mode,
        got,
        then,
        next,
    }
}

#[rustfmt::skip]
const TABLE: &[Row] = &[
    //   change       before after mode        got     then          next
    row(Grant,       Y, Y, Stays,      ACCESS, Unconfirmed, Confirmed),
    row(Grant,       Y, N, Stays,      ACCESS, Unconfirmed, NotVisible),
    row(Grant,       N, Y, Stays,      NOTHING,NotVisible,  Confirmed),
    row(Grant,       N, N, Stays,      NOTHING,NotVisible,  NotVisible),
    row(Grant,       Y, Y, Reconnects, ACCESS, Unconfirmed, Confirmed),
    row(Grant,       Y, N, Reconnects, NOTHING,NotVisible,  NotVisible),
    row(Grant,       N, Y, Reconnects, ACCESS, Unconfirmed, Confirmed),
    row(Grant,       N, N, Reconnects, NOTHING,NotVisible,  NotVisible),
    row(Revoke,      Y, Y, Stays,      ACCESS, Unconfirmed, Confirmed),
    row(Revoke,      Y, N, Stays,      ACCESS, Unconfirmed, NotVisible),
    row(Revoke,      N, Y, Stays,      NOTHING,NotVisible,  Confirmed),
    row(Revoke,      N, N, Stays,      NOTHING,NotVisible,  NotVisible),
    row(Revoke,      Y, Y, Reconnects, ACCESS, Unconfirmed, Confirmed),
    row(Revoke,      Y, N, Reconnects, NOTHING,NotVisible,  NotVisible),
    row(Revoke,      N, Y, Reconnects, ACCESS, Unconfirmed, Confirmed),
    row(Revoke,      N, N, Reconnects, NOTHING,NotVisible,  NotVisible),
    row(EditInPlace, Y, Y, Stays,      ACCESS, Unconfirmed, Confirmed),
    row(EditInPlace, Y, N, Stays,      ACCESS, Unconfirmed, NotVisible),
    row(EditInPlace, N, Y, Stays,      NOTHING,NotVisible,  Confirmed),
    row(EditInPlace, N, N, Stays,      NOTHING,NotVisible,  NotVisible),
    row(EditInPlace, Y, Y, Reconnects, ACCESS, Unconfirmed, Confirmed),
    row(EditInPlace, Y, N, Reconnects, NOTHING,NotVisible,  NotVisible),
    row(EditInPlace, N, Y, Reconnects, ACCESS, Unconfirmed, Confirmed),
    row(EditInPlace, N, N, Reconnects, NOTHING,NotVisible,  NotVisible),
    // A link row changes no ACL: the caller can read the place before and after alike, so
    // "before only" and "after only" cannot occur for links (not listed).
    row(LinkCreated, Y, Y, Stays,      LINK,   Unconfirmed, RefusedLink),
    row(LinkCreated, N, N, Stays,      NOTHING,NotVisible,  NotVisible),
    row(LinkCreated, Y, Y, Reconnects, NOTHING,RefusedLink, RefusedLink),
    row(LinkCreated, N, N, Reconnects, NOTHING,NotVisible,  NotVisible),
    row(LinkRemoved, Y, Y, Stays,      NOTHING,RefusedLink, Confirmed),
    row(LinkRemoved, N, N, Stays,      NOTHING,NotVisible,  NotVisible),
    row(LinkRemoved, Y, Y, Reconnects, LINK,   Unconfirmed, Confirmed),
    row(LinkRemoved, N, N, Reconnects, NOTHING,NotVisible,  NotVisible),
    row(LinkRemoved, Y, Y, SameCheck,  LINK,   Unconfirmed, Confirmed),
    // The reviewer's rows. "Before" and "after" are the caller's view of the folder.
    row(AnchorDeletedThenRevoke, Y, N, Stays, ACCESS, Unconfirmed, NotVisible),
    row(AnchorMovedThenRevoke,   Y, N, Stays, ACCESS, Unconfirmed, NotVisible),
    // Accepted limitation: told although its view of the folder did not change.
    row(OuterEditDeeperAnchor,   Y, Y, Stays, ACCESS, Unconfirmed, Confirmed),
    // Accepted limitation: told although it cannot read the edited carrier.
    row(OuterEditImplicit,       Y, Y, Stays, ACCESS, Unconfirmed, Confirmed),
    row(LinkToHiddenTarget,      N, N, Stays, NOTHING,NotVisible,  NotVisible),
    row(RevokeBelowImplicit,     Y, N, Stays, ACCESS, Unconfirmed, NotVisible),
    // The final review's rows.
    // A held folder deleted (no access row) is ended in the delete's check, with its gone
    // lines: a hidden anchor made at its path afterwards tells the caller nothing.
    row(DeletedThenHiddenAnchor, Y, N, Stays, ACCESS, Unconfirmed, NotVisible),
    // A history policy set below the folder (a `policy` row, carrier unchanged): a relist
    // only for a caller that can read that carrier.
    row(HistoryPolicyBelowHidden,   Y, Y, Stays, NOTHING, Confirmed, Confirmed),
    row(HistoryPolicyBelowReadable, Y, Y, Stays, RELIST,  Confirmed, Confirmed),
    // An access row in the check that confirms: ended, and left out of `confirmed`.
    row(EditInPlace,             Y, Y, SameCheck, ACCESS,  Unconfirmed, Confirmed),
    row(RevokeBelowImplicit,     Y, N, SameCheck, NOTHING, NotVisible,  NotVisible),
    // A file's own ACL revoked in place (the file is its carrier) in the held folder: no
    // ending, the folder is listed again.
    row(FileAclRevoke,           Y, Y, Stays, RELIST,  Confirmed,   Confirmed),
    // A history policy on the held folder itself: a relist only for a caller that can read
    // its carrier.
    row(HistoryPolicyOnHiddenFolder,   Y, Y, Stays, NOTHING, Confirmed, Confirmed),
    row(HistoryPolicyOnReadableFolder, Y, Y, Stays, RELIST,  Confirmed, Confirmed),
    // A purge changes no listing entry: no line at all, whatever the caller can read.
    row(PurgeOnHiddenFolder,           Y, Y, Stays, NOTHING, Confirmed, Confirmed),
    row(PurgeOnReadableFolder,         Y, Y, Stays, NOTHING, Confirmed, Confirmed),
    // Not listed: the reviewer's rows for a caller that cannot see the folder before the
    // change (it is never confirmed, so nothing can reach it: the rows above show it).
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
async fn an_ending_reaches_every_caller_that_can_see_the_folder_and_no_other() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/pub/p.md", "x").await;
    let mut wrong = Vec::new();
    for (at, row) in TABLE.iter().enumerate() {
        let top = format!("/r{at}");
        if let Err(error) = run_row(&app, &top, row).await {
            wrong.push(error);
        }
    }
    assert!(wrong.is_empty(), "rows that differ:\n{}", wrong.join("\n"));
}

/// Runs one row; the difference from its expected outcome, if any.
async fn run_row(app: &TestApp, top: &str, row: &Row) -> Result<(), String> {
    let label = format!(
        "{:?} before={} after={} {:?}",
        row.change, row.before, row.after, row.mode
    );
    let folder = folder_of(top, row.change);
    set_up(app, top, row).await;
    let (ended, then, next) = match row.mode {
        Stays => {
            let mut feed = Feed::new(app).await;
            let alice = feed.hub_register(reader(ALICE));
            let first = feed.subscribe(alice, &folder, None).await;
            let initial = state_in(&first, alice, &folder);
            change(app, top, row).await;
            let outcome = feed.check(Vec::new()).await;
            let ended = got_for(&outcome, alice, &folder, &label)?;
            let then = if feed.hub.holds(alice, &folder) {
                Confirmed
            } else if matches!(ended, Got::Ended(_)) {
                Unconfirmed
            } else {
                initial
            };
            if follow_up(app, top, row).await {
                let outcome = feed.check(Vec::new()).await;
                let after = got_for(&outcome, alice, &folder, &label)?;
                if after != NOTHING {
                    return Err(format!("{label}: after the follow-up, got {after:?}"));
                }
            }
            let next = feed.subscribe(alice, &folder, None).await;
            (ended, then, state_in(&next, alice, &folder))
        }
        Reconnects => {
            let before = FeedSnapshot::current(app.state.db.pool()).await.unwrap();
            change(app, top, row).await;
            let mut fresh = Feed::new(app).await;
            let alice = fresh.hub_register(reader(ALICE));
            let first = fresh.subscribe(alice, &folder, Some(before)).await;
            let ended = got_for(&first, alice, &folder, &label)?;
            let then = state_in(&first, alice, &folder);
            let next = fresh.subscribe(alice, &folder, None).await;
            (ended, then, state_in(&next, alice, &folder))
        }
        SameCheck => {
            let mut feed = Feed::new(app).await;
            let alice = feed.hub_register(reader(ALICE));
            change(app, top, row).await;
            let first = feed.subscribe(alice, &folder, None).await;
            let ended = got_for(&first, alice, &folder, &label)?;
            let then = state_in(&first, alice, &folder);
            let next = feed.subscribe(alice, &folder, None).await;
            (ended, then, state_in(&next, alice, &folder))
        }
    };
    let got = (ended, then, next);
    let expected = (row.got, row.then, row.next);
    if got == expected {
        Ok(())
    } else {
        Err(format!(
            "{label}: (got, then, next) {got:?}, expected {expected:?}"
        ))
    }
}

/// The row's folder: `top/s/x`, `top/s` for the implicit rows, `top/s/l/x` below a link.
fn folder_of(top: &str, change: Change) -> FsPath {
    match change {
        OuterEditImplicit | RevokeBelowImplicit => p(&format!("{top}/s")),
        LinkToHiddenTarget => p(&format!("{top}/s/l/x")),
        HistoryPolicyOnHiddenFolder
        | HistoryPolicyOnReadableFolder
        | PurgeOnHiddenFolder
        | PurgeOnReadableFolder => p(&format!("{top}/s/x/h")),
        _ => p(&format!("{top}/s/x")),
    }
}

/// The ACLs and the folder (or link) before the change. `T` is the top folder's carrier,
/// `S` the anchor at `top/s` (`X` at `top/s/x` for the implicit rows).
async fn set_up(app: &TestApp, top: &str, row: &Row) {
    let s = format!("{top}/s");
    let x = format!("{s}/x");
    match row.change {
        AnchorDeletedThenRevoke | AnchorMovedThenRevoke => {
            set_acl(app, top, readers(true)).await;
            set_acl(app, &s, readers(true)).await;
            app.root().seed_text(&format!("{x}/f.md"), "x").await;
        }
        OuterEditDeeperAnchor => {
            set_acl(app, top, readers(false)).await;
            set_acl(app, &s, readers(true)).await;
            app.root().seed_text(&format!("{x}/f.md"), "x").await;
        }
        OuterEditImplicit | RevokeBelowImplicit => {
            set_acl(app, top, readers(false)).await;
            app.root().seed_text(&format!("{x}/f.md"), "x").await;
            set_acl(app, &x, readers(true)).await;
        }
        DeletedThenHiddenAnchor => {
            set_acl(app, top, readers(true)).await;
            app.root().seed_text(&format!("{x}/f.md"), "x").await;
        }
        HistoryPolicyBelowHidden | HistoryPolicyBelowReadable => {
            set_acl(app, top, readers(true)).await;
            let h = format!("{x}/h");
            app.root().seed_text(&format!("{x}/f.md"), "x").await;
            app.root().seed_text(&format!("{h}/f.md"), "x").await;
            let readable = row.change == HistoryPolicyBelowReadable;
            set_acl(app, &h, readers(readable)).await;
        }
        HistoryPolicyOnHiddenFolder
        | HistoryPolicyOnReadableFolder
        | PurgeOnHiddenFolder
        | PurgeOnReadableFolder => {
            set_acl(app, top, readers(true)).await;
            let h = format!("{x}/h");
            app.root().seed_text(&format!("{h}/d/f.md"), "x").await;
            let readable = matches!(
                row.change,
                HistoryPolicyOnReadableFolder | PurgeOnReadableFolder
            );
            set_acl(app, &h, readers(readable)).await;
            set_acl(app, &format!("{h}/d"), readers(true)).await;
        }
        FileAclRevoke => {
            set_acl(app, top, readers(true)).await;
            // Another file keeps the folder visible after the revoke.
            app.root().seed_text(&format!("{x}/g.md"), "x").await;
            app.root().seed_text(&format!("{x}/f.md"), "x").await;
            set_acl(app, &format!("{x}/f.md"), readers(true)).await;
        }
        LinkToHiddenTarget => {
            let hidden = format!("{top}h");
            set_acl(app, top, readers(true)).await;
            set_acl(app, &hidden, readers(false)).await;
            app.root()
                .seed_text(&format!("{hidden}/d/x/f.md"), "x")
                .await;
            link(app, &format!("{s}/l"), &format!("{hidden}/d")).await;
        }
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
        AnchorDeletedThenRevoke | AnchorMovedThenRevoke => {
            if row.change == AnchorDeletedThenRevoke {
                delete_folder(app, &s).await;
            } else {
                let moved = app
                    .root()
                    .move_path(&MoveRequest {
                        from: p(&s),
                        to: p(&format!("{top}/moved")),
                        overwrite: false,
                        target_if_match: None,
                        executable: None,
                    })
                    .await;
                assert!(moved.status().is_success(), "{}", moved.status());
            }
            app.root().seed_text(&format!("{x}/f.md"), "x").await;
            set_acl(app, top, readers(false)).await;
        }
        OuterEditDeeperAnchor | OuterEditImplicit => {
            set_acl(app, top, &[OTHER, "carol"]).await;
        }
        LinkToHiddenTarget => {}
        RevokeBelowImplicit => set_acl(app, &x, readers(false)).await,
        DeletedThenHiddenAnchor => delete_folder(app, &x).await,
        HistoryPolicyBelowHidden
        | HistoryPolicyBelowReadable
        | HistoryPolicyOnHiddenFolder
        | HistoryPolicyOnReadableFolder => set_history(app, &format!("{x}/h")).await,
        PurgeOnHiddenFolder | PurgeOnReadableFolder => purge_row(app, &format!("{x}/h")).await,
        FileAclRevoke => set_acl(app, &format!("{x}/f.md"), readers(false)).await,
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
            delete_folder(app, &x).await;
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

/// What the caller got about `folder`: its `ended` and nothing else on it, a lone `relist`
/// of it, or no line at all.
fn got_for(
    outcome: &CheckOutcome,
    conn: ConnectionId,
    folder: &FsPath,
    label: &str,
) -> Result<Got, String> {
    let lines = outcome.lines.get(&conn).map_or(&[][..], Vec::as_slice);
    let ended = lines.iter().find_map(|line| match line {
        Line::Ended { folder: at, reason } if at == folder => Some(*reason),
        _ => None,
    });
    match (ended, lines) {
        (Some(reason), [_]) => Ok(Got::Ended(reason)),
        (None, []) => Ok(Got::Nothing),
        (None, [Line::Relist { folder: at }]) if at == folder => Ok(Got::Relist),
        _ => Err(format!("{label}: unexpected lines {lines:?}")),
    }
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

/// A second change after the first check, for the rows that have one: true when it ran.
async fn follow_up(app: &TestApp, top: &str, row: &Row) -> bool {
    if row.change != DeletedThenHiddenAnchor {
        return false;
    }
    let x = format!("{top}/s/x");
    app.root().seed_text(&format!("{x}/f.md"), "x").await;
    set_acl(app, &x, readers(false)).await;
    true
}

/// The row an admin's history purge of `path` writes: one `purge` row on the path, naming
/// its node and carrier.
async fn purge_row(app: &TestApp, path: &str) {
    app.owner_sql(&format!(
        "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id,
                              principal, actor)
         SELECT $1, gen_random_uuid(), id, 'purge', path, acl_node_id, 'admin', 'admin'
         FROM nodes WHERE tenant_id = $1 AND path = '{path}'"
    ))
    .await;
}

/// Sets a history policy on the anchor at `path`: a `policy` row with its carrier unchanged.
async fn set_history(app: &TestApp, path: &str) {
    let response = app
        .root()
        .request(Method::PUT, "/v1/anchors")
        .json(&PutAnchorRequest {
            path: p(path),
            history: Some(HistorySetting::On),
            window_days: None,
        })
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
}

async fn delete_folder(app: &TestApp, path: &str) {
    let response = app
        .root()
        .request(Method::POST, "/v1/delete-folder")
        .json(&DeleteFolderRequest { path: p(path) })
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
    assert_eq!(got_for(&outcome, alice, &folder, "revoke"), Ok(ACCESS));
    assert!(!feed.hub.holds(alice, &folder));
}
