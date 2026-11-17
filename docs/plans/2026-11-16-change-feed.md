# Change feed: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** While a folder is subscribed on the mount's change feed, the mount answers lookups, `stat`s, listings and "not found" from its cache with no request, and another mount's change still shows within about 1 s.

**Architecture:**
- **Database:** migration `0010` adds:
  - `changes.xid` (`xid8`);
  - two partitioned indexes;
  - one `SECURITY DEFINER` function, `mindmount_feed_rows(since)`. It returns routing columns of the rows that became visible since a snapshot, for every tenant.
- **Server:** a new `feed` module:
  - an in-memory hub (tenant → folder path → connections, with each connection's `Caller`);
  - one check task per instance. Every 250 ms, in one read-only `REPEATABLE READ` transaction, it:
    - reads the new rows through the function;
    - matches them in memory;
    - filters and stats them under each tenant's row-level security;
    - sends `lines` and a `cursor`;
  - the `GET /v1/feed` websocket route, which runs each connection.
- **Proto and client:** message types in `mindmount-proto::feed`; a websocket client in `mindmount-client::feed`.
- **Mount:**
  - a feed task holds the connection and the feed state;
  - one trust function decides when a record is valid beyond 1 s;
  - one line function decides ignore, apply or drop;
  - the kernel is told through `inval_entry` and `inval_inode`.

**Tech Stack:** Rust 2024, axum 0.8 with its `ws` feature, `tokio-tungstenite` (client and server tests), sqlx on Postgres 17 (`xid8`, `pg_snapshot`), fuser, testcontainers via `mindmount-testkit`, pytest in `docker/mount-e2e/`, Node in `docker/mount-bench/`.

**Spec:** `docs/specs/2026-11-16-change-feed.md` (issue #59; the owner's decisions are in its comments and in the spec's status line). Read it with this plan; "decision N" and "Design §N" refer to the spec.
- **Background:**
  - the mount spec `docs/specs/2026-10-24-mindmount-mount-design.md` ("Metadata", "Freshness across mounts", "Status folder");
  - the several-server-copies spec `docs/specs/2026-11-12-several-server-copies.md`.
- **Repo rules:** `AGENTS.md`.
- **Terms:** `docs/glossary.md`, which already has change feed, feed cursor, feed line and folder subscription.
- **Branch:** `feat/change-feed` (worktree `.worktrees/change-feed`), on main at 6e3d68e.

## Global Constraints

- **One build, test or benchmark run at a time across all agents** (2 vCPU).
  - Run long commands with `run_in_background` and wait for the completion notice, or use `kill -0 <pid>`. Never `until ! pgrep -f …`.
  - A benchmark run is alone on the box.
  - If a build stalls in sccache, set `RUSTC_WRAPPER=` empty.
- **Test ladder** (AGENTS.md "How to test"):
  - first, `cargo test --workspace --lib --bins`;
  - while building, filtered tests (`cargo test -p <crate> --test it feed::`);
  - once per task, the whole `it` binary of each changed crate;
  - in each task that changes SQL, `cargo test -p mindmount-server --test query_plans`;
  - once, in Task 11: `cargo test --workspace`, fmt, clippy, the CLI dependency check and the full `docker/mount-e2e/run.sh`.
  - This is a Linux host, so there is no `linux-check.sh`.
- **TDD:** each behaviour starts with a test that fails on an assertion.
- **No compat code** (owner):
  - no switch that turns the feed off in the mount;
  - no old-behaviour path;
  - no backfill;
  - no test-only branch or `cfg(test)` knob in production code. A test sets a real setting or passes a constructor argument.
  - `feed.max_connections = 0` refuses every feed on the same code path.
- **Exact values from the spec:**
  - check interval 250 ms;
  - trust window 1 s, counted from the cursor's snapshot (arrival − `age_ms`);
  - `max_folders` 2,000;
  - `idle_secs` 20;
  - `max_connections` 10,000 per instance;
  - connection age random in 10–15 minutes;
  - catch-up limit 10,000 rows **read**;
  - send queue 1,000 messages;
  - collapse above 100 lines per folder per check, counted after the filter;
  - mount reconnect: random 0–1 s delay after a drain or a lost connection, none after `going_away {age}`, then exponential backoff from 1 s to 30 s;
  - close codes: 1000 unmount, 1001 going away, 1002 protocol error, 1008 token expired, 1013 queue full;
  - `503 unavailable` when the instance is draining or at the connection cap.
- **Security** (owner-approved; spec "Reading across tenants" and "Security posture"):
  - `mindmount_feed_rows` is the only way past row-level security, and it returns routing columns only;
  - `search_path` is `pg_catalog, pg_temp`, names are schema-qualified, and the migration role owns it;
  - `REVOKE ALL … FROM PUBLIC`, then `GRANT EXECUTE … TO mindmount_app`;
  - every line's content and access filter run under the subscriber's row-level security (`set_config('mindmount.tenant', …, true)`, transaction-local only);
  - lines are grouped by the whole `Caller` (principal, groups, scopes, token paths), never by principal alone. An admin token's stat must never reach a non-admin token.
- **The read is PgQ's exact form:** "not visible in S1" means `xid >= pg_snapshot_xmax(S1) OR xid` is one of `pg_snapshot_xip(S1)`. Never `>= xmin`. The catch-up uses the same form under row-level security.
  - The statement that runs must use `changes_xid` (or `changes_tenant_xid`) in **every** partition, in the plan that actually runs.
  - A `SECURITY DEFINER` function is not inlined, and its statements get parameter-less plans. The form is chosen by measurement: the Task 1 `query_plans` guard (every partition, no `Seq Scan`) and the Task 10 gates.
  - Try the static form first: the two arms as `UNION ALL`, the second with `xid = ANY(ARRAY(SELECT pg_snapshot_xip(since)))`. If it passes both, keep it. It has no dynamic SQL in a function that skips row-level security, so the security story is simpler.
  - Use the other form only if the static one fails: PL/pgSQL `RETURN QUERY EXECUTE format(FEED_ROWS_QUERY, xmax, xip)` with `c.xid >= %L::xid8 OR c.xid = ANY(%L::xid8[])`, an array literal that is `'{}'` when no transaction is in progress (never `IN (…)`, which is a syntax error when empty). Each call gets a custom plan. The rule, stated in the function's comment too:
    - the literals come only from typed values, `pg_snapshot_xmax($1)` and `pg_snapshot_xip($1)` (`xid8`), inserted with `format('%L', …)`, never from text;
    - the parameter is typed `pg_snapshot`, so a malformed cursor fails at the cast, before the function runs.
  - Record which form passed.
- **Benchmarks** (owner rule from #57: a cap and a fallback):
  - Never the remote-mount profile. Always name the profile: `docker/mount-bench/run.sh --profile local`, then `--profile cloud-like` (each runs the npm, git and grep groups). Never run `run.sh` without `--profile`: that runs every profile, including remote-mount.
  - Cap: 45 minutes per run. A run never goes past the cap. If a run would pass it, stop it, run the fallback set, and tell the team lead.
  - Fallback set, smaller: `run.sh --profile cloud-like --group npm` only (the goal's measure); if that also hits the cap, `--smoke`.
  - Task 0 and Task 10 use the same set. The agent tells the team lead which set ran.
- **Words:** glossary terms or plain English; never item codes. Say "server instance" or "instance", never "pod".
- **Git:**
  - commits are `type(scope): what changed`, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`;
  - stage by explicit path; never `git add -A`, never a bare `git stash`;
  - do not push.
- **Mount rules (AGENTS.md):**
  - core tests go in `crates/mindmount-mount/tests/it/`;
  - e2e tests go in `docker/mount-e2e/tests/`;
  - the mount spec and the README "Mount" section are updated in Task 8, with the behaviour.
- **Known flake:** "test environment did not start". Rerun that test alone, note it, and go on.
- **Decisions this plan made where the spec left room:**
  - **Server modules** in `crates/mindmount-server/src/feed/`:
    - `rows` (SQL);
    - `hub` (subscriptions and callers);
    - `matching` (rows to paths, pure);
    - `lines` (filter and stat);
    - `check` (the task);
    - `connection` (one websocket);
    - plus `api/feed.rs` (the route).
  - **Mount modules** in `crates/mindmount-mount/src/feed/`:
    - `state`;
    - `trust` (the one trust function);
    - `line_rule` (the one line function);
    - `task`.
    - `lib.rs` declares `pub mod feed`, so Task 7 compiles without dead-code warnings before Task 8 uses it.
  - **Settings:** `FeedConfig` at `Config::feed`, in the style of `JobsConfig`. Env vars are `MINDMOUNT_FEED__…`. Keys and defaults:
    - `max_connections` 10,000;
    - `max_folders` 2,000;
    - `check_interval_ms` 250;
    - `idle_secs` 20;
    - `connection_age_min_secs` 600 and `connection_age_max_secs` 900. These are real settings; a test sets them short.
  - **Check timeout:** the check runs under a `statement_timeout` of 1 s (constant `CHECK_STATEMENT_TIMEOUT`), so a check stuck on a lock fails and sends no cursor.
  - **Batched stat:** a new `store::stat::stat_many(conn, tenant, caller, paths) -> AppResult<Vec<(FsPath, Option<EntryMeta>)>>`.
    - One statement over `unnest(paths)`, joined to `nodes`, plus a per-path readable-descendant flag for implicit folders.
    - The existing `stat` calls `stat_many` with one path, so the rule has one owner and the existing stat tests cover both.
    - It gets a `query_plans` entry, which replaces `STAT_SQL`'s.
  - **Subtree snapshot:** a line in a folder drops that folder from the subtree snapshot (`SubtreeSnapshot::invalidate`). The snapshot's validity goes through the trust function, with its `taken` time as the request time.
  - **Server tests** drive the websocket with `tokio-tungstenite`, a dev-dependency of `mindmount-server`.
  - **No Docker socket anywhere.** The drain and kill tests must stop and restart the `mindmount` server container, which the `runner` container cannot do. Mounting the Docker socket would give that container root on the host, so a compose-level step on the host does it instead:
    - `docker/mount-e2e/run.sh` starts a small host-side control loop for the run;
    - the runner and the loop share a `control/` volume;
    - a test writes a request file (`sigterm`, `sigkill` or `start`);
    - the loop runs `docker compose -p <project> kill -s TERM|KILL mindmount` or `start mindmount`, then writes a done file;
    - the test waits for the done file.
    - The loop takes a fixed allow-list only: `sigterm`, `sigkill` and `start`, for the one server service named in `run.sh`. Any other request file is logged and deleted, never passed to `docker` as text.
    - `run.sh` starts the loop in the background and stops it in its existing exit trap, along with `down -v`. An interrupted run leaves no loop and no `control/` directory behind.
    - The connection-cut test needs none of this: a toxiproxy toxic does it.
  - **The initiative note** `docs/product/initiatives/15-change-feed.md` is git-ignored (`docs/product/.gitignore`). The team lead updates it, not this branch.

## Review Focus

1. **A rename-over save by another mount while this mount reads.** B saves N2 then N3 by write-then-rename; A's stat answers N3 before the N2 line arrives. A must never show N2 again.
   - Task 7: `a_line_for_another_node_drops_the_record`.
   - Task 8: `a_rename_over_line_arriving_late_never_rolls_back`.
2. **A long transaction held open across many checks.** No row is lost, no row is sent twice, and a check with no changes stays cheap.
   - Task 1: `a_transaction_open_across_checks_is_read_once_when_it_commits`.
   - Task 10: the gate.
3. **A grant under a subscribed folder.** A mount holding "not found" there sees the newly readable file within 1 s.
   - Task 4: `a_grant_relists_above_and_ends_below`.
   - Task 8: `after_a_grant_the_mount_sees_the_file_within_1s`.
4. **A reconnect while some folders are only requested, not confirmed.** Their catch-up runs from their own trust cursor, so no change in between is lost.
   - Task 8: `requested_folders_resubscribe_from_their_own_trust_cursor`.
5. **Two tokens of one principal with different scopes.** Each gets lines built for its own access.
   - Task 4: `two_tokens_of_one_principal_get_their_own_lines`.

## File Structure

| File | Responsibility |
|---|---|
| `migrations/0010_change_feed.sql` (new) | `changes.xid`, `changes_xid`, `changes_tenant_xid`, `mindmount_feed_rows` |
| `crates/mindmount-proto/src/feed.rs` (new), `wire.rs` | message and line types; `routes::FEED = "/v1/feed"` |
| `crates/mindmount-server/src/feed/{mod,rows,hub,matching,lines,check,connection}.rs` (new) | the server side (Design §3) |
| `crates/mindmount-server/src/store/stat.rs` | `stat_many` |
| `crates/mindmount-server/src/api/feed.rs` (new), `api/mod.rs`, `app.rs`, `config.rs`, `telemetry.rs`, `openapi.rs` | route, drain hook, `FeedConfig`, metrics, documented route |
| `crates/mindmount-client/src/feed.rs` (new) | websocket client |
| `crates/mindmount-mount/src/feed/{mod,state,trust,line_rule,task}.rs` (new) | the mount side (Design §5) |
| `crates/mindmount-mount/src/{meta,prefetch,notify,adapter,status,runner}.rs`, `core/{mod,recent_listings,listings,lookup,dir,prefetcher}.rs` | trust check, listings kept, kernel calls, status lines |
| `crates/mindmount-server/tests/it/feed/*.rs`, `tests/query_plans.rs`, `tests/openapi.rs`, `tests/bench.rs` | server tests and gates |
| `crates/mindmount-mount/tests/it/feed.rs` | mount core tests |
| `docker/mount-e2e/{docker-compose.yaml,tests/test_two_mounts.py}`, runner image | e2e |
| `docker/mount-bench/suite/{metrics,report,compare}.mjs`, `README.md` | benchmark report |

---

### Task 0: Baselines (no code change)

- [ ] **Step 1:** On this branch before any code (main at 6e3d68e plus docs), run `docker/mount-bench/run.sh --profile local`, then `--profile cloud-like`. Use the cap and fallback from Global Constraints. Run each alone, in the background, and keep the result paths.
- [ ] **Step 2:** Write the following to `target/bench/change-feed-baseline.md` (git-ignored):
  - the per-step wall time and requests per route;
  - the set that ran;
  - the result paths.
  This is "the latest run" that Task 10 compares against.

### Task 1: Migration, the check read and the catch-up read

**Files:**
- Create: `migrations/0010_change_feed.sql`, `crates/mindmount-server/src/feed/{mod,rows}.rs`.
- Modify: `src/lib.rs`, `tests/query_plans.rs`.
- Test: `tests/it/feed/{mod,rows}.rs` (add `mod feed;` to `tests/it/main.rs`).

**Interfaces:**
- Produces:
  - `pub struct FeedSnapshot(String)`: a `pg_snapshot` as text, validated by a `::pg_snapshot` cast. It has `fn as_str(&self) -> &str`.
  - `pub struct FeedRow { tenant: TenantId, op: ChangeOp, path: FsPath, old_path: Option<FsPath>, node_id: NodeId, carrier: CarrierId, old_carrier: Option<CarrierId>, current_carrier: Option<CarrierId>, is_link: Option<bool> }`:
    - `current_carrier` is the node's carrier now (`None` when the node is gone), which the `GET /v1/changes` filter rule needs;
    - no `xid` field (nothing reads it), and the function does not return it (spec Design §1 column list);
    - `FeedRow::is_link_row(&self) -> bool` is `op` in (`Link`, `Unlink`) or `is_link == Some(true)`.
  - `pub async fn open_check(pool: &PgPool) -> AppResult<(Transaction<'static, Postgres>, FeedSnapshot)>`:
    - `pool.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY; SET LOCAL statement_timeout = '1s'")`, then `SELECT pg_current_snapshot()::text`: two round trips;
    - a `Transaction` guard, so an error or a cancel never hands a connection back to the pool inside the check's snapshot or with a tenant set (rolled back on drop).
  - `pub async fn new_rows(tx, since: &FeedSnapshot) -> AppResult<Vec<FeedRow>>`: `SELECT * FROM mindmount_feed_rows($1::pg_snapshot)`.
  - `pub const FEED_ROWS_QUERY: &str`: the statement the function runs (with `$1` for `since` in the static form; with the two `%L` placeholders in the `EXECUTE` form, so the same text appears in the migration).
    - It also appears verbatim in the migration, and a test asserts that.
    - Comment line: "kept here because a SECURITY DEFINER function is not inlined: planning `SELECT * FROM mindmount_feed_rows($1)` shows only a function scan, so query_plans plans this text".
  - `pub const CATCH_UP_SQL: &str` and `pub async fn tenant_rows_between(conn, tenant, from: &FeedSnapshot, until: &FeedSnapshot, limit: usize) -> AppResult<CatchUp>`:
    - rows not visible in `from` and visible in `until`, under row-level security, through `changes_tenant_xid`;
    - `enum CatchUp { Rows(Vec<FeedRow>), StartOver }`: more than `limit` rows **read** gives `StartOver`.
- [ ] **Step 1: Write the failing tests** in `tests/it/feed/rows.rs`:
  - `new_rows_returns_rows_committed_between_two_snapshots`, including a check with no transaction in progress (an empty in-progress list);
  - `current_carrier_is_the_nodes_carrier_now_and_none_when_it_is_gone`;
  - `a_transaction_open_across_checks_is_read_once_when_it_commits`:
    - T1 inserts and stays open; T2 inserts and commits;
    - check 1 returns T2's row only; two more checks return nothing;
    - T1 commits; the next check returns T1's row (T1's change id < T2's); one more returns nothing;
  - `feed_rows_isolation`:
    - rows of tenants A and B come back each with its own tenant;
    - `PUBLIC` cannot execute the function;
    - an unparsable cursor fails at the `pg_snapshot` cast in Rust (`FeedSnapshot` validation), and never reaches the function;
    - the app role still reads no other tenant's `changes` without it;
  - `a_delete_row_with_its_node_gone_is_read_with_is_link_none`;
  - `an_unlink_row_is_a_link_row`;
  - `a_link_node_row_is_a_link_row`;
  - `catch_up_reads_one_tenant_between_two_snapshots`: no row from before `from`, and none after `until`;
  - `catch_up_answers_start_over_above_the_rows_read_limit`: rows of the same tenant outside the subscribed folders count too.
- [ ] **Step 2:** Run `cargo test -p mindmount-server --test it feed::rows::`. Expected: FAIL (no migration).
- [ ] **Step 3:** Write the migration as in spec Design §1: the column, both indexes, the function in the form Global Constraints chooses (static `UNION ALL` first), the revoke and the grant. Then write `feed::rows`.
- [ ] **Step 4:** Same command. Expected: PASS.
- [ ] **Step 5: Query plans.** In `tests/query_plans.rs`:
  - Add a guard over **all 32** `changes_p*` partitions. The existing guard only checks the tenant's own partition.
  - Plan `FEED_ROWS_QUERY` as the table owner, as it runs: as a generic plan in the static form, or with literals filled in for the `EXECUTE` form. It must show an index scan on `changes_xid` in every partition and no `Seq Scan`.
  - Plan `CATCH_UP_SQL` as the app role, custom and generic. It must use `changes_tenant_xid`, with no `Seq Scan`.
  - Assert that `FEED_ROWS_QUERY` appears in `migrations/0010_change_feed.sql`.
  - Run `cargo test -p mindmount-server --test query_plans`. Expected: PASS.
- [ ] **Step 6:** Commit: `feat(server): changes.xid and the feed's row reads`.

### Task 2: Wire types

**Files:**
- Create: `crates/mindmount-proto/src/feed.rs`.
- Modify: `lib.rs`, `wire.rs` (`routes::FEED = "/v1/feed"`).

**Interfaces:**
- Produces, all serde, with `#[serde(tag = "type", rename_all = "snake_case")]`:
  - `ServerMessage`:
    - `Hello { cursor: String, max_folders: u32, idle_secs: u32 }`;
    - `Lines { lines: Vec<Line> }`;
    - `Confirmed { folders: Vec<FsPath>, refused: Vec<Refused> }`;
    - `Cursor { cursor: String, age_ms: u32 }`;
    - `StartOver { cursor: String }`;
    - `GoingAway { reason: GoingAwayReason }`.
  - `MountMessage`:
    - `Subscribe { folders: Vec<FsPath>, cursor: String }`;
    - `Unsubscribe { folders: Vec<FsPath> }`.
  - `Line`, tagged on `kind`:
    - `Entry { path: FsPath, meta: EntryMeta }`;
    - `Gone { path: FsPath }`;
    - `Relist { folder: FsPath }`;
    - `Ended { folder: FsPath, reason: EndReason }`.
  - `Refused { path: FsPath, reason: RefuseReason }`.
  - The reason enums:
    - `RefuseReason { Link, OutsidePaths, Limit }`;
    - `EndReason { Link, AccessChanged }`;
    - `GoingAwayReason { Age, Drain, Token, Slow }`.
  - `pub mod close_code { NORMAL = 1000, GOING_AWAY = 1001, PROTOCOL = 1002, POLICY = 1008, TRY_AGAIN_LATER = 1013 }`.
- [ ] **Step 1:** Write a failing unit test, `feed_messages_have_the_spec_json`. It checks the exact JSON of one of each message, for example `{"type":"cursor","cursor":"10:12:10","age_ms":3}` and `{"kind":"gone","path":"/a/b"}`, and a round trip.
- [ ] **Step 2:** Run `cargo test -p mindmount-proto --lib feed`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Same command. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(proto): change feed messages`.

### Task 3: Hub and matching (pure, no database)

**Files:**
- Create: `crates/mindmount-server/src/feed/{hub,matching}.rs`, with unit tests in each file.

**Interfaces:**
- Consumes: Task 1 `FeedRow`.
- Produces:
  - `pub struct ConnectionId(u64)`.
  - `Hub`:
    - `register(conn, tenant, caller: Caller)`, called once per connection;
    - `subscribe(conn, &[FsPath])`;
    - `unsubscribe(conn, &[FsPath])`;
    - `drop_connection(conn)`;
    - `is_empty()`;
    - `subscribers(tenant, &FsPath) -> &[ConnectionId]`;
    - `caller(conn) -> &Caller`.
  - `pub fn match_rows(hub: &Hub, rows: &[FeedRow]) -> Matched`:
    - `Matched { per_tenant: HashMap<TenantId, TenantMatches> }`;
    - `TenantMatches`:
      - `endings: Vec<(ConnectionId, FsPath, EndReason)>`;
      - `relists: Vec<FsPath>`, the folders to relist after an access row or a row at the folder's own path;
      - `candidates: Vec<Candidate>`;
      - `access_changed: bool`;
    - `Candidate { path: FsPath, folder: FsPath, side: Side, row: RowCarriers }`:
      - `Side::{New, Old}`;
      - `RowCarriers` holds the row's carrier, its old carrier, and the node's current carrier when the node still exists. The `GET /v1/changes` rule (`store/history.rs:24-28`) needs all three.
  - Rows of tenants with no subscription are dropped here.
- [ ] **Step 1: Write the failing unit tests:**
  - `a_row_goes_to_its_parent_folder_and_old_parent`;
  - `an_ancestor_gets_its_child_only_for_create_delete_move_restore_link_unlink`: a `write` deep below gives nothing;
  - `one_child_per_folder_per_check`;
  - `a_link_row_ends_subscriptions_at_or_below_its_path_and_old_path`, for `link`, for `unlink` with no node, and for a moved link node;
  - `an_acl_row_ends_below_and_relists_parent_and_above`;
  - `a_policy_row_with_a_changed_carrier_does_the_same_and_one_without_does_nothing`;
  - `a_move_within_one_carrier_ends_nothing`;
  - `a_row_at_a_subscribed_folders_own_path_relists_it`;
  - `acl_policy_and_purge_rows_give_no_candidates`;
  - `rows_of_tenants_without_subscriptions_are_dropped`.
- [ ] **Step 2:** Run `cargo test -p mindmount-server --lib feed::`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Same command. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(server): feed hub and row matching`.

### Task 4: Batched stat, lines, the check task, settings and metrics

**Files:**
- Create: `feed/{lines,check}.rs`.
- Modify:
  - `store/stat.rs` (`stat_many`);
  - `config.rs` (`FeedConfig`);
  - `telemetry.rs`;
  - `app.rs` (start the task with the server, stop it at shutdown).
- Test: `tests/it/feed/lines.rs`, `tests/query_plans.rs`.
- The tests call `check::run_once` directly, with a hub filled in-process and no sockets.

**Interfaces:**
- Consumes: Task 1 `open_check`, `new_rows` and `tenant_rows_between`; Task 3 `Hub` and `match_rows`.
- Produces:
  - `pub struct PendingSubscribe { conn: ConnectionId, folders: Vec<FsPath>, cursor: FeedSnapshot }`.
  - `pub async fn run_once(state: &AppState, hub: &mut Hub, since: &FeedSnapshot, pending: Vec<PendingSubscribe>) -> AppResult<CheckOutcome>`:
    - it first registers each pending subscribe and runs its catch-up (`tenant_rows_between(cursor, since)`), whose lines go to that connection only;
    - then it runs the regular read from `since`;
    - on error nothing advances and no message is produced.
  - `CheckOutcome` has these fields:
    - `snapshot: FeedSnapshot`;
    - `taken_at: Instant`;
    - `lines: HashMap<ConnectionId, Vec<Line>>`;
    - `confirmed: Vec<(ConnectionId, Vec<FsPath>, Vec<Refused>)>`;
    - `start_overs: Vec<ConnectionId>`.
  - Readable carriers are computed in the check, once per (tenant, `Caller`) group with candidates. There is no cache; an `acl` row needs no extra step.
  - `pub fn collapse(lines: Vec<Line>, limit: usize) -> Vec<Line>`: more than 100 lines for one folder become `Relist`, counted after the filter.
  - Metrics in `telemetry.rs`:
    - `mindmount_feed_connections`;
    - `mindmount_feed_folders`;
    - `mindmount_feed_lines_total{kind}`;
    - `mindmount_feed_frames_total`;
    - `mindmount_feed_start_overs_total`;
    - `mindmount_feed_check_seconds` (histogram);
    - `mindmount_feed_rows_read_total`.
- [ ] **Step 1: Write the failing tests:**
  - `stat_many_answers_several_paths_in_one_batch`: a file, a link, an anchor, an unreadable anchor (shown as implicit), an implicit folder, a folder with only unreadable files (not found) and a missing path, all in one call. Single paths are covered by the existing stat tests, since `stat` now calls `stat_many`;
  - `write_create_delete_and_move_give_entry_and_gone_lines`;
  - `a_deep_create_and_last_delete_give_the_ancestor_its_implicit_child`;
  - `no_line_for_a_path_the_token_cannot_read_not_even_gone`, before and after a move into and out of a readable folder;
  - `token_paths_filter_lines`;
  - `a_grant_relists_above_and_ends_below`, with `access_changed`. A relist goes only to tokens whose stat shows the folder;
  - `a_revoke_ends_below`;
  - `removing_an_anchor_with_an_acl_does_the_same`;
  - `acl_policy_and_purge_rows_give_no_content_lines`;
  - `relist_counts_only_lines_that_passed_the_filter`;
  - `two_tokens_of_one_principal_get_their_own_lines`: an admin token and a non-admin token of one principal get different lines for an unreadable file;
  - `ten_connections_of_one_caller_cost_one_stat`, counted with `statements_of` in `tests/common`;
  - `a_change_between_the_cursor_and_the_subscribe_comes_in_the_catch_up_and_not_twice`;
  - `after_a_check_the_connection_has_no_tenant_set`: a plain query on the same pooled connection afterwards sees no tenant;
  - `FeedConfig` defaults and the `MINDMOUNT_FEED__*` env vars, in the existing `config.rs` test style.
- [ ] **Step 2:** Run `cargo test -p mindmount-server --test it feed::lines::`. Expected: FAIL.
- [ ] **Step 3:** Implement. Each tenant with candidates gets a `set_config` (transaction-local), then one `stat_many` per `Caller` group, inside the check's transaction.
- [ ] **Step 4:** Same command. Expected: PASS.
- [ ] **Step 5:** Add `stat_many`'s statement to `tests/query_plans.rs` (app role, custom and generic). Run `--test query_plans`, then the whole `it` binary.
- [ ] **Step 6:** Commit: `feat(server): feed check task builds lines under row-level security`.

### Task 5: The `GET /v1/feed` route and connections

**Files:**
- Create: `api/feed.rs`, `feed/connection.rs`.
- Modify:
  - `api/mod.rs`;
  - `app.rs`: a drain sends `going_away {drain}`, then 1001;
  - `openapi.rs`: document `GET /v1/feed` as a 101 upgrade;
  - `tests/openapi.rs`: `EXPECTED_PATHS` 22 → 23, `EXPECTED_OPERATIONS` 32 → 33;
  - `Cargo.toml`: axum's `ws` feature, and `tokio-tungstenite` as a dev-dependency.
- Test: `tests/it/feed/connection.rs`.

**Interfaces:**
- Consumes: Tasks 1–4.
- Produces the protocol of spec Design §2–§3:
  - `hello` carries the instance's last snapshot, or a fresh one when it has none (decision 12);
  - a subscribe goes into the next check's `pending` and is answered by its catch-up lines, then `confirmed`;
  - refusals are `link`, `outside_paths` and `limit`; an unreadable or missing folder is accepted;
  - every successful check sends `cursor {age_ms}` to every connection, as one serialized frame with shared bytes;
  - a failed check sends no `cursor`;
  - `start_over {cursor}`;
  - `going_away {age | drain | token | slow}`, with the close codes from Global Constraints;
  - the instance forgets its snapshot when the hub is empty.
- [ ] **Step 1: Write the failing tests:**
  - `hello_then_subscribe_then_confirmed_then_cursors`;
  - `a_change_between_the_cursor_and_confirmed_arrives_before_confirmed`;
  - `resume_on_the_other_instance_from_the_cursor_loses_nothing`: uses `TestApp::spawn_instance`, with an out-of-order commit in between;
  - `start_over_carries_a_fresh_cursor_above_the_rows_read_limit`;
  - `an_unparsable_cursor_is_start_over`;
  - `refusals_never_tell_existence`: an unreadable folder and a missing folder get the same answer;
  - `a_folder_under_a_link_is_refused_with_link`;
  - `limits_max_folders_and_max_connections_503`;
  - `a_full_send_queue_closes_with_1013`;
  - `the_token_exp_closes_with_1008` (JWT test app);
  - `the_age_limit_sends_going_away_age` (`connection_age_min_secs = connection_age_max_secs = 1`);
  - `a_drain_sends_going_away_drain_then_1001`;
  - `a_malformed_mount_message_closes_with_1002`;
  - `a_failed_check_sends_no_cursor`: fail only this instance's check, never the shared database. The test instance's `database_url` sets its own `application_name`; for 2 s the table owner runs `pg_cancel_backend` on that instance's backends whose query calls `mindmount_feed_rows`. No `cursor` arrives in that window, and cursors come again after it. No other test's instance is touched.
- [ ] **Step 2:** Run `cargo test -p mindmount-server --test it feed::connection::`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Same command. Expected: PASS. Then run the whole `it` binary and `--test openapi`.
- [ ] **Step 5:** Commit: `feat(server): GET /v1/feed websocket`.

### Task 6: Client

**Files:**
- Create: `crates/mindmount-client/src/feed.rs`.
- Modify: `lib.rs`; `Cargo.toml` (`tokio-tungstenite` with rustls and the same root store as reqwest 0.13).
- Test: a case in `crates/mindmount-server/tests/it/client.rs`.

**Interfaces:**
- Produces:
  - `pub struct FeedConnection`;
  - `pub async fn Client::open_feed(&self) -> Result<FeedConnection>`. It uses the same base URL and the same auth: `Auth::Bearer`, a token file read at connect, or the open-mode identity headers;
  - `FeedConnection::send(&mut self, MountMessage) -> Result<()>`;
  - `FeedConnection::next(&mut self) -> Option<Result<ServerMessage>>`;
  - `FeedConnection::close(self, code: u16)`.
- [ ] **Step 1:** Write a failing test, `the_client_opens_a_feed_and_gets_hello_with_each_auth_mode`.
- [ ] **Step 2:** Run it. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run it. Expected: PASS.
- [ ] **Step 5:** Run the CLI dependency check (AGENTS.md command). Expected: no `mindmount-server`, `sqlx` or `aws-sdk-s3`.
- [ ] **Step 6:** Commit: `feat(client): change feed connection`.

### Task 7: Mount feed state, the trust function and the line function (no network)

**Files:**
- Create: `crates/mindmount-mount/src/feed/{mod,state,trust,line_rule}.rs`, with unit tests in each file.
- Modify: `lib.rs` (`pub mod feed`).

**Interfaces:**
- Produces:
  - `RecordFacts { sent_at: Instant, is_link: bool, raced: bool }`. `raced` is true when a line covering the path arrived while its request was in flight.
  - `Held`, what the mount holds at a path:
    - `Nothing`;
    - `Absent`;
    - `Entry { node_id: Option<NodeId>, version: Option<Version>, kind: NodeKind, size: Option<i64> }`;
    - `ListedWithout`, a listing of the folder without the name.
  - `FolderFeed`:
    - `trust_cursor: String`;
    - `trust_cursor_at: Instant`;
    - `status: Requested | Confirmed { connection: u64 } | Refused`;
    - `last_use: Instant`.
  - `FeedState`:
    - `current: Option<ConnectionFeed>`;
    - `previous: Option<ConnectionFeed>`;
    - `ConnectionFeed { id: u64, last_cursor: Option<String>, last_snapshot_at: Option<Instant> }`, where `last_snapshot_at` = arrival − `age_ms`;
    - an LRU over folders.
    - A folder first used before any `hello` is subscribed once `hello` arrives, with `hello`'s cursor as its trust cursor. Answers sent before that are never trusted beyond 1 s.
  - `pub fn trust::is_valid(record: &RecordFacts, folder: Option<&FolderFeed>, feed: &FeedState, now: Instant) -> bool` is **the one** trust function. Its doc comment lists each condition and its reason (spec Design §5, "One trust check"):
    - the request was sent less than 1 s ago; or all of these hold:
      - the record is not a link;
      - the request was sent after `trust_cursor_at`;
      - the record is not `raced`;
      - the folder is confirmed on a connection whose `last_snapshot_at` is less than 1 s old. That is `current`, or `previous` during a reconnect.
  - `pub fn line_rule::decide(held: &Held, line: &Line) -> LineAction { Ignore, Apply, Drop }` is **the one** line function. Its doc comment gives the ordered list and the reason for "drop, don't replace": versions order one node only, and a rename-over save is a new node.
  - `FeedState` methods:
    - `subscribe_on_use(&mut self, folder, now) -> bool`: true when the folder must be sent;
    - `take_subscribes(&mut self) -> Vec<(String /*oldest trust cursor*/, Vec<FsPath>)>`;
    - `due_unsubscribes(&mut self, now) -> Vec<FsPath>`, for idle folders and the LRU;
    - `on_reconnect(&mut self, new_id) -> Vec<(String, Vec<FsPath>)>`: confirmed folders resubscribe from the last cursor; requested folders resubscribe from their own trust cursors, grouped;
    - `on_start_over(&mut self, cursor)`: resets every trust cursor.
- [ ] **Step 1: Write failing unit tests for the trust function**, one per condition:
  - `recent_answers_are_valid_without_a_feed`;
  - `a_link_entry_is_never_trusted_beyond_1s`;
  - `an_answer_sent_before_the_trust_cursor_is_not_trusted`;
  - `a_raced_answer_is_not_trusted`;
  - `trust_counts_from_the_snapshot_not_the_arrival`;
  - `a_new_connection_does_not_renew_trust_before_confirmation`;
  - `the_previous_connection_keeps_trust_for_1s`.
- [ ] **Step 2: Write failing unit tests for the line function:**
  - `a_matching_line_is_ignored`;
  - `an_older_or_equal_version_of_the_held_node_is_ignored`: an own save v6 acknowledged, then a v5 line;
  - `a_newer_version_of_the_held_node_is_applied`;
  - `a_line_for_a_path_with_no_record_is_applied`;
  - `a_line_for_another_node_drops_the_record`: the editor sequence;
  - `a_gone_where_an_entry_is_held_drops`;
  - `a_gone_for_an_implicit_child_drops`;
  - `an_entry_where_an_absence_or_a_listing_without_the_name_is_held_drops`.
- [ ] **Step 3: Write failing unit tests for the state:**
  - `the_first_use_records_the_trust_cursor`;
  - `a_use_before_hello_is_subscribed_with_hellos_cursor`;
  - `a_batch_carries_its_oldest_trust_cursor`;
  - `idle_folders_end_after_20s`;
  - `the_least_recently_used_folder_goes_past_max_folders`;
  - `start_over_resets_every_trust_cursor`.
  - The resubscribe rule is tested end to end in Task 8 only.
- [ ] **Step 4:** Run `cargo test -p mindmount-mount --lib feed::`. Expected: FAIL.
- [ ] **Step 5:** Implement.
- [ ] **Step 6:** Same command. Expected: PASS.
- [ ] **Step 7:** Commit: `feat(mount): feed state, trust rule and line rule`.

### Task 8: Mount wiring, the feed task, the kernel, and the mount docs

**Files:**
- Create: `feed/task.rs`.
- Modify:
  - `meta.rs`: `fresh_record` and `fresh_absent` call `trust::is_valid`; records of subscribed folders are not pruned at 120 s.
  - `core/recent_listings.rs`, and `core/prefetcher.rs:94,188` (the callers of `prefetch.rs` `is_fresh`): use the same function. A line drops its folder from the subtree snapshot.
  - `core/listings.rs`, `core/dir.rs`: keep a confirmed folder's listing and answer `readdir` from it; after a `relist`, list again at the next use.
  - `core/lookup.rs`, `core/mod.rs`:
    - subscribe on use: a lookup, `stat`, open, read or write subscribes the parent; a listing subscribes the folder; a path walk subscribes every folder on it; the subtree prefetch subscribes every folder it fetched;
    - record in-flight requests per path, a listing by its first page;
    - a line for a path, for its folder's listing, or for any folder above (`gone`, `relist`, `ended`) marks the answers in flight there `raced`.
  - `notify.rs`: `KernelNotifier::inval_entry(parent: Ino, name: &OsStr)`; `RecordingNotifier` records it.
  - `adapter.rs`: `inval_entry` over `fuser::Notifier`.
  - `status.rs`: the feed lines.
  - `runner.rs`: start the task.
  - Docs: the mount spec and the README "Mount" section:
    - remove the non-goal "Push notifications" (mount spec line 75) and the future-work line "Change notifications (long-poll on `changes.id`)";
    - update "Configuration", "Metadata", "Freshness across mounts" and "Status folder".
- Test: `crates/mindmount-mount/tests/it/feed.rs` (add `mod feed;`). The test server is the real one from `tests/common`.

**Interfaces:**
- Consumes: Task 6 `Client::open_feed`; Task 7.
- Produces these status lines:
  - `feed: connected|reconnecting|refused`;
  - `feed folders: N`;
  - `feed cursor age: N ms`;
  - `answers trusted by feed: N`;
  - `repeat requests in subscribed folders: N`.
- The feed task never holds a mount lock while it calls the kernel (spec Design §5, "Kernel").
- [ ] **Step 1: Write the failing tests:**
  - `a_subscribed_folder_answers_lookups_and_not_found_with_no_request_after_1s` (counted with `Remote::counts`);
  - `a_change_from_another_client_shows_within_1s_and_clears_the_kernel_entry`: `RecordingNotifier` sees `inval_entry` and `inval_inode`;
  - `readdir_of_a_confirmed_folder_sends_no_request`;
  - `relist_lists_once_at_next_use`;
  - `a_line_racing_a_stat_leaves_it_on_the_1s_rule`;
  - `a_line_racing_a_listing_page_leaves_the_listing_on_the_1s_rule`;
  - `a_gone_for_a_folder_above_races_answers_below`;
  - `a_line_drops_its_folder_from_the_subtree_snapshot`;
  - `own_saves_echo_without_requests`;
  - `own_delete_and_recreate_is_not_rolled_back`. This covers the wiring (in-flight marks, the listing, the kernel calls), beyond Task 7's unit rule;
  - `a_rename_over_line_arriving_late_never_rolls_back`;
  - `after_a_grant_the_mount_sees_the_file_within_1s`;
  - `ended_link_is_not_subscribed_again_until_its_use_starts_afresh`;
  - `ended_access_changed_drops_and_resubscribes_on_use`;
  - `losing_the_feed_falls_back_to_the_1s_rule`;
  - `a_malformed_server_message_closes_with_1002_and_reconnects` (a fake server through a test listener in the test file);
  - `reconnect_resubscribes_and_loses_nothing`;
  - `requested_folders_resubscribe_from_their_own_trust_cursor`;
  - `going_away_age_reconnects_at_once_and_drain_after_a_random_delay`;
  - `reconnect_backoff_grows_from_1s_to_30s` (with tokio's paused time);
  - `a_refused_feed_keeps_the_1s_rule` (server `max_connections = 0`);
  - `status_shows_the_feed_lines`.
- [ ] **Step 2:** Run `cargo test -p mindmount-mount --test it feed::`. Expected: FAIL.
- [ ] **Step 3:** Implement, and update the mount docs.
- [ ] **Step 4:** Same command. Expected: PASS.
- [ ] **Step 5:** Run the whole mount `it` binary. The existing freshness tests (`lookup`, `folder_prefetch`, `prefetch`) must still pass unchanged.
- [ ] **Step 6:** Commit: `feat(mount): answer subscribed folders from the cache through the change feed`.

### Task 9: e2e tests

**Files:**
- Modify:
  - `docker/mount-e2e/docker-compose.yaml`: a `control` volume shared by the `runner` and the host (a bind mount under the run's temp directory);
  - `docker/mount-e2e/run.sh`: the host-side control loop (Global Constraints), started before pytest and stopped after it;
  - `docker/mount-e2e/tests/test_two_mounts.py`, with a `server_control(action)` helper that writes the request and waits for the done file.

Every test asserts that mount A's feed is in use: its status shows `feed: connected` and `answers trusted by feed` > 0. Without that, the test would pass on today's 1 s rule.

"No answer older than 1 s" is measured like this:
- mount B writes a counter file, `<n> <time>`, every 100 ms;
- mount A reads it in a loop;
- A's value never lags B's latest write by more than 1.1 s.

- [ ] **Step 1: Write the failing tests** (against the Task 8 build). Mount A goes through toxiproxy:
  - `test_a_polling_loop_sees_the_other_mounts_file_within_1s` (`while [ ! -f done ]`);
  - `test_a_folder_quiet_for_60s_shows_a_change_within_1s`;
  - `test_a_read_then_write_script_has_no_refused_save`: zero refused saves in `/.mindmount/errors`. One writer runs after B's hand-off, so the expected count is zero;
  - `test_a_drained_server_loses_no_change`: `server_control("sigterm")`, then `server_control("start")`; every counter value arrives, and the lag never exceeds 1.1 s;
  - `test_a_killed_server_loses_no_change` (`server_control("sigkill")`, then `start`);
  - `test_a_cut_connection_loses_no_change`: a toxiproxy `timeout` toxic on mount A's proxy, so the connection is cut with no close.
- [ ] **Step 2:** Run `docker/mount-e2e/run.sh -k two_mounts`. Expected: PASS.
- [ ] **Step 3:** Commit: `test(mount-e2e): change feed across two mounts, drains, kills and cuts`.

### Task 10: Benchmark gates, the report, and the runs

**Files:**
- Modify:
  - `crates/mindmount-server/tests/bench.rs`: a new ignored test, `feed_check_cost`;
  - `docker/mount-bench/suite/{metrics,report,compare}.mjs`, `README.md`.

**Server gates** (local Postgres):
- **Subscriptions:** the hub is filled in-process. One subscribed folder per tenant, each with its own `Caller`. No sockets, except in the fan-out case.
- **No changes:** the median check is ≤ 2 ms at 1, 1,000 and 10,000 tenants with a subscription.
- **Long transaction:**
  - one transaction stays open across 100 checks;
  - 50 tenants **with no subscription** write 1,000 rows a second, as direct inserts between checks;
  - the median check is ≤ 2 ms. Their rows are read and dropped, and nothing is rescanned.
- **1,000 changes a second:**
  - 250 rows are inserted between checks, spread over 100 subscribed tenants with distinct callers, in their subscribed folders;
  - so about 100 `stat_many` groups really run;
  - the median check is ≤ 20 ms.
- **Fan-out:** report the cursor fan-out time for 1,000 real connections of one tenant.
- **Index cost:** report the write cost of the extra index, from the existing write targets, before and after, in one line.

- [ ] **Step 1:** Write `feed_check_cost` with the gates above, each printed PASS or FAIL. Run `cargo test --release -p mindmount-server --test bench -- --ignored --nocapture feed_check_cost`, alone. Expected: every gate PASS. If a gate fails, try the other SQL form from Global Constraints and record which form passed.
- [ ] **Step 2:** In `metrics.mjs` and `report.mjs`, add per step:
  - answers trusted by feed;
  - repeat requests in subscribed folders (the 1% goal);
  - folders subscribed;
  - feed frames per second;
  - checks per second;
  - feed statements per second;
  - rows read per check;
  - ms per check (median and p99);
  - `relist` lines.
- [ ] **Step 3:** Run the same set as Task 0: `run.sh --profile local`, then `--profile cloud-like`, each alone, with the cap and fallback. Then run `run.sh compare` on matching pairs against Task 0. **Never the remote-mount profile.** Tell the team lead which set ran.
- [ ] **Step 4:** Commit: `test(bench): change feed cost gates and report`.

### Task 11: Server docs and the final checks

**Files:**
- Modify: the server spec (`docs/specs/2026-10-23-mindmount-server-design.md`). Add:
  - `GET /v1/feed`;
  - `changes.xid` and its two indexes;
  - `mindmount_feed_rows` and its security posture;
  - the hub;
  - the settings;
  - the metrics.
- If the SQL form changed in Task 10, update the change feed spec's Design §1 too.

- [ ] **Step 1:** Update the docs above.
- [ ] **Step 2: Final checks,** once each, alone:
  - `cargo fmt --all --check`;
  - `cargo clippy --all-targets -- -D warnings`;
  - `cargo test --workspace`;
  - the CLI dependency check;
  - the full `docker/mount-e2e/run.sh`. Leave `docker/mount-e2e/known-pjdfstest-failures.txt` unchanged, or update it with a reason.
- [ ] **Step 3:** Commit: `docs: change feed in the server spec`.
