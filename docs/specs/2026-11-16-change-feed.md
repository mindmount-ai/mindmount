# Change feed: design

**Status:** designed on 2026-11-16 by the tech lead with the owner proxy, from the scope the
owner agreed on 2026-11-15/16 (initiative note `docs/product/initiatives/15-change-feed.md`,
decisions 1–6 and the defaults stated there). Owner decisions on the issue (#59,
2026-11-16): subscriptions by path (decision 1), trust from the cursor of a folder's first use
(decision 5), and the hard-to-reverse items approved (the `changes.xid` column and index, and
the `/v1/feed` wire format). Owner approval of the design (#59, 2026-11-16): the cross-tenant
read through the definer function (decision 3, "a good compromise to allow scale"), the drop
rule (decision 5), and a mount whose `--root` crosses a link staying on the 1 s rule
(decision 4; the fix is a follow-up). Rebased on main at 6e3d68e (large-file writes, #58; see "After
large-file writes").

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
  subscription; at 1,000 changes a second spread over 100 tenants, at most 20 ms; with no
  changes, at most 2 ms while one transaction stays open across many checks.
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
   `mindmount_feed_rows(since pg_snapshot)`, reads `changes` across tenants
   through an index on `xid` (a partitioned index: one per hash partition) and returns only what routing needs: tenant, `xid`, `op`,
   `path`, `old_path`, node id, the two carriers and whether the node is a link. It returns no
   content, no actor and no context. Everything a mount sees, the line's content and its access
   filter, is still built under the tenant's row-level security, and only for tenants with a
   matching row. A misrouted row cannot show another tenant's data: the line's stat runs in the
   subscriber's own tenant and answers about the subscriber's own path. The function is owned by
   the role that owns the tables (the migration role), as the table owner skips row-level
   security that is not forced; no new role and no second connection string. `RoleIsolation`
   keeps refusing an app role that skips row-level security. See "Needs your call" in the
   decisions comment, and "Reading across tenants" below for the alternatives.
4. **Folders at or below a link are not subscribable** (proxy, question 3). `changes` holds
   physical paths, and the mount asks by the path it sees, so a subscription through a link
   would never match. The server, not the mount, decides: it resolves every subscribed path and
   refuses one that crosses a link (`refused`, reason `link`). Such folders keep the 1 s rule.
   A link can reach a path at or above a subscription in more ways than a `link` row: moves
   and restores carry links (`store/moves.rs:34-47`). So any row about a link node (`link` and
   `unlink` rows, and any row whose node is a link, which the check reads from its join with
   `nodes`) ends the subscriptions at or below its path and its old path (`ended`, reason
   `link`), whatever other rows the same change wrote (spec review). A link's own entry also
   depends on its target: it shows only when the caller can see the target
   (`store/stat.rs:157-178`), and a change of the target writes no row at the link's path. So
   the mount never trusts a link's entry beyond 1 s.
5. **The trust point is the cursor the subscription catches up from** (proxy, question 4;
   owner decision on #59, 2026-11-16; refines the note's decision 2, "fetched after the server confirmed the folder's
   subscription"). The mount records, at a folder's first use since its subscription began,
   the cursor it held then (its trust cursor). A `subscribe` message carries the oldest trust
   cursor of the folders in it; one catch-up from there is still exact for all of them. The instance registers the folders
   and sends lines for every row committed after that cursor in those folders, then confirms.
   An answer in a confirmed folder is trusted beyond 1 s when its request was sent after the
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
     order states of one node only: a delete and re-create, or a save by rename-over (editors
     do it, and each save is a new node), gives a new node that no version comparison can
     place before or after the one held. So:
     - a line that matches what the mount holds is ignored (this covers the mount's own
       changes, with no mount id);
     - an `entry` for the node the mount holds at a lower or equal version is ignored (an own
       save v6 acknowledged before a v5 line arrives stays v6);
     - an `entry` for the node the mount holds at a higher version, or a line for a path the
       mount holds no record of, is applied in place;
     - every other line that differs from what the mount holds (another node, a `gone`, an
       `entry` where the mount holds an absence or a listing without the name) drops the
       record and the name's place in the folder's listing, so the path falls back to the
       1 s rule and the next use asks the server.
     A dropped record costs one request and is never wrong. A line applied where the mount held
     nothing can be older than the server only by changes committed after its check, and those
     reach the mount as lines in the next check. The mount's own saves are never rolled back,
     so refused saves are no more than today.
6. **Lines are filtered by the row's carriers first, then built by the stat code** (proxy
   pre-review of the design, change 2). A row gives a line about its new path only when the
   token can read the row's carrier and the node's current carrier (when the node still
   exists), and a line about its old path only when the token can read the row's old carrier:
   the rule `GET /v1/changes` uses (`history.rs:24-28`). Token paths apply too. `acl`, `policy`
   and `purge` rows give no content lines. Each line's content is then the answer of the
   existing stat code under the token's access, never a second filter written for the feed.
   The stat is batched per principal and token paths, not per connection, so ten mounts of one
   agent cost one stat.
   - **Access changes end subscriptions** (proxy pre-review). A grant writes one `acl` row and
     no rows for the files under it, so a mount that holds "not found" there would keep
     trusting it. Carrier changes of a whole subtree are written as `acl` rows, and as
     `policy` rows when an anchor is removed (`store/acl.rs:393-402`,
     `store/anchors.rs:275-284`). So an `acl` row, or a `policy` row whose `old_acl_node_id`
     differs from its `acl_node_id`, ends every subscription at or below that row's path, for
     every connection of the tenant: `ended {folder, access_changed}`, one reason for a grant and a
     revoke. The mount drops what it cached there and subscribes again at the next use. No
     stream of `gone` lines, and no per-connection logic about whether access got better or
     worse. An access change also changes answers above its path (spec review): the
     anchor's own entry (an unreadable anchor shows as an implicit folder,
     `store/stat.rs:180-191`), the write bit, and whether an implicit folder above it is
     visible (`store/listing.rs:253-275`). So the same row sends `relist` to the subscription
     of its parent folder and of every subscribed folder above, to each connection whose token
     stat shows that folder. Access changes are rare admin acts, so a few listings are cheap.
     Moves need no such trigger, although every `move` row has `old_acl_node_id` set
     (`store/audit.rs:146-157`): a moved node's lines are already filtered by its old and new
     carrier, so a move into a readable folder gives an `entry` and a move out gives a `gone`
     only to tokens that could read it before.
   - **A subscribe never tells existence** (proxy pre-review). "Not found" and "forbidden" look
     the same to a token, so a subscribe of a folder the token cannot read is accepted like one
     of a folder that does not exist. It gets no lines, because rows are filtered by carriers.
     The only refusals are `link` (decision 4), `outside_paths` (the token's own claim) and
     `limit` (`max_folders`).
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
8. **The heartbeat is the cursor, sent after every check, about every 250 ms** (tech lead;
   proxy accepted, flagged for the owner). The note says "a heartbeat about every second" and
   "trusts answers only until 1 s after the last heartbeat"; with a 1 s heartbeat, trust would
   lapse at every jitter. Cost: about 4 small frames a second per mount, 40,000 a second at
   an instance's 10,000-connection cap. The report measures it.
   - **Trust counts from the snapshot, not from the arrival** (spec review). A check that runs
     long, or a catch-up inside it, makes a cursor's snapshot older than its arrival. The
     `cursor` message carries `age_ms`, the time from taking the snapshot to sending the
     message, and the mount trusts until arrival − `age_ms` + 1 s. A failed check sends no
     `cursor` message at all, so every mount's trust runs out.
9. **JSON text frames with a `type` field** (tech lead; proxy accepted), in the style of
   Kubernetes watch events, and the same serde types the rest of the API uses. One message per
   frame.
10. **Defaults** (tech lead; proxy accepted, and judged frame size, queue length and backoff
    numbers small defaults the owner leaves to the team): `feed_max_connections` 10,000 per
    instance (0 refuses every feed, on the same code path), `feed_max_folders` 2,000,
    `feed_check_interval_ms` 250, `feed_idle_secs` 20 (sent to the mount in `hello`),
    connection age 10–15 minutes at random, catch-up limit 10,000 rows **read** (matched or
    not; more answers `start_over`, so a mount away for long cannot stall the shared check
    task), send queue 1,000 messages per connection, line collapse above 100 lines for one
    folder in one check (the note's number). Mount reconnect: random delay 0–1 s after a drain
    or a lost connection, none after `going_away` at the age limit; then exponential backoff
    from 1 s to 30 s.
11. **Words** (initiative): change feed, folder subscription and feed cursor are added to the
    glossary with this spec. "Server instance" (or "instance") names a running server, as in the
    several-server-copies spec; the note's "pod" means the same.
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

-- The feed check's only way past row-level security: routing columns of the rows that
-- became visible since `since`, for every tenant, and nothing of `nodes`. Called by name from
-- the check task only. Each statement reads at most `max_rows` (the check's limit plus one).
CREATE FUNCTION mindmount_feed_rows(since pg_snapshot, max_rows bigint)
RETURNS TABLE (tenant_id uuid, op text, path text, old_path text, node_id uuid,
               acl_node_id uuid, old_acl_node_id uuid)
LANGUAGE plpgsql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  -- Not visible in `since`: started at or after its xmax, or in progress then; the second
  -- statement runs only when transactions were in progress.
  RETURN QUERY SELECT … FROM public.changes c
    WHERE c.xid >= pg_snapshot_xmax($1) AND c.xid < pg_snapshot_xmax(pg_current_snapshot())
    LIMIT $2;
  IF EXISTS (SELECT FROM pg_snapshot_xip($1)) THEN
    RETURN QUERY SELECT … FROM public.changes c
      WHERE c.xid = ANY(ARRAY(SELECT pg_snapshot_xip($1))) LIMIT $2;
  END IF;
END $$;
REVOKE ALL ON FUNCTION mindmount_feed_rows(pg_snapshot, bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION mindmount_feed_rows(pg_snapshot, bigint) TO mindmount_app;
-- The rows' node facts (the carrier now, whether the node is a link) are read under
-- row-level security, only for tenants with subscriptions on the instance, by the invoker's
-- function mindmount_feed_nodes; the groups' carriers and stats by mindmount_feed_groups.
```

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
row-level security as the table owner does. `search_path` is fixed with `pg_temp` last, and
every table name is schema-qualified. `EXECUTE` is revoked from `PUBLIC` and granted to
`mindmount_app` only. Who can call it and see what: only the app role, and only routing columns.
The app role can already set any tenant (`db.rs` `tenant_scope_sql`), so the function gives it
no power it lacks; what it removes is the per-tenant loop.

A row is a link row when its `op` is `link` or `unlink`, or its node is still a link
(`is_link`); a deleted node gives `NULL`, and an `unlink` row is caught by its `op`.

No backfill (no live installs). `pg_current_xact_id()` returns the top-level transaction id, so
every row of one transaction has the same `xid`, savepoints included. Besides
`mindmount_current_tenant()` (`0001_init.sql:11`), it is the schema's only function; it holds
no business rule, only the read, and the check task is its one caller. The instance keeps the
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

**One snapshot per instance.** The instance keeps one last finished snapshot. A failed check
(any error, for any tenant) fails the whole check: no tenant advances, no `cursor` is sent,
every mount's trust lapses to the 1 s rule within 1 s, and the next check retries from the same
`S1`. Nothing is stale or skipped. While no connection has a subscription, the instance forgets
its snapshot; the next `hello` or check takes a fresh one.

**Catch-up** reads one tenant under its row-level security, through `changes_tenant_xid`, from
a mount's cursor to the instance's last finished snapshot, limited to the mount's subscribed
folders. It answers `start_over` when the cursor cannot be parsed, or when it would read more
than 10,000 rows of the tenant, matched or not (a mount away for long; the limit bounds the work
inside the shared check task, and listing again is cheaper). Rows in `changes` are never
deleted, so no cursor is too old for the rows themselves.

### Reading across tenants

| Option | What it could leak | How a bug would show |
|---|---|---|
| **`SECURITY DEFINER` function (chosen)**, fixed columns, owned by the table owner | Routing columns (paths, node ids, carriers) of every tenant's recent changes, to a caller that has the app role. That role can already set any tenant (`db.rs` `tenant_scope_sql`), so nothing new to the server; a SQL injection elsewhere in the server could call it. | A routing bug sends a row to another tenant's subscription: that tenant's stat answers for its own path, so a spurious line at worst, never another tenant's data. A wrong `WHERE` in the function shows in the isolation test. |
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
| Open the read-only `REPEATABLE READ` transaction and take `S2` (one simple query, as `db.rs` `tenant_scope_sql` opens a transaction today) | 1 |
| `mindmount_feed_rows(S1)` | 1 |
| Only for tenants with a matching row: per (tenant, principal and token paths) group, set the tenant and run the batched stat | about 2 per group |
| Close the transaction | 1 |

- **No changes:** 3 round trips, whatever the number of tenants. The function's read is one
  index range scan of `changes_xid` per hash partition (32), each finding nothing: well under
  1 ms. About 3 ms in the cloud-like profile (1 ms to Postgres), under 1 ms locally. Statements
  per second: 12 per instance.
- **Idle tenants cost nothing.** A tenant's subscriptions only decide which returned rows are
  kept; a tenant with no change in the last 250 ms is never queried. Every instance reads
  every change of the cluster since `S1` once, about 200 bytes each, and drops the rows of
  tenants it does not serve.
- **Scaling:** each instance with at least one subscription reads every new row of the cluster
  once per check, so database reads grow with instances × the cluster's write rate, not with
  tenants. An instance with no subscription runs no check.
- **With changes:** plus the rows read, and about 2 round trips per (tenant, principal) group
  with a matching row. 1,000 changes a second over 100 tenants is about 250 rows and at most 100
  groups per check: about 20 ms locally.
- **Per tenant, not per mount.** The hub groups connections by tenant, and lines by (principal,
  token paths): ten mounts of one agent cost one stat.
- **The timer** starts the next check 250 ms after the last one started, or at once when a
  check took longer; checks never overlap. `age_ms` (decision 8) carries any delay to the
  mounts.
- **Per socket.** A `cursor` frame is about 70 bytes of JSON (`{"type":"cursor","cursor":
  "812345:812350:812347","age_ms":3}`; the snapshot grows by about 8 bytes per transaction in
  progress) plus 2 bytes of websocket header: about 300 bytes a second per mount, 3 MB a second
  at an instance's 10,000-connection cap. The cursor is the same snapshot for every tenant, so
  the frame is serialized once per check and the same bytes are queued on every connection
  (axum's `Message::Text` holds shared `Bytes`). `lines` frames are serialized once per
  (principal, token paths) group.
- **Budget, gated in the server benchmark** (`cargo test --release -p mindmount-server --test
  bench`, a new case, local Postgres): a check with no changes takes at most 2 ms at the median,
  at 1, 1,000 and 10,000 tenants with a subscription; at 1,000 changes a second spread over 100
  tenants, at most 20 ms; a check with no changes stays at most 2 ms while one transaction is
  held open across many checks and other tenants write. The tenants' subscriptions are registered in the hub in-process, with
  no sockets: the check's cost does not depend on sockets, and 10,000 websockets do not fit a
  test box. A separate case measures 1,000 real connections of one tenant (the cursor fan-out). **Reported** in the mount benchmark (cloud-like): checks per second,
  feed statements per second, rows read per check and milliseconds per check (median and p99),
  per step.

**Against the per-tenant loop** (one invoker's-rights PL/pgSQL function that sets each tenant
and reads its rows, considered before the owner's scale concern). Estimates, no changes; the
benchmark measures both before the choice is final:

| Tenants with a subscription, per instance | Per-tenant loop, local | Per-tenant loop, cloud-like | Single read, local | Single read, cloud-like |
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
tenants. A check with changes costs about 2 round trips per (tenant, principal) group with a
matching row: about 2 ms each cloud-like, so about 100 such groups per check (400 a second per
instance) fill the interval. The path beyond, in order: (1) run every group's stat in one
invoker's-rights call that sets each tenant in turn (one round trip for all groups, the loop
above but only over tenants that changed); (2) more instances, since an instance's check cost
is the cluster's change rate plus its own tenants' groups; (3) send each tenant's mounts to a
subset of instances, so an instance serves fewer groups.

### 2. The wire

**`GET /v1/feed`**, a websocket upgrade (RFC 6455), with the bearer token and the `Identity`
extractor every route uses (`app.rs:58`; routes in `api/mod.rs:49`). Any scope that can read can open a feed. The
route answers `503 unavailable` when the instance is draining or at `feed_max_connections`;
the mount then stays on the 1 s rule and tries again with backoff.

Messages are JSON text frames with a `type` field. The types live in `mindmount-proto`
(module `feed`).

| From | `type` | Fields | Meaning |
|---|---|---|---|
| server | `hello` | `cursor`, `max_folders`, `idle_secs` | Sent first. The cursor is the instance's last finished snapshot, or a fresh `pg_current_snapshot()` when it has none (decision 12). |
| mount | `subscribe` | `folders: [path]`, `cursor` | Subscribe these folders, catching up from `cursor`. |
| mount | `unsubscribe` | `folders: [path]` | The mount dropped them (idle, or least recently used). |
| server | `confirmed` | `folders: [path]`, `refused: [{path, reason}]` | Sent after the catch-up lines. `reason`: `link`, `outside_paths`, `limit` (decision 6: never one that tells existence). |
| server | `lines` | `lines: [line]` | One check's lines for this mount, in row order. |
| server | `cursor` | `cursor`, `age_ms` | Sent after every successful check of the tenant, after its lines. The heartbeat. `age_ms`: from taking the snapshot to sending (decision 8). |
| server | `start_over` | `cursor` | The instance's last finished snapshot, or a fresh one (decision 12). The mount drops all trust and every subscription, and subscribes again from this cursor (decision 12). |
| server | `going_away` | `reason`: `age`, `drain`, `token`, `slow` | The connection ends now; reconnect (decision 7). |

Line kinds:

| `kind` | Fields | The mount does |
|---|---|---|
| `entry` | `path`, `meta` | `meta` (with its node id and version) is the `EntryMeta` `GET /v1/stat` returns for this token. Replace the record, or drop it (decision 5); update the folder's listing. |
| `gone` | `path` | Stat would answer not found. Keep an absence (or drop the record, decision 5); remove the name from the listing; drop everything cached below the path. |
| `relist` | `folder` | More than 100 lines for this folder in one check (decision 13), an access change at or below it (decision 6), or a row at the folder's own path (decision 14). The folder's listing and records stay on the 1 s rule until the mount lists the folder again at its next use; that listing replaces them (decision 13). |
| `ended` | `folder`, `reason` | The subscription ended (`link`, `access_changed`). Drop everything cached at and below the folder. After `link`, do not subscribe it again until its use starts afresh; after `access_changed`, subscribe again at the next use. |

Close codes: 1000 when the mount unmounts; 1001 (going away) after `going_away` at a drain or
at the age limit; 1008 (policy) at the token's `exp`; 1013 (try again later) when the
connection's send queue is full. A protocol error from the mount closes with 1002.

### 3. The server

**Hub.** One per instance, in memory: tenant → folder path → connections, and per connection
its folders, principal, readable carriers and token paths. A folder costs its path plus map
overhead: a deep `node_modules` path runs past 100 bytes, so a mount at the 2,000-folder limit
costs a few hundred KB. Nothing is stored in Postgres; no sticky routing.

**Subscribe.** For each folder the instance resolves the path in a tenant read transaction (the
stat route's resolution). It refuses a folder that crosses a link, that is outside the
token's paths, or past `max_folders`; a folder the token cannot read, or that does not exist,
is accepted and gets no lines (decision 6). The accepted
folders join the hub, and the catch-up runs inside the check task (decision 5): register,
read from the mount's cursor to the last finished check's snapshot, send those lines, then
`confirmed`. Subscribes that arrive during one check interval are handled together, one
catch-up per tenant.

**Check task.** One task per instance, every `feed_check_interval_ms`, only while some
connection has a subscription. One pooled connection, in sequence:

1. Open the check's read-only `REPEATABLE READ` transaction; `S2 = pg_current_snapshot()`,
   once per check, shared by every tenant.
2. One call of `mindmount_feed_rows(S1)`. The rows come back with their tenant; rows of
   tenants with no subscription on this instance are dropped; steps 3 to 6 run per tenant that
   has rows, each under that tenant's row-level security (`set_config`, transaction-local).
3. Endings first. A row about a link node ends every subscription at or below its path and
   its old path (`ended {link}`, decision 4). An `acl` row, or a `policy` row whose
   `old_acl_node_id` differs from its `acl_node_id`, ends every subscription at or below its
   path for every connection of the tenant (`ended {access_changed}`), sends `relist` to the
   subscriptions of its parent and of every folder above, on connections whose token stat
   shows that folder (decision 6), and marks the tenant's
   readable sets to be computed again. Only these access rows change a principal's readable
   carriers; moves and restores do not.
4. Match each remaining row (decision 2): the row's `path` and `old_path` each go to a
   subscription of their parent folder; a path that is itself a subscribed folder gives that
   folder `relist` (decision 14). A row that can make a child appear or vanish (`create`,
   `delete`, `move`, `restore`, `link`, `unlink`) also gives, to each subscribed ancestor
   above the parent, the path of its child on the way down, once per (folder, child).
5. Filter by carriers and token paths (decision 6): an ancestor's child path passes only when
   its row passes. Then build `entry` or `gone` lines with one batched stat per (principal,
   token paths) for the paths that passed.
6. Collapse more than 100 lines (counted after step 5) for one folder into `relist`. Queue `lines`, then `cursor`
   (`S2`) on every connection. `S2` becomes the instance's last finished snapshot.

A check that fails (a lost connection, a timeout, an error for any tenant) is retried whole in
the next check from the same `S1`, and sends no `cursor`. So the mounts' trust ends 1 s after
the last good cursor, and nothing is skipped.

**Connection lifetime.** Each connection gets a random age of 10–15 minutes
(`MAX_CONNECTION_AGE` as in gRPC), then `going_away` and 1001. A draining instance sends
`going_away` and 1001 to every feed at the start of the drain. The instance closes with 1008 at the
token's `exp`. Each connection has a bounded send queue (1,000 messages); a full queue closes
it with 1013 and drops its subscriptions.

**Settings** (server config, environment variables as the other settings):
`feed_max_connections` (10,000), `feed_max_folders` (2,000), `feed_check_interval_ms` (250),
`feed_idle_secs` (20).

**Metrics** (the existing telemetry): `mindmount_feed_connections`, `mindmount_feed_folders`,
`mindmount_feed_lines_total{kind}` (the report's `relist` count, decision 13), `mindmount_feed_frames_total`,
`mindmount_feed_start_overs_total`, `mindmount_feed_check_seconds` (histogram, per check),
`mindmount_feed_rows_read_total`, `mindmount_feed_statements_total` (statements sent to Postgres:
the checks', the catch-ups' and the feeds' opening snapshots) and `mindmount_feed_catch_ups_total`
(catch-up reads).

### 4. The client

`mindmount-client` gets a feed connection: a websocket client (`tokio-tungstenite`, the library
under axum's `ws`) over the same TLS roots and the same token source as the reqwest client. The
plan checks that the roots match reqwest 0.13's and that the CLI dependency check still passes.

### 5. The mount

**Feed task.** One tokio task per mount, started with the core. It connects, sends the current
set with its cursor, applies messages, and reconnects (decision 7, default 10). It owns the
feed state: connected or not, the last cursor and when it arrived, and per folder: requested,
confirmed with its trust cursor, refused (until its use starts afresh), or none.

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
  snapshot is less than 1 s old (arrival − `age_ms`, decision 8). That connection is the
  current one, or, during a reconnect, the previous one (decision 7).

While a folder is subscribed, its records are not pruned at 120 s. The own-change rules
(`meta.rs:12-17`) are unchanged: an answer sent before this mount's own change is still
dropped.

**Applying a line.** A line that matches what the mount holds (same node, version, kind and
size) is ignored; this covers the mount's own changes with no mount id. An older `entry` for
the same node is ignored, and a line about another node, or a `gone` where the mount holds
an entry, drops the record (decision 5, "A line never replaces newer state"). Otherwise the
mount applies it as the line-kind table says, to `MetaCache`, the folder's listing and the subtree
snapshot. A file's content is not touched: the content cache is keyed by (node, version), so
the next open fetches the new version. The group commit queue's view still wins over any
record, as it does over server answers today.

**Listings.** A listing of a confirmed folder is kept with its entries while the folder is
subscribed and updated by lines; `readdir` answers from it with no request. After a `relist`
the next use of the folder lists it again (decision 13), and that listing replaces the folder's
listing and every record in it.

**Kernel** (note decision 6). The kernel timeouts stay at 1 s. For a line that changes what the
mount holds, the feed task calls `inval_entry(parent inode, name)` and `inval_inode(inode)`
when the mount has those inodes. `KernelNotifier` gains `inval_entry` (`notify.rs`). The feed
task never holds a mount lock or waits for a FUSE request while it calls the kernel: the
kernel takes the folder's lock for `inval_entry`, and a FUSE request in that folder may be
waiting on the mount.

**Losing the feed.** Nothing to clean up: trust ends 1 s after the last cursor, and every
record falls back to the 1 s rule. On reconnect the mount sends its set and its cursor; on
`start_over` it drops all trust and subscribes again.

**No mount setting** turns the feed off. A server that refuses feeds (`feed_max_connections =
0`) gives today's behaviour on the same code path.

**Status file** (`/.mindmount/status`): `feed: connected | reconnecting | refused`, folders
subscribed, age of the last cursor, answers trusted through the feed, and repeat requests in
subscribed folders (requests for a path whose record the feed kept valid; the 1% goal). The
benchmark reads them.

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
- `docs/product/initiatives/15-change-feed.md`: status, and a link to this spec.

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
  subscribe with up to 2,000 folders, and each tenant on the new instance gets one catch-up
  query. The random 0–1 s delay spreads them. The drain test reports the time to reconnect.
- **The kernel cache stays at 1 s** (note decision 6): after 1 s the kernel asks the mount
  (microseconds), not the server.

## Error handling

- A failed or refused `GET /v1/feed`: the mount stays on the 1 s rule and retries with backoff.
- A malformed server message: the mount closes the feed (1002), logs it, and reconnects.
- A check fails: retried whole from the same snapshot in the next check; every mount's trust
  lapses after 1 s without a cursor.
- The catch-up limit or an unreadable cursor: `start_over`.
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
    unreadable folder and of a missing one get the same answer; `relist` counts only lines
    that passed the filter; `acl`, `policy` and `purge` rows give no content lines;
  - links: a folder under a link is refused with `link`; a link created at, moved to or
    restored at or above a subscribed path ends it;
  - a failed check sends no `cursor` to any mount and is retried whole from the old snapshot;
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
  next stat gives N3); a line for another node (a rename-over save
  elsewhere, or this mount's delete and re-create) drops the record and never rolls it back;
  a `gone` for an implicit child drops its record; reconnect: confirmed folders resubscribe
  from the last cursor, requested ones from their own trust cursor; `start_over` resets every
  trust cursor;
  idle end and LRU drop; `start_over`; kernel calls recorded by `RecordingNotifier`.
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
- Feeds through links (decision 4) and a `SECURITY DEFINER` check across tenants (decision 3).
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
  the reason for "drop, don't replace" (versions order one node only; a rename-over save is a
  new node).
- How the subtree snapshot takes lines (update in place, or drop the folder from it).
