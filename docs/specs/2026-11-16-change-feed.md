# Change feed: design

**Status:** designed on 2026-11-16 by the tech lead with the owner proxy, from the scope the
owner agreed on 2026-11-15/16 (the change-feed initiative,
decisions 1–6 and the defaults stated there). Owner decisions on the issue (#59,
2026-11-16): subscriptions by path (decision 1), trust from the cursor of a folder's first use
(decision 5), and the hard-to-reverse items approved (the `changes.xid` column and index, and
the `/v1/feed` wire format). Owner approval of the design (#59, 2026-11-16): the cross-tenant
read through the definer function (decision 3, "a good compromise to allow scale"), the drop
rule (decision 5), and a mount whose `--root` crosses a link staying on the 1 s rule
(decision 4; the fix is a follow-up). Rebased on main at 6e3d68e (large-file writes, #58; see "After
large-file writes"). Updated on 2026-11-17 to follow the build: where a ruling during the build
changed a decision, the text says so with "(changed during the build: …)".

## Goal

While a folder is subscribed, the mount answers lookups, `stat`s, listings and "not found"
from its cache with no request to the server. A change made by another mount, or by an API
client, still shows within about 1 s. Busy tool folders (`node_modules`, `.git`) stop costing
a request every second.

The mount keeps one websocket to the server, the **change feed**. Over it, the mount names the
folders whose answers it holds (**folder subscriptions**), and the server sends a line for each
change in those folders, plus a **feed cursor** about every 250 ms. An answer in a subscribed
folder stays valid while the cursor keeps arriving. Without a feed, the mount uses today's 1 s
rule.

## Done when

- **Hard gates (correctness):**
  - Two mounts: mount B changes a file and mount A sees it within 1 s, in three shapes: a
    polling loop (`while [ ! -f done ]`), a folder quiet for 60 s before the hand-off, and a
    read-then-write script. Refused saves are no more than today.
  - A server instance drained during the run: no answer older than 1 s; the mount reconnects
    and receives every change.
  - A server instance killed with no clean close (and a network cut with no close): the same.
  - A long transaction that commits after a short one: the feed sends both (out-of-order
    change ids), also when the mount resumes on another instance between the two commits.
  - A change committed between the mount's cursor and the confirmation of a new subscription
    shows within 1 s (decision 4).
  - Access rules: no line for a path the token cannot read; removed access ends the
    subscription and drops what the mount cached there.
- **Goal, measured (not gated):** while the feed is connected, at most 1% of requests during
  `npm ci` and `npm install` are repeat `stat` or listing requests for subscribed folders no
  one else changed. A miss means looking for the next improvement.
- **Cost gate** (server benchmark, local Postgres; see "Cost of a check"): a check with no
  changes takes at most 2 ms at the median, the same at 1, 1,000 and 10,000 tenants with a
  subscription. Owner decision on PR #60, 2026-11-17: at 1,000 changes a second spread over
  100 groups, at most 75 ms at the median; while one transaction stays open across many
  checks, at most 2 ms at the median with no writes and at most 3 ms while other tenants
  write.
- **Reported:** wall time, total requests, share of answers trusted through the feed, folders
  subscribed per step, feed frames per second, checks per second, feed statements per second,
  milliseconds per check (median and p99), and rows read per check; for `npm ci`, `npm install`, `git status` and `git checkout`, cloud-like, against
  the latest run. The numbers set the 2,000-folder default. The remote-mount profile runs once,
  at the very end, after the cloud-like numbers satisfy the owner, and not as part of this work
  (owner's standing rule).

## Context (main, 6e3d68e)

- **Three 1 s settings** (`crates/mindmount-mount/src/config.rs:10-12`): `attr_ttl` (kernel
  entry and attribute timeout), `negative_ttl` (kernel "not found" timeout) and
  `metadata_freshness` (the mount's own record freshness). Set only in the `--config` TOML file.
- **The mount's caches are keyed by path.** `MetaCache` (`meta.rs:30-38`, `records:
  HashMap<FsPath, Record>`) stamps each answer with when its request was sent; `fresh_record`
  (`meta.rs:269-273`) trusts it for `metadata_freshness`; records are pruned after
  `max(ANSWER_WINDOW, freshness)` = 120 s (`meta.rs:103-105`, `own_change_log.rs:14`). A
  `404` is kept as an absence the same way. Folder prefetch answers found / not found from a
  listing for one window (`core/recent_listings.rs`, `RecentListings::new(metadata_freshness)`,
  `core/mod.rs:191`). A subtree snapshot is trusted while `is_fresh(freshness)`
  (`prefetch.rs:120-122`). `LastListings` (`core/listings.rs`) keeps the names of a folder's
  last listing for `rmdir` after `rm -r`.
- **Own changes win over older answers** (`meta.rs:12-17`, `own_change_log.rs`): an answer whose
  request was sent before this mount changed the path, or a folder above it, is dropped.
- **Kernel.** The mount clears attributes only (`KernelNotifier::inval_inode`,
  `notify.rs:9-12`, called from `core/read.rs:102,284,338`); it never clears names.
- **Folders are implicit.** A folder exists while something is stored under it; only anchors
  are rows (glossary "Implicit folder", "Node"). `EntryMeta::implicit_dir` has `node_id: None`
  (`crates/mindmount-proto/src/types.rs:116-136`). An implicit folder is visible to a caller
  exactly when it has a readable descendant (`store/listing.rs:253-275`).
- **`changes`** (`migrations/0001_init.sql:89-111`): `id BIGINT GENERATED ALWAYS AS IDENTITY`
  (taken at insert, not at commit), `node_id`, `op`, `path`, `old_path`, `acl_node_id`,
  `old_acl_node_id`, `actor`, `created_at` (transaction start). Hash-partitioned by tenant
  (32 partitions), row-level security by tenant (`0001_init.sql:131-145`). Never pruned. One
  request writes many rows in one transaction: `record_changes` inserts them in one statement
  (`store/audit.rs:260-273`), a folder move writes one row per moved node
  (`store/moves.rs:310-325`), and a `/v1/batch` group commit puts many operations in one
  transaction. 0008 added `op = 'purge'` and `changes_created`.
- **Reading `changes`.** `GET /v1/changes` (`CHANGES_SQL`, `store/history.rs:24-49`; `list_changes`, `:86`) shows the
  new side of a row when its recorded carrier is readable and the node's current carrier is
  readable when the node still exists; the old side of a move when its recorded old carrier is
  readable; `acl`, `policy` and `purge` rows to admins only. Token paths are applied in Rust
  (`check_requested_path`, `store/access.rs:189`). History is at physical paths: a path through
  a link answers with its target's rows (`history.rs:81-83`).
- **Tenancy.** Each request runs in a tenant transaction (`db.rs`, `tenant_tx`,
  `tenant_read_tx`); the server refuses a role that skips row-level security (`RoleIsolation`,
  `db.rs:12-31`). Background jobs loop over tenants one transaction each (`jobs.rs:197-211`).
  No read replicas.
- **Several instances.** Any number of server instances share one database, behind any load
  balancer, through PgBouncer in transaction mode; `LISTEN/NOTIFY` was rejected for that
  (`docs/specs/2026-11-12-several-server-copies.md`, decision 4). A draining instance answers
  `Connection: close` for `shutdown_drain` (5 s, `config.rs:76-83`, `app.rs:129-143`).
- **Postgres 17+** is already required (`README.md:360`); the snapshot functions need 13+.
- **No push.** No long-poll, server-sent events, websocket or `LISTEN/NOTIFY` in the server.
  axum 0.8 is used without its `ws` feature (`crates/mindmount-server/Cargo.toml:20`). The
  client is reqwest 0.13 (`Cargo.toml:20`).
- **The mount spec** lists "Push notifications of remote changes" as a non-goal
  (`docs/specs/2026-10-24-mindmount-mount-design.md:75`) and "Change notifications (long-poll
  on `changes.id`)" as future work (`:932`).
- **Tests.** The server `it` binary already runs two server instances on one database
  (several-server-copies decision 10). The mount e2e stack (`docker/mount-e2e/`) has one
  server behind toxiproxy and two mounts, `mount-a` and `mount-b`
  (`tests/test_two_mounts.py`).

## Decisions

Decisions 1–6 of the initiative note and its stated defaults are the scope and are not
repeated in full. The design decisions below were answered by the owner proxy or set as
defaults by the tech lead; the issue's decisions comment lists each with its implications and
reversibility.

1. **A folder subscription names the folder's path, not a node id** (proxy, question 1; owner
   decision on #59, 2026-11-16). Most
   folders are implicit and have no node id, so "by node id" in the note's decision 2 would
   leave `node_modules` uncovered. The note meant that the mount owns the list; the key is the
   path, the same key as the mount's cache. A renamed anchor does not carry its subscription
   along; the note already drops a moved folder's cache.
2. **Lines for a row's path go to its parent folder; a subscribed ancestor gets at most one
   line for its child on that path** (proxy, question 1; narrowed in its pre-review). A row at
   `/p/a/b/f` gives a line for `/p/a/b/f` to a subscription of `/p/a/b`. For a subscription of
   `/p`, only rows that can make a child appear or vanish count (`create`, `delete`, `move`,
   `restore`, `link`, `unlink`): the instance stats the child `/p/a` once per check, in the same
   batched stat, and sends a normal `entry` or `gone` line. A content write deep below counts
   for nothing. The mount ignores a line that matches what it holds, and an implicit folder's
   `EntryMeta` does not change while it exists, so `npm ci` under a subscribed project root
   costs the root nothing.
3. **One query per check for all tenants, through one narrow function past row-level
   security** (owner's scale concern on #59: thousands of tenants; replaces the proxy's
   question-2 answer of one query per tenant). The cost of a check follows the number of
   changes, not the number of tenants. One `SECURITY DEFINER` function,
   `mindmount_feed_rows(since pg_snapshot, max_rows bigint)`, reads `changes` across tenants
   through an index on `xid` (a partitioned index: one per hash partition) and returns only
   seven routing columns of `changes`: tenant, `op`, `path`, `old_path`, node id and the two
   carriers. It reads nothing of `nodes`, and returns no content, no actor and no context.
   What the check needs of the rows' nodes (the carrier now, whether the node is a link), each
   group's readable carriers and the lines' stat are read by two functions with the caller's
   rights, `mindmount_feed_nodes` and `mindmount_feed_groups`, under each tenant's row-level
   security, and only for tenants with subscriptions on the instance and rows in the check
   (changed during the build: the design read `is_link` and the node's carrier in the definer
   function's join with `nodes`; narrowed after measurement, with the team lead's approval,
   within the owner's "routing columns only"). Everything a mount sees, the line's content and
   its access filter, is still built under the tenant's row-level security, and only for
   tenants with a matching row. A misrouted row cannot show another tenant's data: the line's stat runs in the
   subscriber's own tenant and answers about the subscriber's own path. The function is owned by
   the role that owns the tables (the migration role), as the table owner skips row-level
   security that is not forced; no new role and no second connection string. `RoleIsolation`
   keeps refusing an app role that skips row-level security. See "Needs your call" in the
   decisions comment, and "Reading across tenants" below for the alternatives.
4. **Folders at or below a link are not subscribable** (proxy, question 3). `changes` holds
   physical paths, and the mount asks by the path it sees, so a subscription through a link
   would never match. The server, not the mount, decides: it resolves every subscribed path and
   refuses one that crosses a link the caller can see (`refused`, reason `link`). Such folders
   keep the 1 s rule. A folder under a link the caller cannot see is refused `not_visible`,
   like an unreadable folder: refusing it `link` would tell that the link exists, where the
   stat route answers "not found" (decision 6).
   A link can reach a path at or above a subscription in more ways than a `link` row: moves
   and restores carry links (`store/moves.rs:34-47`). So any row about a link node (`link` and
   `unlink` rows, and any row whose node is a link, which the check reads through
   `mindmount_feed_nodes` under row-level security) ends the subscriptions at or below its path and its old path (`ended`, reason
   `link`), whatever other rows the same change wrote (spec review): every confirmed
   subscription there, for every connection of the tenant, as for access changes. A link's
   own entry also
   depends on its target: it shows only when the caller can see the target
   (`store/stat.rs:157-178`), and a change of the target writes no row at the link's path. So
   the mount never trusts a link's entry beyond 1 s.
5. **The trust point is the cursor the subscription catches up from** (proxy, question 4;
   owner decision on #59, 2026-11-16; refines the note's decision 2, "fetched after the server confirmed the folder's
   subscription"). The mount records, at a folder's first use since its subscription began,
   the cursor it held then (its trust cursor). A `subscribe` message carries the oldest trust
   cursor of the folders in it; one catch-up from there is still exact for all of them. The instance registers the folders
   and sends lines for every row committed after that cursor in those folders, then confirms.
   A cursor ahead of the check's snapshot (its xmax above the snapshot's: after a reconnect to
   an instance whose checks run behind) answers `start_over`. The trust window is the mount's
   `metadata_freshness`, never longer (changed during the build: the design said 1 s
   throughout; a mount set to a shorter freshness gets a shorter window).
   An answer in a confirmed folder is trusted beyond the mount's `metadata_freshness` (1 s by
   default) when its request was sent after the
   mount received the folder's trust cursor: its read started after the cursor's snapshot, and
   every row committed after that snapshot reaches the mount as a line. A folder's first answer
   is trusted at once, which matters for npm's folders touched once, even though subscribes are
   batched for up to one check interval. Two guards:
   - The catch-up runs inside the instance's check task and ends at the snapshot of the last
     finished check; the next check carries on from there. No seam can lose a row.
   - A line that arrives while a request covering the same path is in flight leaves that
     request's answer on the 1 s rule. "Covering" means a request for the path, a listing of
     its folder (a listing of several pages counts from its first page's request), or any line
     for a folder above the path (`gone`, `relist`, `ended`). The answer may carry the state
     before the line's change, and the 1 s rule bounds that.
   - **A line never replaces newer state** (spec review, two rounds). A line is built at check
     time; an HTTP answer, or the mount's own save, can land after that and before the line
     arrives, and the in-flight guard cannot see a request that already finished. Versions
     order states of one node only: a delete and re-create gives a new node that no version
     comparison can place before or after the one held. So:
     - a line that matches what the mount holds is ignored (this covers the mount's own
       changes, with no mount id);
     - an `entry` for the node the mount holds at a lower or equal version is ignored (an own
       save v6 acknowledged before a v5 line arrives stays v6). At an equal version with another
       `executable` flag it drops the record instead: the flag has no version
       (`2026-12-27-executable-files.md`);
     - an `entry` for the node the mount holds at a higher version, or a line for a path the
       mount holds no record of, is applied in place;
     - every other line that differs from what the mount holds (another node, a `gone`, an
       `entry` where the mount holds an absence or a listing without the name) drops the
       record and the name's place in the folder's listing, so the path falls back to the
       1 s rule and the next use asks the server.
     A dropped record costs one request and is never wrong. A line applied where the mount held
     nothing can be older than the server only by changes committed after its check, and those
     reach the mount as lines in the next check. One exception (found during the build): a line
     for a path this mount changed, or under a folder it changed, in the last 120 s (the answer
     window) where it holds no record is not applied but only drops (any absence or listing
     entry, and the kernel's entry), so the next use asks the server. A line built before an own
     delete would otherwise bring the file back. Ordering a line against an own write by change
     position is not possible today, since write responses carry none (a possible follow-up).
     The mount's own saves are never rolled back, so refused saves are no more than today.
6. **Lines are filtered by the row's carriers first, then built by the stat code** (proxy
   pre-review of the design, change 2). A row gives a line about its new path only when the
   token can read the row's carrier and the node's current carrier (when the node still
   exists), and a line about its old path only when the token can read the row's old carrier:
   the rule `GET /v1/changes` uses (`history.rs:24-28`). Token paths apply too. `acl`, `policy`
   and `purge` rows give no content lines. Each line's content is then the answer of the
   existing stat code under the token's access, never a second filter written for the feed.
   The stat is batched per Caller (principal, groups, scopes and token paths), not per
   connection, so ten mounts of one agent cost one stat, and an admin token's answer never
   reaches another token of the same principal (changed during the build: the design grouped
   by principal and token paths only).
   - **Access changes end subscriptions** (proxy pre-review). A grant writes one `acl` row and
     no rows for the files under it, so a mount that holds "not found" there would keep
     trusting it. Carrier changes of a whole subtree are written as `acl` rows, and as
     `policy` rows when an anchor is removed (`store/acl.rs:393-402`,
     `store/anchors.rs:275-284`). So an `acl` row, or a `policy` row whose `old_acl_node_id`
     differs from its `acl_node_id`, ends every subscription at or below that row's path:
     `ended {folder, access_changed}`, one reason for a grant and a revoke. The mount drops
     what it cached there and subscribes again at the next use. No stream of `gone` lines,
     and no per-connection logic about whether access got better or worse.
     **Every confirmed subscription below ends** (decision 6 as the owner approved it;
     restated during the build). The ending goes to every connection of the tenant that holds
     a confirmed subscription at or below the row's path (and, for a link row, its old path),
     with no filter by carriers. This is safe because a subscribe confirms only folders the
     caller can see (see "A subscribe never tells existence"), and a resubscribe on a fresh
     instance checks visibility again: the path in `ended` is the subscriber's own folder,
     which it already knows, never a hidden one. A folder that ends for a connection gets no
     other line on it from that check. When a check sends `relist` for a folder to a caller
     whose stat no longer shows it (a revoke below an implicit folder, say), the connections
     of that caller that hold the folder get `ended {access_changed}` for it and are
     unsubscribed, instead of a relist that would go nowhere. The same holds for a held folder
     with a line in the check whose stat no longer shows it: a delete or a move writes no access
     row, so the folder ends in that check, in place of its lines, and a hidden anchor or link
     made there later tells the connection nothing. A `policy` row that changed no carrier (a
     history policy, an anchor made or removed with its carrier) relists the folders above and
     the folder at its own path only for callers that can read its carrier; an `acl` row's
     relists above are not filtered, as they remove a stale implicit entry after an in-place
     revoke. A `purge` row (an admin history purge) changes no listing and relists nothing. A
     folder confirmed and ended by the same check is left out of that check's `confirmed`. The
     table test `feed::endings` checks every kind of change for a caller who can see the folder
     before only, after only, both and neither, staying on its instance, reconnecting to a fresh
     one, or subscribing in the check that reads the change. An access change also changes
     answers above its path (spec review): the anchor's own entry (an unreadable anchor shows as
     an implicit folder, `store/stat.rs:180-191`), the write bit, and whether an implicit folder
     above it is visible (`store/listing.rs:253-275`). So the same row sends `relist` to the
     subscription of its parent folder and of every subscribed folder above, to each connection
     whose token stat shows that folder. Access changes are rare admin acts, so a few listings
     are cheap. Moves need no such trigger, although every `move` row has `old_acl_node_id` set
     (`store/audit.rs:146-157`): a moved node's lines are already filtered by its old and new
     carrier, so a move into a readable folder gives an `entry` and a move out gives a `gone`
     only to tokens that could read it before.
   - **Every other `policy` row relists too** (changed during the build). An anchor created
     or removed with no carrier change, or a history policy set, writes only a `policy` row: no
     `create` or `delete`, and `policy` rows give no content lines. Such a row ends nothing,
     and sends `relist` to its parent folder and every subscribed folder above, so they learn
     of the anchor's entry by listing again; only to tokens that can read the row's carrier,
     so a token learns nothing of a policy on something it cannot see (changed during the
     build). Every `relist`, whatever its cause, goes only to tokens whose stat shows the
     folder.
   - **A subscribe never tells existence** (proxy pre-review; changed during the build).
     "Not found" and "forbidden" look the same to a token, so a missing folder and an
     unreadable one get the same answer: refused `not_visible`. A subscribe confirms only a
     folder the token's stat shows (it exists and the token can see it, an implicit folder
     with a readable descendant included), read with the same stat code as the route. The
     refusals are `link` (decision 4; only for a link the caller can see), `outside_paths`
     (the token's own claim), `not_visible` and `limit` (`max_folders`). A folder the
     connection held and can no longer see is dropped from the hub with the refusal. The mount
     keeps such a folder on the 1 s rule and may subscribe it again at a use a second or more
     later: a folder it just created may reach the subscribe before its create commits.
7. **One reconnect path; no overlapping connections** (proxy pre-review, change 1). At the
   connection's age limit, at a drain, at the token's expiry and when a slow mount's queue is
   full, the instance sends `going_away` (where it can) and closes. The mount reconnects with its
   set and cursor, and the new instance's catch-up covers everything after the cursor. Trust lasts
   until 1 s after the last cursor, so a reconnect that finishes within 1 s loses nothing; a
   slower one puts answers on the 1 s rule for a moment. Freshness is unharmed either way.
   - **A confirmation belongs to one connection** (spec review). After a reconnect every folder
     is unconfirmed again: cursors on the new connection do not extend trust for a folder until
     the new connection confirmed it, after its catch-up. Until then, answers in folders
     confirmed on the old connection stay trusted until 1 s after the old connection's last
     cursor's snapshot, so a reconnect that finishes within 1 s loses nothing.
   - **Which cursor a resubscribe catches up from** (spec review). Folders confirmed on the old
     connection resubscribe from the mount's last cursor and keep their trust cursors: the rows
     between the two arrived on the old connection. Folders only requested, never confirmed,
     resubscribe from their own oldest trust cursor, in a separate `subscribe`, because their
     catch-up never ran. On `start_over` every folder's trust cursor becomes the `start_over`
     cursor, so no answer sent before it is trusted again.
   - `going_away` carries a reason: `age`, `drain`, `token` or `slow`, so the mount knows
     which reconnect delay applies (decision 10).
   - **A silent connection is given up** (changed during the build: a cut with no close, or
     an instance killed, left the mount waiting on a socket that would never answer). The
     mount pings the server every 5 s (RFC 6455 Ping; the server answers with a Pong), and any
     frame that arrives counts as heard. After 10 s with nothing heard (two pings, and 40
     times the 250 ms cursor interval), or a frame (a ping included) it cannot send within
     10 s, the mount ends the connection and reconnects, with the backoff of decision 10. A
     socket error is a lost connection, not a silent one. An instance with no subscription
     sends no cursor, so the pong is what keeps an idle connection alive.
   - **A close with 1011** (changed during the build) ends a connection whose lines the
     instance failed to build three checks in a row, or one whose subscribe it could not
     answer for a database error (see "Error handling"). No `going_away` comes before it.
8. **The heartbeat is the cursor, sent after every check, about every 250 ms** (tech lead;
   proxy accepted, flagged for the owner). The note says "a heartbeat about every second" and
   "trusts answers only until 1 s after the last heartbeat"; with a 1 s heartbeat, trust would
   lapse at every jitter. Cost: about 4 small frames a second per mount, 40,000 a second at
   an instance's 10,000-connection cap. The report measures it.
   - **Trust counts from the snapshot, not from the arrival** (spec review). A check that runs
     long, or a catch-up inside it, makes a cursor's snapshot older than its arrival. The
     `cursor` message carries `age_ms`, the time from taking the snapshot to writing the
     message on the socket: each connection serializes its cursor just before it writes it,
     so the wait in its send queue, behind the check's other frames and a slow write, is part
     of it. The mount takes as the cursor's arrival the time it read the first frame of that
     check's burst (its `lines`, say; not after handling them), and trusts until arrival −
     `age_ms` − the longest time the message may have spent on the network +
     `metadata_freshness` (1 s). That network time is bounded by the largest round trip of the
     connection's last 4 pings (several, so one fast ping does not shrink it), the connect
     round trip (TCP, TLS and the upgrade) before the first pong, or how long the oldest
     unanswered ping has been out, whichever is longest (changed during the build). Accepted
     residual: bytes already in the kernel's send buffers behind a large frame, written before
     the cursor and not yet read by the mount, are in neither. A failed check sends no
     `cursor` message at all, so every mount's trust runs out. A failure inside one (tenant,
     Caller) group fails only that group: the check's other lines and its cursor still go out
     (changed during the build; see "One snapshot per instance").
9. **JSON text frames with a `type` field** (tech lead; proxy accepted), in the style of
   Kubernetes watch events, and the same serde types the rest of the API uses. One message per
   frame.
10. **Defaults** (tech lead; proxy accepted, and judged frame size, queue length and backoff
    numbers small defaults the owner leaves to the team): `feed.max_connections` 10,000 per
    instance (0 refuses every feed, on the same code path), `feed.max_folders` 2,000,
    `feed.check_interval_ms` 250, `feed.idle_secs` 20 (sent to the mount in `hello`),
    connection age 10–15 minutes at random (`feed.connection_age_min_secs` 600,
    `feed.connection_age_max_secs` 900), catch-up limit 10,000 rows **read** (matched or
    not; more answers `start_over`, so a mount away for long cannot stall the shared check
    task), check row limit 50,000 rows read (`feed.check_row_limit`; added during the build,
    see "One snapshot per instance"), send queue 1,000 messages per connection, line collapse
    above 100 lines for one folder in one check (the note's number). Mount reconnect: none
    after `going_away` at the age limit; a random 0–1 s after a drain or a lost connection
    (1001 after a drain, 1013, a protocol error, a socket error), with the backoff
    starting over at 1 s; exponential backoff from 1 s to 30 s while attempts fail (a refusal
    such as `503` or `401`, an unreachable server, or an end before `hello`). Changed during
    the build: after a silent end (decision 7), a 1011 close or a 1008 close, the backoff is
    not reset: the mount waits the current backoff plus a random 0–1 s, and doubles the
    backoff. A path that keeps going silent, a token the server keeps failing on, or an
    expired token is retried at most about every 30 s, and the mounts of one instance not all
    at once. The feed route answers `401` to a token past its `exp`, even inside the 60 s
    clock-skew leeway the other routes allow, as its connection would close with 1008 at
    once.
11. **Words** (initiative): change feed, folder subscription and feed cursor are added to the
    glossary with this spec. "Server instance" (or "instance") names a running server, as in the
    several-server-copies spec; the note's word for a running server means an instance.
12. **`start_over` and `hello` carry a fresh cursor** (proxy pre-review; spec review). Each
    holds the instance's last finished snapshot; when it has none (the check task runs only
    while some connection has a subscription, and the instance forgets its snapshot when the
    last subscription ends), the instance takes `pg_current_snapshot()`, and that becomes its
    starting snapshot. No old snapshot is handed out or scanned from. A stale cursor would hit
    the catch-up limit again.
13. **`relist` makes the mount list the folder once** (proxy pre-review; the note's "list it
    again"). At the folder's next use the mount lists it (paged, a few requests), and that
    listing replaces every record in it. A mount writing hundreds of files into one folder
    (npm extracting a package) then pays one listing, not one `stat` per file. The report
    counts `relist` lines per step, so a change of the 100 threshold rests on data. The 100
    lines are counted after the carrier and token-path filter, so a `relist` never tells of
    activity in files the token cannot read.
14. **A move is two lines** (tech lead; refines the note's decision 5, "deleted / moved to"):
    `gone` at the old path and `entry` at the new one, each sent to its own parent folder's
    subscription and filtered by its own carrier. A "moved to" field would name a path the
    token may not be allowed to see. A row at a subscribed folder's own path (an anchor
    created, removed or moved) also sends `relist` to that folder.

## Approaches

The note settled the approach after a grilling session: one websocket per mount with
subscriptions held in the instance's memory, and a Postgres snapshot as the cursor, as in PgQ. The
alternatives dropped there:

- **Transport:** long-poll with the whole set on each request (the set resent every second),
  server-sent events plus `POST`s (needs sticky routing so the `POST` reaches the stream's
  instance), and gRPC (a second server stack).
- **Cursor:** `changes.id` and `created_at` both skip a long transaction that commits late;
  `LISTEN/NOTIFY` does not work through PgBouncer in transaction mode.
- **Trust without a feed:** trust by this mount's use, and trust growing with a folder's age
  (as NFS does). Both show the first change after a quiet period late.

Within that, this design chose between: subscriptions by path or by node id (decision 1); full
lines to every ancestor or only to the parent (decision 2); one query per tenant, a `SECURITY
DEFINER` function, or a role that skips row-level security (decision 3); refusing folders
under links or mapping physical paths back to link paths (decision 4); the confirmation or the
cursor as the trust point (decision 5); and overlapping connections or one reconnect path
(decision 7).

## Design

### 1. The cursor

**Migration `0010_change_feed.sql`** (0009 is `0009_content_hash.sql`, from large-file
writes):

```sql
ALTER TABLE changes ADD COLUMN xid xid8 NOT NULL DEFAULT pg_current_xact_id();
CREATE INDEX changes_xid ON changes (xid);                     -- the check, all tenants
CREATE INDEX changes_tenant_xid ON changes (tenant_id, xid);   -- a catch-up, one tenant

-- A definer function for the feed check; it reads `changes` only and returns routing
-- columns of the rows that became visible since `since`, for every tenant, and nothing of
-- `nodes`. Called by name from
-- the check task only. Each statement reads at most `max_rows` (the check's limit plus one).
CREATE FUNCTION mindmount_feed_rows(since pg_snapshot, max_rows bigint)
RETURNS TABLE (tenant_id uuid, op text, path text, old_path text, node_id uuid,
               acl_node_id uuid, old_acl_node_id uuid)
LANGUAGE plpgsql STABLE STRICT SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
SET max_parallel_workers_per_gather = 0
SET plan_cache_mode = force_generic_plan
SET jit = off
SET enable_seqscan = off
AS $$
BEGIN
  -- Not visible in `since`: started at or after its xmax, or in progress then; the second
  -- statement runs only when transactions were in progress.
  RETURN QUERY SELECT … FROM public.changes c
    WHERE c.xid >= pg_catalog.pg_snapshot_xmax($1)
      AND c.xid < pg_catalog.pg_snapshot_xmax(pg_catalog.pg_current_snapshot())
    LIMIT $2;
  IF EXISTS (SELECT FROM pg_catalog.pg_snapshot_xip($1)) THEN
    RETURN QUERY SELECT … FROM public.changes c
      WHERE c.xid = ANY(ARRAY(SELECT pg_catalog.pg_snapshot_xip($1))) LIMIT $2;
  END IF;
END $$;
REVOKE ALL ON FUNCTION mindmount_feed_rows(pg_snapshot, bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION mindmount_feed_rows(pg_snapshot, bigint) TO mindmount_app;

-- Caller's rights, under row-level security (not SECURITY DEFINER). Each takes one JSON
-- document per tenant or group, sets each tenant transaction-locally in turn, and puts back
-- the tenant setting it found. SET search_path = public, pg_catalog, pg_temp, and the same
-- planner settings as above. EXECUTE revoked from PUBLIC, granted to mindmount_app.
CREATE FUNCTION mindmount_feed_nodes(tenants text[])   -- node facts: carrier now, is a link
RETURNS TABLE (grp integer, id uuid, acl_node_id uuid, is_link boolean) …;
CREATE FUNCTION mindmount_feed_groups(groups text[])   -- per group: readable carriers, stat
RETURNS TABLE (grp integer, part text, carriers uuid[], failure text, …) …;
```

(Changed during the build: the design's sketch read `nodes` in the definer function and made
one call per group. The migration's comments give each setting's measured reason.)

**Two indexes, and why.** `changes` is hash-partitioned, so each is a partitioned index: one
local index per partition. `changes_xid` serves the check across tenants (32 probes per check).
`changes_tenant_xid` serves a catch-up, which reads a long range of one tenant: through
`changes_xid` it would count other tenants' rows against the 10,000-rows-read limit and answer
`start_over` far more often. The extra index costs one more index insert per change row; the
existing server benchmark reports the write cost before and after (one line).

**No rescan for long transactions** (proxy, the way PgQ reads). A row is not visible in `S1`
exactly when its `xid` is at or above `pg_snapshot_xmax(S1)`, or is one of the transactions in
progress at `S1` (`pg_snapshot_xip(S1)`). So the read is the new range plus one probe per
transaction that was in progress, never everything since `xmin(S1)`. A transaction held open
for minutes costs one probe per check, and its rows are read once, in the first check whose
snapshot sees it committed. Rows that are not yet committed at `S2` are not visible to the
check's transaction, so they are not read. The catch-up reads the same way.

**Definer hygiene.** Owned by the migration role, which owns the tables and is separate from
the app role (`RoleIsolation` refuses an app role that owns the tables), so the function skips
row-level security as the table owner does. It is static PL/pgSQL: every statement is fixed,
and no SQL is built from text. `search_path` is `pg_catalog, pg_temp` (`pg_temp` last), and
every name is schema-qualified, so a caller's objects cannot stand in for them. The parameter
is a `pg_snapshot`, so a malformed cursor fails at the cast, before the function runs. It is
`STRICT`: a `NULL` limit reads nothing, never everything. It reads `changes` only and returns
the seven routing columns. `EXECUTE` is revoked from `PUBLIC` and granted to `mindmount_app`
only. Who can call it and see what: only the app role, and only routing columns. The app role
can already set any tenant (`db.rs` `tenant_scope_sql`), so the function gives it no power it
lacks; what it removes is the per-tenant loop.

**How it is planned** (found during the build; `query_plans` checks it). The function runs at
every check of every instance and nearly always finds nothing, so its cost is plan start-up,
which grows with the partitions each statement touches (32 per statement). Hence two
statements, not one: the in-progress statement runs only when the snapshot had transactions
in progress (both arms with a node join in one statement cost 2.7 ms a call; the new range
alone 0.75 ms). Each statement is a generic plan (`plan_cache_mode = force_generic_plan`: a
custom plan cost about 13 ms to plan against 3 ms to run), with no parallel workers (about
30 ms to start them), no JIT (a generic plan's estimates can pass `jit_above_cost`) and no
sequential scans (`enable_seqscan = off`: every partition is probed by `changes_xid` however
large it grows). The upper bound `xid < pg_snapshot_xmax(pg_current_snapshot())` changes no
answer but closes the range the planner would otherwise estimate as a third of each
partition. The read is bounded: the check asks `feed.check_row_limit` + 1 rows, so it knows
when it is over without reading a backlog whole.

**The two caller's-rights functions** (added during the build). `mindmount_feed_nodes(tenants
text[])` reads the facts of the rows' nodes (the carrier now, whether it is a link), only for
tenants with subscriptions on the instance whose rows the check kept; none is called when no
row is kept. `mindmount_feed_groups(groups text[])` reads, for every (tenant, Caller) group of
the check, its readable carriers and the batched stat of its paths: the statements that
`readable_carrier_ids` and `stat_many` run today, whose texts the server keeps and a test finds
in the migration. One round trip for every group, where one call per statement per group cost
about 3 round trips and a plan each. Both run with the caller's rights, not as definers: for
each tenant they set `mindmount.tenant` transaction-locally with `set_config(..., true)`, as
`scope_to_tenant` does before today's per-tenant statements, read under row-level security,
and put back the tenant setting they found at the end. `search_path` is `public, pg_catalog,
pg_temp`, `EXECUTE` is revoked from `PUBLIC` and granted to `mindmount_app`. Security: the
same rights as today's per-tenant calls, and no new way past row-level security. A group whose
statements fail answers one `failed` row with the error's SQLSTATE, inside its own block, and
the other groups are read as usual (see "One snapshot per instance").

A row is a link row when its `op` is `link` or `unlink`, or its node is still a link
(`is_link`, from `mindmount_feed_nodes`); a deleted node answers nothing, and an `unlink` row
is caught by its `op`.

No backfill (no live installs). `pg_current_xact_id()` returns the top-level transaction id, so
every row of one transaction has the same `xid`, savepoints included. Besides
`mindmount_current_tenant()` (`0001_init.sql:11`), the schema's functions are these three, and
`mindmount_feed_rows` is the only one that skips row-level security; they hold no business
rule, only reads, and the check task is their one caller. The instance keeps the
rows of its own tenants in memory and drops the rest, instead of passing a tenant list of up
to 10,000 ids every 250 ms. The cost of that choice is the rows read per check: the whole
cluster's write rate × 0.25 s, on every instance with a subscription. The 1,000-changes-a-second
gate measures it. It is a function because a statement cannot read across tenants under the
policy, and the app role must not skip row-level security.

**The feed cursor** is a `pg_snapshot` (`xmin:xmax:xip,...` as text), opaque to the mount. A
check runs in one read-only `REPEATABLE READ` transaction, so every statement in it sees one
snapshot, `S2 = pg_current_snapshot()`: the rows the function returns are those committed
between the instance's previous snapshot `S1` and `S2`, and the lines' stat reads the same
state. A transaction still running at `S1` is not visible in `S1`, so its rows are read by the
first check whose snapshot sees it committed, however late it commits. Nothing is skipped and
nothing is read twice. Change ids are never used as a cursor. The cursor is the same value for
every tenant: Postgres transaction ids are cluster-wide.

**One snapshot per instance.** The instance keeps one last finished snapshot. While no
connection has a subscription, the instance forgets its snapshot; the next `hello` or check
takes a fresh one. How failures are handled (changed during the build: the design failed the
whole check on any error, for any tenant):

- **A failure inside one (tenant, Caller) group** (its reads in `mindmount_feed_groups` fail,
  say a lock timeout) is caught for that group alone. The group's connections get no lines,
  their folders leave the hub, and they get `start_over`; the other groups' lines and the
  check's `cursor` go out as usual. After 3 failures of the same group in a row, its
  connections are closed with 1011 instead (the mount backs off, decision 10), so a cause that
  lasts does not repeat start-over, subscribe, catch-up and failure every 250 ms. A group read
  successfully starts its count over.
- **A failure that aborts the whole group call** (the statement timeout: Postgres cannot catch
  a cancelled statement inside the call, so one tenant's slow group would fail the check for
  every tenant on the instance) is contained too (changed during the build). The check opens
  a savepoint with its snapshot, in the same round trip; after such a failure it rolls back to
  it and reads each group again in its own call. The repeatable-read snapshot belongs to the
  transaction, not the savepoint, so a rollback to it keeps the same snapshot. Only the groups that fail
  again fail, as above; the others get their lines and the cursor goes out. A normal check
  pays nothing. With one group there is nothing to read again: it fails. When more than 3
  groups fail again (the database is slow for everyone, not one tenant), or once the retry
  has run 3 s (it stops starting new calls then; about three statement timeouts at the 1 s
  default of `feed.check_statement_timeout_ms`), the check fails as a whole, as below. A call
  already started runs on, so the worst case is the first timeout, 3 s, and one more
  statement timeout. `mindmount_feed_group_failures_total{reason}` counts the groups that
  failed. A tenant that stays slow still costs every tenant a slow check (the batch's
  timeout plus its retry, about 2 s at the default) on each of up to 3 checks before its
  group's connections close with 1011, and again after each reconnect's subscribe; meanwhile
  the mounts fall back to the 1 s rule. That is safe, and it is the price of containment.
- **Errors outside the groups** (opening the check, the row read, the node facts, the
  check's statement timeout there, `feed.check_statement_timeout_ms`, 1 s) fail the whole
  check: no `cursor` is sent, every mount's
  trust lapses to the 1 s rule within 1 s, and the next check retries from the same `S1`.
  Nothing is stale or skipped.
- **After 2 failed checks in a row**, or a row read over `feed.check_row_limit` (50,000 rows,
  about 50 s of 1,000 changes a second), the instance takes a fresh snapshot and sends
  `start_over` to every connection, once per streak of failures (the streak ends with a
  successful check; an over-limit check counts as one). A check that keeps failing (a backlog
  past the statement timeout) would otherwise retry with more rows each time and never send a
  cursor again; restarting at every further failure would start every connection over each
  time its resubscribe failed, a storm that feeds the failure.
- **The mount on `start_over`** drops its trust (every trust cursor becomes the new cursor,
  so answers fall back to the 1 s rule), subscribes every folder again after a random 0–1 s,
  so an instance's mounts do not all come back at once, and lists a folder only when it is
  used.

**Catch-up** reads one tenant under its row-level security, through `changes_tenant_xid`, from
a mount's cursor to the instance's last finished snapshot, limited to the mount's subscribed
folders. It runs once per `subscribe` message, never per folder; subscribes of one connection
with the same cursor that wait for the same check merge into one. It answers `start_over` when
the cursor cannot be parsed, when the cursor is ahead of the check's snapshot, or when it would
read more than 10,000 rows of the tenant, matched or not (a mount away for long; the limit
bounds the work inside the shared check task, and listing again is cheaper). A cursor between
the last finished snapshot and the check's needs no catch-up: the check's own read covers it.
Rows in `changes` are never deleted, so no cursor is too old for the rows themselves.

### Reading across tenants

| Option | What it could leak | How a bug would show |
|---|---|---|
| **`SECURITY DEFINER` function (chosen)**, fixed columns of `changes` only, owned by the table owner | Routing columns (paths, node ids, carriers) of every tenant's recent changes, to a caller that has the app role. That role can already set any tenant (`db.rs` `tenant_scope_sql`), so nothing new to the server; a SQL injection elsewhere in the server could call it. | A routing bug sends a row to another tenant's subscription: that tenant's stat answers for its own path, so a spurious line at worst, never another tenant's data. A wrong `WHERE` in the function shows in the isolation test. |
| A dedicated login role with `BYPASSRLS`, used only by the feed task | Any column of any table the role is granted, through any query that pool runs. | A query bug in the feed task can read across tenants with no fixed column list. Needs a second connection string, a second pool and a PgBouncer user; `RoleIsolation` must learn to allow it. Some managed databases do not let the migration role grant `BYPASSRLS`. |
| A narrower definer function that returns only the ids of tenants with new rows, then reads under row-level security | Tenant ids with recent activity. | It is not narrower in practice: matching needs paths, so every tenant that changed anything gets a per-tenant read whether or not a subscription matches, and with thousands of tenants writing the per-tenant reads come back. The routing columns are the minimum; content, actor and context are already left out. |
| One query per tenant under row-level security (the proxy's first answer) | Nothing new. | No new bug class, but cost grows with tenants: thousands of tenants means thousands of statements per check per instance. |

**Security posture** (owner's question on #59: is this acceptable for a system that wants to
be secure?). The honest answer:

- The app role can already set any tenant (`db.rs` `tenant_scope_sql`). SQL injection under the
  app role can therefore already read every tenant's data. The function adds routing metadata
  of recent changes to what such an attacker sees, nothing beyond that.
- Row-level security here protects against bugs in the application's logic: a query that
  forgets its tenant, or a path check that is wrong. The function does not weaken that: line
  content and the access filter still run under the subscriber's row-level security, and a
  routing bug gives at most a spurious line about the subscriber's own path.
- The definer function reads `changes` only, and returns seven routing columns. The node facts
  and the groups' reads go through `mindmount_feed_nodes` and `mindmount_feed_groups`, which
  run with the caller's rights and set each tenant as today's per-tenant calls do: the same
  rights as those calls, and no new way past row-level security.
- The hardening that would matter is a tenant context that SQL under the app role cannot
  change: a signed or role-bound tenant, or a dedicated feed role that can only execute this
  function. That is a separate topic, not part of this initiative.

Also considered and dropped:

- **`LISTEN/NOTIFY` as a wake-up hint.** It needs a session connection, which PgBouncer in
  transaction mode does not keep (several-server-copies decision 4). A notification sent while
  an instance is disconnected is lost, so it can never be the cursor; the poll stays, and the
  hint would only add a second path to save part of 250 ms.
- **Logical replication or reading the WAL.** It needs `wal_level = logical`, a replication
  slot per consumer and replication rights, which many managed databases restrict. A slot that
  stops being read keeps WAL and fills the disk. It does not pass through PgBouncer, and decoded
  rows skip row-level security entirely. Far more machinery than one indexed range read.

### Cost of a check

The owner accepted the 250 ms heartbeat on condition that it is cheap, and asked that its cost
follow the changes, not the tenants. What runs, per server instance, every 250 ms:

| Step | Round trips |
|---|---|
| Open the read-only `REPEATABLE READ` transaction with its 1 s statement timeout (one simple query), then take `S2` | 2 |
| `mindmount_feed_rows(S1, feed.check_row_limit + 1)` | 1 |
| Node facts (`mindmount_feed_nodes`), only when tenants with subscriptions on the instance have rows | 0 or 1 |
| Every (tenant, Caller) group's readable carriers and batched stat (`mindmount_feed_groups`), one call for all groups | 0 or 1 |
| Close the transaction | 1 |

(Changed during the build: the design counted 3 round trips with no changes and about 2 per
group. The table is the code's.)

- **No changes:** 4 round trips, whatever the number of tenants. The function's read is one
  index range scan of `changes_xid` per hash partition (32), each finding nothing. Measured
  locally (server benchmark, fair runs alone): the read alone 0.87 ms, a whole check 1.45,
  1.43 and 1.43 ms at the median at 1, 1,000 and 10,000 tenants with a subscription (the
  final gate run).
  Statements per second: 16 per instance.
- **Idle tenants cost nothing.** A tenant's subscriptions only decide which returned rows are
  kept; a tenant with no change in the last 250 ms is never queried. Every instance reads
  every change of the cluster since `S1` once, about 200 bytes each, and drops the rows of
  tenants it does not serve.
- **Scaling:** each instance with at least one subscription reads every new row of the cluster
  once per check, so database reads grow with instances × the cluster's write rate, not with
  tenants. An instance with no subscription runs no check.
- **With changes:** plus the rows read, one call for the node facts and one for every group.
  1,000 changes a second over 100 tenants is about 250 rows and 100 groups per check. Measured
  locally: 55.17 ms at the median in the final gate run (6 statements); an earlier run's 52 ms
  split into the group call 43.8 ms, the node facts 8.2 ms and the row read 1.3 ms. The time
  is Postgres's, about 0.44 ms per group, not round trips.
- **A transaction held open** across many checks while 50 unsubscribed tenants write 250 rows
  a check: 2.82 ms at the median in the final gate run (4 statements). The 250 rows of other
  tenants are read and dropped.
- **A burst in one tenant** (`npm ci` extracting packages): 2,100 new files in 300 packages, 600
  folders held, about 2,700 paths in one group's stat. The stat is linear in its paths: the
  chain's files are gathered once and each path is a lookup, and the readable-below array is
  carried by one row. A group of more than 100 chain paths, and a tenant's node facts above 100
  nodes, run with custom plans (dynamic SQL of the same texts, planned for the values): with
  statistics taken before the tenant grew, among thousands of tiny tenants, the generic plans
  read all of the tenant's rows and compared each with every path, and every check timed out
  (the chain read about 960 ms, the node facts about 710 ms). Gated twice: with fresh statistics, and
  with stale ones and no warm-up, as production meets a burst. Measured locally: 76.40 ms
  (fresh) and 77.12 ms (stale) at the median, each gated at 100 ms. Before, each
  path was compared with every chain row and the array was copied into every row: 789 ms at the
  median, and about 1 s for the group call, past the 1 s statement timeout on a loaded box.
- **Fan-out:** 1,000 real connections of one tenant, 18.24 ms at the median (max 42.19 ms) per
  check in the final gate run, the cursor queued on every connection.
- **Per tenant and Caller, not per mount.** The hub groups connections by tenant, and lines by Caller
  (principal, groups, scopes and token paths): ten mounts of one agent cost one stat.
- **The timer** starts the next check 250 ms after the last one started, or at once when a
  check took longer; checks never overlap. `age_ms` (decision 8) carries any delay to the
  mounts.
- **Per socket.** A `cursor` frame is about 70 bytes of JSON (`{"type":"cursor","cursor":
  "812345:812350:812347","age_ms":3}`; the snapshot grows by about 8 bytes per transaction in
  progress) plus 2 bytes of websocket header: about 300 bytes a second per mount, 3 MB a second
  at an instance's 10,000-connection cap. `lines` frames are serialized once per Caller group
  and list of lines, and the same bytes are queued on every connection that gets them (axum's
  `Message::Text` holds shared `Bytes`); the cursor is serialized per connection when it is
  written, so its age includes the queue wait (about 70 bytes each).
- **Budget, gated in the server benchmark** (`cargo test --release -p mindmount-server --test
  bench`, a new case, local Postgres): a check with no changes takes at most 2 ms at the median,
  at 1, 1,000 and 10,000 tenants with a subscription. Owner decision on PR #60, 2026-11-17: at
  1,000 changes a second spread over 100 groups, at most 75 ms at the median; while one
  transaction is held open across many checks, at most 2 ms at the median with no writes and
  at most 3 ms while other tenants write. The tenants' subscriptions are registered in the hub in-process, with
  no sockets: the check's cost does not depend on sockets, and 10,000 websockets do not fit a
  test box. A separate case measures 1,000 real connections of one tenant (the cursor fan-out). **Reported** in the mount benchmark (cloud-like): checks per second,
  feed statements per second, rows read per check and milliseconds per check (median and p99),
  per step.

**Against the per-tenant loop** (one invoker's-rights PL/pgSQL function that sets each tenant
and reads its rows, considered before the owner's scale concern). Estimates from the design, no
changes. The build measured the single read only (the per-tenant loop was not built): the read
alone 0.87 ms, a whole check 1.43–1.45 ms at the median whatever the tenant count:

| Tenants with a subscription, per instance | Per-tenant loop, local | Per-tenant loop, cloud-like | Single read (read alone), local | Single read (read alone), cloud-like |
|---|---|---|---|---|
| 100 | about 5 ms | about 8 ms | under 1 ms | about 3 ms |
| 1,000 | about 50 ms | about 53 ms | under 1 ms | about 3 ms |
| 10,000 | about 500 ms | about 503 ms | under 1 ms | about 3 ms |

The loop costs about 50 µs per tenant (one `set_config`, one index probe, the PL/pgSQL step), so
it stops fitting the 250 ms interval at about 5,000 tenants per instance, and at half the
interval (room for changes) at about 2,500. Beyond that, checks run back to back, `age_ms`
grows, and trust lapses to the 1 s rule. Its security cost is none: every read stays under
row-level security. The single read costs one round trip and 32 empty partition probes whatever
the tenant count; its security cost is the definer function (see "Reading across tenants").

**Ceiling and scale-up path.** With the single read, a check with no changes does not depend on
tenants. The design's first step is built (changed during the build): every group's carriers
and stat run in one caller's-rights call that sets each tenant in turn
(`mindmount_feed_groups`), one round trip for all groups. A check with changes then costs
Postgres's time per (tenant, Caller) group with a matching row, about 0.44 ms each measured
locally, so about 500 such groups per check fill the 250 ms interval. The path beyond, in
order: (1) more instances, since an instance's check cost is the cluster's change rate plus its
own tenants' groups; (2) send each tenant's mounts to a subset of instances, so an instance
serves fewer groups.

### 2. The wire

**`GET /v1/feed`**, a websocket upgrade (RFC 6455), with the bearer token and the `Identity`
extractor every route uses (`app.rs:58`; routes in `api/mod.rs:49`). Any scope that can read can open a feed. The
route answers `503 unavailable` when the instance is draining or at `feed.max_connections`;
the mount then stays on the 1 s rule and tries again with backoff. A token that cannot read
gets `403` before the upgrade. The server answers the mount's pings (RFC 6455 Ping and Pong).

Messages are JSON text frames with a `type` field. The types live in `mindmount-proto`
(module `feed`).

| From | `type` | Fields | Meaning |
|---|---|---|---|
| server | `hello` | `cursor`, `max_folders`, `idle_secs` | Sent first. The cursor is the instance's last finished snapshot, or a fresh `pg_current_snapshot()` when it has none (decision 12). |
| mount | `subscribe` | `folders: [path]`, `cursor` | Subscribe these folders, catching up from `cursor`. |
| mount | `unsubscribe` | `folders: [path]` | The mount dropped them (idle, or least recently used). |
| server | `confirmed` | `folders: [path]`, `refused: [{path, reason}]` | Sent after the catch-up lines. `reason`: `link`, `outside_paths`, `not_visible` (missing or unreadable: one answer), `limit` (decision 6: never one that tells existence). |
| server | `lines` | `lines: [line]` | One check's lines for this mount, in row order. |
| server | `cursor` | `cursor`, `age_ms` | Sent to every connection after every check that did not fail as a whole, after its lines. The heartbeat. `age_ms`: from taking the snapshot to sending (decision 8). |
| server | `start_over` | `cursor` | The instance's last finished snapshot, or a fresh one (decision 12). The mount drops all trust and every subscription, and subscribes again from this cursor after a random 0–1 s, listing a folder only when it is used (decision 12; "One snapshot per instance"). |
| server | `going_away` | `reason`: `age`, `drain`, `token`, `slow` | The connection ends now; reconnect (decision 7). |

Line kinds:

| `kind` | Fields | The mount does |
|---|---|---|
| `entry` | `path`, `meta` | `meta` (with its node id and version) is the `EntryMeta` `GET /v1/stat` returns for this token. Replace the record, or drop it (decision 5); update the folder's listing. |
| `gone` | `path` | Stat would answer not found. Keep an absence (or drop the record, decision 5); remove the name from the listing; drop everything cached below the path. |
| `relist` | `folder` | More than 100 lines for this folder in one check (decision 13), an access change at or below it (decision 6), or a row at the folder's own path (decision 14). The folder's listing and records stay on the 1 s rule until the mount lists the folder again at its next use; that listing replaces them (decision 13). |
| `ended` | `folder`, `reason` | The subscription ended (`link`, `access_changed`). Drop everything cached at and below the folder. After `link`, do not subscribe it again until its use starts afresh; after `access_changed`, subscribe again at the next use. |

Close codes: 1000 when the mount unmounts; 1001 (going away) after `going_away` at a drain or
at the age limit; 1008 (policy) after `going_away {token}` at the token's `exp`; 1013 (try
again later) after `going_away {slow}` when the connection's send queue is full. A protocol
error from the mount closes with 1002. 1011 (RFC 6455 internal error, added during the build)
when a database error stops the instance answering (it cannot read a subscribe's cursor), and
when the connection's (tenant, Caller) group failed three checks in a row; no `going_away`
comes before it. The mount reconnects after 1011 or 1008 with its backoff doubling and a
random 0–1 s (decision 10). A message over the size limit or not valid UTF-8 ends the socket
with no close frame (see "Error handling").

### 3. The server

**Hub.** One per instance, in memory: tenant → folder path → connections, and per connection
its tenant, Caller and folders. A folder costs its path plus map overhead: a deep
`node_modules` path runs past 100 bytes, so a mount at the 2,000-folder limit costs a few
hundred KB. Nothing is stored in Postgres; no sticky routing.

The check task owns the hub alone (decided during the build). A
connection's task never touches it: it sends commands (register, subscribe, unsubscribe,
drop, start over) to the check task's inbox, which is drained in order at the start of each
check. Nothing waits on the hub while a check talks to the database. The check task sends each
connection its frames through that connection's bounded queue (1,000 messages, plus one place
kept for the end the task decides). `hello`'s cursor comes from a cell that holds the last
finished snapshot, readable without the hub. A connection may put about `max_folders` folders
in the inbox per check interval; past that it stops reading its socket until the next
interval, so a mount that sends too fast is slowed, not refused.

**Subscribe.** Inside the check, under the tenant's row-level security, the instance reads
the caller's stat of each folder (with the stat route's own code) and the nodes on the way
to it. The refusals, in this order: `outside_paths` (outside the token's paths),
`not_visible` (the stat does not show it: a folder the token cannot read, one that does not
exist, and one under a link whose carrier or target the caller cannot see get this same
answer, decision 6), `link` (it crosses a link the caller can follow), and `limit` (past
`max_folders`). The accepted folders join the hub, and the catch-up runs inside the check task
(decision 5): register, read from the mount's cursor to the last finished check's snapshot,
send those lines, then `confirmed`. The catch-up runs once per `subscribe` message, never per
folder; subscribes of one connection with the same cursor that arrive before the same check
merge into one (changed during the build: the design said one catch-up per tenant).

**Check task.** One task per instance, every `feed.check_interval_ms`, only while some
connection has a subscription or a subscribe waits. It owns the hub (see "Hub"). Each check
first drains the inbox and answers the `start_over`s asked for, then, on one pooled
connection, in sequence:

1. Open the check's read-only `REPEATABLE READ` transaction with a 1 s statement timeout;
   `S2 = pg_current_snapshot()`, once per check, shared by every tenant.
2. The waiting subscribes: one call of `mindmount_feed_groups` for every (tenant, Caller)
   with a subscribe, with all the folders its subscribes name. It reads the Caller's readable
   carriers (which links on the way it can see) and the stat of the folders (which it can
   see). Ten connections of one Caller subscribing in one check cost one read. Then each
   subscribe: sort its folders (see "Subscribe"), catch it up from its cursor to `S1` under
   its tenant's row-level security, and register the folders it confirms.
   A Caller whose reads fail is a failed group (`start_over`, then 1011 after three).
3. One call of `mindmount_feed_rows(S1, feed.check_row_limit + 1)`. Over the limit, nothing
   else is done and every connection starts over (see "One snapshot per instance"). The rows
   come back with their tenant; rows of tenants with no subscription on this instance are
   dropped; one call of `mindmount_feed_nodes` reads the kept rows' node facts.
4. Endings first. A row about a link node ends every confirmed subscription at or below its
   path and its old path (`ended {link}`, decision 4), and an `acl` row, or a `policy` row
   whose `old_acl_node_id` differs from its `acl_node_id`, every one at or below its path
   (`ended {access_changed}`), for every connection of the tenant (decision 6). The access
   row also sends `relist` to the subscriptions of its parent and of every folder above. Any
   other `policy` row ends nothing and sends the same `relist`s, to callers that can read its
   carrier only (step 6).
5. Match each remaining row (decision 2): the row's `path` and `old_path` each go to a
   subscription of their parent folder; a path that is itself a subscribed folder gives that
   folder `relist` (decision 14). A row that can make a child appear or vanish (`create`,
   `delete`, `move`, `restore`, `link`, `unlink`) also gives, to each subscribed ancestor
   above the parent, the path of its child on the way down, once per (folder, child).
6. One call of `mindmount_feed_groups` for every (tenant, Caller) group with matches: its
   readable carriers, read fresh in every check, and the batched stat of its paths. Filter
   by carriers and token paths (decision 6): an ancestor's child path passes only when its
   row passes. Then build `entry` or `gone` lines from the stat for the paths that passed. A
   `relist` goes only to a Caller whose stat shows the folder; a connection of a Caller
   whose stat no longer shows a folder it holds gets `ended {access_changed}` for it
   instead. A connection whose folder ended is unsubscribed from it and gets no other line
   for it in this check, and a folder this check confirmed and ended is left out of its
   `confirmed`.
7. Collapse more than 100 lines (counted after step 6, catch-up lines included) for one
   folder into `relist`. Roll the read-only transaction back.

**Delivery.** For each connection the check task queues, in order: its `lines` (catch-up
lines first), its `confirmed`, a `start_over` when it has one, then the check's `cursor`
(`S2`). `S2` becomes the instance's last finished snapshot. A `lines` frame is serialized once
per Caller group and list of lines, and the same bytes are queued on every connection that
gets them; the cursor per connection when it is written, so its age includes the queue wait.
A queue with no room left gets the end the task keeps a place for: the connection sends
`going_away {slow}` and closes with 1013, and its folders leave the hub.

A check that fails as a whole is retried from the same `S1` and sends no `cursor`; a failure
inside one group starts that group's connections over; repeated failures start every
connection over once, or close a group's connections with 1011. "One snapshot per instance"
gives the rules.

**Connection lifetime.** Each connection gets a random age between
`feed.connection_age_min_secs` and `feed.connection_age_max_secs` (10–15 minutes;
`MAX_CONNECTION_AGE` as in gRPC), then `going_away {age}` and 1001. A draining instance sends
`going_away {drain}` and 1001 to every feed at the start of the drain. At the token's `exp` the
instance sends `going_away {token}` and closes with 1008. Each connection has a bounded send
queue (1,000 messages); a full queue ends it with `going_away {slow}` and 1013 and drops its
subscriptions. A group that failed three checks in a row, or a database error while the
connection reads a subscribe's cursor, closes it with 1011. The closing frames get at most
5 s to reach the mount.

**Settings** (server config, `mindmount.toml` section `[feed]`, environment variables
`MINDMOUNT_FEED__<KEY>` as the other settings):

| Setting | Default | Meaning |
|---|---|---|
| `feed.max_connections` | 10,000 | Feeds one instance serves; one more is answered `503`. 0 refuses every feed. |
| `feed.max_folders` | 2,000 | Folders one feed may subscribe; one more is refused with `limit`. A message naming more than twice this ends the connection (1002); the mount splits its messages at this value. A cursor over 8 KiB is answered `start_over`. |
| `feed.check_interval_ms` | 250 | From the start of one check to the start of the next (at least 1). |
| `feed.idle_secs` | 20 | Sent in `hello`: how long the mount keeps an unused folder subscribed. |
| `feed.connection_age_min_secs`, `feed.connection_age_max_secs` | 600, 900 | Each feed lives a random time between the two (min at most max). |
| `feed.check_row_limit` | 50,000 | The most rows one check reads; more starts every feed over from a fresh snapshot (at least 1). Added during the build. |
| `feed.check_statement_timeout_ms` | 1,000 | How long one statement of a check may run (at least 1). Added during the build. |

**Metrics** (the existing telemetry): `mindmount_feed_connections` and `mindmount_feed_folders`
(gauges), `mindmount_feed_lines_total{kind}` (`entry`, `gone`, `relist`, `ended`; the report's
`relist` count, decision 13), `mindmount_feed_frames_total`, `mindmount_feed_start_overs_total`,
`mindmount_feed_check_seconds` (histogram, per check, labelled `outcome`: `ok`, or `failed` for a
check that ended in an error, so the times and the rate count every check),
`mindmount_feed_check_failures_total{reason}` (failed checks: `timeout` when a statement ran
past the check's statement timeout, `error` otherwise), `mindmount_feed_group_failures_total{reason}`
(groups whose reads failed in a check that went on, by the same reasons), `mindmount_feed_rows_read_total` (the
checks' and the catch-ups' rows), `mindmount_feed_statements_total` (statements sent to
Postgres: the checks', the catch-ups' and the feeds' opening snapshots) and
`mindmount_feed_catch_ups_total` (catch-up reads).

### 4. The client

`mindmount-client` gets a feed connection: a websocket client (`tokio-tungstenite`, the library
under axum's `ws`) over the same TLS roots and the same token source as the reqwest client. The
plan checks that the roots match reqwest 0.13's and that the CLI dependency check still passes.

### 5. The mount

**Feed task.** One tokio task per mount, started with the core. It connects, sends the current
set with its cursor, applies messages, and reconnects (decision 7, default 10). It owns the
feed state: connected or not, the last cursor and when it arrived, and per folder: requested,
confirmed with its trust cursor, refused (until its use starts afresh), not visible (refused
`not_visible`: subscribed again at a use at least 1 s after the refusal,
`NOT_VISIBLE_RETRY`, so a folder this mount just created, whose subscribe reached the server
before its create committed, does not stay untrusted; and a folder the token cannot see is
asked about at most once a second), or none.

**Subscribing** (note decision 2). A lookup, `stat`, open, read or write subscribes the path's
parent folder; a listing subscribes the folder itself; a path walk subscribes every folder on
it; the subtree prefetch subscribes every folder it fetched. At a folder's first use the mount
records the cursor it holds then, the folder's trust cursor. Subscribes are sent at most once
per check interval, batched, each batch with the oldest trust cursor in it (decision 5). A subscription ends 20 s (`idle_secs`) after the folder's last
use; past `max_folders` the least recently used folder is dropped first. Either way the mount
sends `unsubscribe` and its records there return to the 1 s rule.

**One trust check** replaces the three 1 s checks (`meta.rs:269-273`, `RecentListings`,
`prefetch.rs:120-122`). An answer is valid when:

- its request was sent less than `metadata_freshness` (1 s) ago, as today; or
- it is not a link's entry (decision 4), the request was sent after the mount received the
  folder's trust cursor (decision 5), no line covering the path arrived while the request was
  in flight, and the folder is confirmed on a connection whose last `cursor` message's
  snapshot is less than `metadata_freshness` old (arrival − `age_ms` − the longest network
  time, decision 8). That
  connection is the current one, or, during a reconnect, the previous one (decision 7).

One window bounds both ages: the mount's `metadata_freshness` (default 1 s). The feed never
trusts an answer longer than that setting (changed during the build: the design fixed the
second age at 1 s). The setting must be above 0; a value below about the check interval plus a
check's age lets trust lapse between cursors, which is the user's choice.

While a folder is subscribed, its records are not pruned at 120 s. The own-change rules
(`meta.rs:12-17`) are unchanged: an answer sent before this mount's own change is still
dropped.

**Applying a line.** A line that matches what the mount holds (same node, version, kind and
size) is ignored; this covers the mount's own changes with no mount id. An older `entry` for
the same node is ignored, and a line about another node, or a `gone` where the mount holds
an entry, drops the record (decision 5, "A line never replaces newer state"). A line for a
path this mount changed, or under a folder it changed, in the last 120 s where it holds no
record is not applied: it only drops (any absence or listing entry, and the kernel's entry),
so the next use asks the server (found during the build: a line built before an own delete
would bring the file back). Write responses carry no change position, so ordering a line
against an own write by position is not possible today; a possible follow-up. Otherwise the
mount applies it as the line-kind table says, to `MetaCache`, the folder's listing and the subtree
snapshot. A file's content is not touched: the content cache is keyed by (node, version) for a file
up to 8 MiB, so the next open fetches the new version, and by chunk id and range for a larger
file, so the next read fetches only the ranges whose chunks changed. The group commit queue's view still wins over any
record, as it does over server answers today.

**Listings.** A listing of a confirmed folder is kept with its entries while the folder is
subscribed and updated by lines; `readdir` answers from it with no request. A listing sent
before an entry was put in the folder that it does not name is not kept, whether this mount
put it there or an applied line did at a depth the listing does not name; the line of an own
change matches the record it left and adds nothing (found during the build: `rm -rf`
right after `cp -r` missed the last folders copied). After a `relist`
the next use of the folder lists it again (decision 13), and that listing replaces the folder's
listing and every record in it.

**Kernel** (note decision 6). The kernel timeouts stay at 1 s. For a line that changes what the
mount holds, the feed task calls `inval_entry(parent inode, name)` and `inval_inode(inode)`
when the mount has those inodes. A name that still leads to the same folder is not dropped, only the
folder's attributes: Linux tells every program standing in a folder whose name was dropped that it
was deleted, and `git` then fails with "unable to get current working directory". That covers the
mount's own folder once its first file is saved, or its last one deleted while the mount keeps it. A
folder deleted elsewhere is dropped, and so is a name whose last lookup answered "not found", so one
made again shows at once. `KernelNotifier` gains `inval_entry` (`notify.rs`). The feed
task never holds a mount lock or waits for a FUSE request while it calls the kernel: the
kernel takes the folder's lock for `inval_entry`, and a FUSE request in that folder may be
waiting on the mount.

**Losing the feed.** Nothing to clean up: trust ends 1 s after the last cursor, and every
record falls back to the 1 s rule. On reconnect the mount sends its set and its cursor; on
`start_over` it drops all trust, subscribes again after a random 0–1 s, and lists a folder
only when it is used. The mount pings the server every 5 s; any frame that arrives counts as
heard, and after 10 s with nothing heard (or a frame or ping it cannot send within 10 s) the
connection is given up (decision 7). The reconnect delays are decision 10's: none after
`going_away {age}`; a random 0–1 s with the backoff starting over after a drain or a lost
connection (1013, a protocol error, a socket error); after a silent end, a 1011 close or a
1008 close, the current backoff plus a random 0–1 s, the backoff doubled for next time and not
reset; and after a failed attempt (`503`, `401`, unreachable, an end before `hello`), backoff
from 1 s doubling to 30 s.

The kernel caches a "not found" the feed keeps valid only for the trust it has left (one
`metadata_freshness` after the last cursor's snapshot), at most `negative_ttl`: if the feed
stops without a word, no negative entry outlives the trust (changed during the build).

**No mount setting** turns the feed off. A server that refuses feeds (`feed.max_connections =
0`) gives today's behaviour on the same code path.

**Status file** (`/.mindmount/status`), five lines: `feed: connected|reconnecting|refused`
(`refused`: the server answered the last attempt `503`), `feed folders: N` (folders
subscribed), `feed cursor age: N ms` (since the last cursor's snapshot; `none` before the
first), `answers trusted by feed: N` (answers used past the freshness window because the feed
kept them) and `repeat requests in subscribed folders: N` (`stat`s and listings for a path
whose answer the mount held, in a confirmed folder: the repeats the feed did not save; the 1%
goal). The benchmark reads them.

### 6. Benchmark harness

The mount benchmark (`docker/mount-bench/`) reports, per step, the new status counters
(answers trusted through the feed, repeat requests in subscribed folders, folders subscribed)
and the server's feed metrics (frames per second, rows read and query time per check),
next to the existing wall time and requests per route. The requests per route also measure
the cost of decision 5's dropped records (expected: none for ordinary saves). `npm ci`, `npm install`, `git status`
and `git checkout`, local and cloud-like, against the latest run.

### 7. Docs

- Glossary: change feed, folder subscription, feed cursor.
- Mount spec (`2026-10-24-mindmount-mount-design.md`): the non-goal "Push notifications of
  remote changes" goes; "Configuration (defaults)", "Metadata" and "Freshness across mounts"
  describe trust through the feed; "Status folder" lists the feed lines; the future-work line
  "Change notifications (long-poll on `changes.id`)" goes. README "Mount" section to match.
- Server spec (`2026-10-23-mindmount-server-design.md`): `GET /v1/feed`, the `changes.xid`
  column, the hub, the settings and the metrics.

## After large-file writes

Large-file writes merged as 6e3d68e (#58), and this branch is rebased on it. What that means
here:

- **Migration number:** `0009_content_hash.sql` exists; this work adds `0010_change_feed.sql`.
  0009 renamed `changes.content_sha256` to `content_hash`; the feed's check query does not
  read that column.
- **`EntryMeta`** now carries `content_hash` (the Dropbox content hash), not `content_sha256`.
  `entry` lines carry `EntryMeta` as it is, so they carry `content_hash`; nothing in this
  design reads the field.
- **Content after a line:** an `entry` line with a new version makes the next open fetch that
  version. The partial buffer is unaffected: a write state is keyed to its base version, and
  a save onto a replaced base is refused as today.
- The code references in this spec are checked against 6e3d68e.

## Accepted limitations

- **Folders under links** keep the 1 s rule (decision 4). Inside a mount this is rare: links
  show as symlinks (`attr.rs:51`), and the kernel looks up the target path, which is physical
  and subscribable. Only a mount whose `--root` itself crosses a link stays on the 1 s rule
  (owner, #59: accepted; mapping the root's physical path is a follow-up).
- **Every instance reads every change of the cluster** once (decision 3): the index range scan
  covers all tenants' rows since the last check, and the instance keeps only its own tenants'
  rows. At 10,000 changes a second, about 2,500 rows (about 500 KB) per check per instance.
- **A slow reconnect** (over 1 s) puts the mount's answers on the 1 s rule until the catch-up
  arrives: a few extra `stat`s, no stale answers (decision 7).
- **A burst of reconnects** when an instance with many mounts goes away: each mount sends one
  subscribe with up to 2,000 folders, and each reconnecting mount's subscribe gets one
  catch-up read on the new instance (subscribes of one connection with the same cursor
  merge), never one per tenant or per folder. The subscribes' visibility reads are one call
  per check, one group per (tenant, Caller), whatever the number of connections. The random 0–1 s delay spreads them. The drain test reports the time to reconnect.
- **The kernel cache stays at 1 s** (note decision 6): after 1 s the kernel asks the mount
  (microseconds), not the server.
- A connection learns when an access change or a link change happens at or above a folder it can see, and when an access rule changes on something below a folder it can see, even when it cannot read the changed rule. It learns the time of the change, and in the second case that something it cannot see exists below that folder; never its name or path, and never any content.
- An access edit at a high path ends every subscription below it in the tenant. Those mounts drop their trust there and list again only on use, never eagerly, so the cost is spread over later use.
- **A found entry can live about 2 s where the feed stopped**, as on main: the kernel keeps
  an entry for a whole `attr_ttl` whatever the age of the mount's record, so a change made
  elsewhere can take up to about 2 s to show (1 s of record, 1 s of kernel entry). A "not
  found" is bounded by the trust left (see "Losing the feed").
## Error handling

- A failed or refused `GET /v1/feed` (`503`): the mount stays on the 1 s rule and retries with
  backoff (1 s doubling to 30 s).
- A malformed server message: the mount closes the feed (1002), logs it, and reconnects.
- A connection silent for 10 s (nothing heard, pings every 5 s), or a frame or ping that
  cannot be sent within 10 s: the mount gives it up and reconnects after its current backoff
  plus a random 0–1 s, without resetting the backoff (decisions 7 and 10).
- A token past its `exp`: the feed route answers `401`; an open connection gets
  `going_away {token}` and 1008, and the mount backs off as after a failed attempt.
- A message from the mount the server cannot take: one it can read but that is not a feed
  message closes with 1002. A message over the size limit, or a frame that is not valid
  UTF-8, fails the socket itself: the connection ends with no close frame, since none can be
  sent on a broken socket, and the mount reconnects as after a lost connection.
- A group's reads fail inside a check: that group's connections get `start_over`; the other
  groups' lines and the cursor go out. After 3 failures of the group in a row, its connections
  close with 1011, and the mount reconnects with its backoff doubling.
- A check fails as a whole (opening it, the row read, the node facts, the statement timeout
  outside the group call, or the group call's retry past its bounds): retried from the same snapshot in the next check; every mount's trust lapses
  after 1 s without a cursor. After 2 failed checks in a row, or a row read over
  `feed.check_row_limit`, the instance takes a fresh snapshot and every connection gets
  `start_over`, once per streak of failures.
- A database error while the instance reads a subscribe's cursor: 1011.
- The catch-up limit, an unreadable cursor or a cursor ahead of the check's snapshot:
  `start_over`. The mount resubscribes after a random 0–1 s and lists only on use.
- A subscribe of a path that does not exist yet (a lookup's "not found"): accepted; the folder
  is matched by path, and a create in it sends lines like any other.

## Testing

Each test maps to a hard gate or to a decision.

- **Server `it`, module `feed`** (two server instances on one database, as today):
  - lines for a write, create, delete and move in a subscribed folder; for a subscribed
    ancestor, an `entry` for its implicit child at a deep create, a `gone` at the last delete
    under it, and no line for a deep content write; `relist` above 100 lines;
  - out-of-order commit: T1 inserts and stays open, T2 inserts and commits, a check sends T2's
    line, T1 commits, the next check sends T1's line; the same with the mount reconnecting to
    the other instance between the two commits;
  - catch-up: a change committed between the cursor and `confirmed` arrives before
    `confirmed`; `start_over` (with a fresh cursor) above 10,000 rows read and for an
    unparsable cursor;
  - access: no line (not even `gone`) for a path the token cannot read, before and after a
    move into or out of a readable folder; token paths; a grant and a revoke each end the
    subscriptions at or below the carrier with `access_changed`, and after a grant the mount
    sees the files within 1 s; the same when an anchor that carried an ACL is removed (a
    `policy` row); a grant under a subscribed folder sends `relist` to it and to the
    subscribed folders above; a move within one carrier ends nothing; a subscribe of an
    unreadable folder and of a missing one get the same answer (`not_visible`); who gets
    `ended`, as a table (`feed::endings`: grant, revoke, in-place edit, link created, link
    removed × the caller can see the folder before only, after only, both, neither × staying
    or reconnecting to a fresh instance); `relist` counts only lines
    that passed the filter; `acl`, `policy` and `purge` rows give no content lines;
  - links: a folder under a link is refused with `link`, or `not_visible` when the token
    cannot see the link;
  - a failed check sends no `cursor` to any mount, keeps the pending subscribes and is
    retried from the old snapshot; repeated failures start every connection over once per
    streak; a read over `feed.check_row_limit` starts every connection over from a fresh
    snapshot; a group whose reads fail gets no lines while the others get theirs, and after
    three checks in a row its connections close with 1011; after a failed group the pooled
    connection has no tenant set;
  - an anchor created or removed under a subscribed folder (a `policy` row) relists it; a
    folder under a link the token cannot see is refused `not_visible`; a cursor ahead of the
    check's snapshot is `start_over`;
  - limits: `max_folders`, `max_connections` (`503`), a full send queue (1013), the token's
    `exp` (1008), the age limit and a drain (`going_away` with its reason, 1001).
- **Mount core tests** (`crates/mindmount-mount/tests/it/`, module `feed`) with a fake feed: the
  trust check (sent after the trust cursor; a line racing a request, a listing page or a
  folder above; a cursor whose snapshot is older than 1 s by `age_ms`; trust not renewed by a
  new connection before the folder is confirmed again; a link's entry never trusted);
  each line kind against `MetaCache`, listings and the subtree snapshot; own changes ignored;
  a stale `entry` (lower version) ignored; an own save v6 acknowledged, then a v5 line: the
  record stays v6 and the next save is accepted; the editor sequence (B saves N2, the check
  stats N2, B saves N3, A's stat answers N3, the N2 line arrives: A holds no record, and the
  next stat gives N3); a line for another node (a delete and re-create
  elsewhere, or on this mount) drops the record and never rolls it back;
  a `gone` for an implicit child drops its record; reconnect: confirmed folders resubscribe
  from the last cursor, requested ones from their own trust cursor; `start_over` resets every
  trust cursor;
  idle end and LRU drop; `start_over` (no listing by itself, a resubscribe within a second);
  a line for a path this mount changed within 120 s and holds no record of only drops; a
  silent connection reconnects after 10 s plus its backoff; the reconnect delays (a 1011 or
  1008 close and a silent end double the backoff, with the random 0–1 s, and do not reset it);
  a feed-trusted absence goes to the kernel only for the trust left; kernel calls recorded by
  `RecordingNotifier`.
- **e2e** (`docker/mount-e2e/tests/test_two_mounts.py`): mount B changes, mount A sees within
  1 s in a polling loop, after a folder quiet for 60 s, and in a read-then-write script, with
  refused saves counted against today; drain (SIGTERM and restart of the server) and kill
  (SIGKILL, and a toxiproxy cut with no close): no answer older than 1 s, and every change
  arrives after the reconnect.
- **Query plans** (`tests/query_plans.rs`): the function's query (kept as a Rust constant
  that the test also finds in the migration text) uses `changes_xid` in every partition, and
  the catch-up uses `changes_tenant_xid` as the app role under row-level security; both as a
  custom and as a generic plan (the file's existing rule), with no `Seq Scan`.
- **Tenant isolation through the function** (server `it`, proxy's condition): rows in tenants
  A and B come back each with its own tenant; after a check that set tenants, a plain query on
  the same connection sees no tenant (`set_config(..., true)` only); the app role still cannot
  read `changes` across tenants without the function; `PUBLIC` cannot execute it.
- **Server benchmark** (`tests/bench.rs`, a new ignored case): the cost gate of "Cost of a
  check": no changes at 1, 1,000 and 10,000 tenants with a subscription; 1,000 changes a second
  over 100 tenants; no changes while a transaction stays open across many checks and other
  tenants write; 1,000 connections of one tenant. The existing write benchmark reports the cost
  of the extra index.

## Out of scope

- Longer kernel timeouts in subscribed folders: a follow-up only if FUSE round trips show up
  in the benchmark.
- Instances closing connections early to rebalance faster than the connection age.
- Silent refused saves (`close()` returns 0; only `/.mindmount/errors` records them): its own
  topic.
- Trust that grows with a folder's age, or with this mount's use.
- Feeds through links (decision 4).
- Pruning `changes`.

## Left to the plan

- The task order: migration and check query first (with the out-of-order test), then the hub
  and the route, then the client, then the mount's trust check, then the benchmark run.
- The websocket client's TLS set-up, and the CLI dependency check with it.
- Where the in-flight-request marks live in the mount (decision 5's second guard).
- The trust rule's conditions (age, confirmed on this connection, sent after the trust
  cursor, no racing line, snapshot age, not a link) live in one function with one doc comment
  giving each condition and its reason, and each condition gets its own core test case (proxy
  pre-review). The same for the line rule of decision 5: one function, an ordered list, and
  the reason for "drop, don't replace" (versions order one node only; a delete and
  re-create is a new node).
- How the subtree snapshot takes lines (update in place, or drop the folder from it).
