# Change feed: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** While a folder is subscribed on the mount's change feed, the mount answers lookups, `stat`s, listings and "not found" from its cache with no request, and another mount's change still shows within about 1 s.

**Architecture:**
- **Database:** migration `0010` adds `changes.xid` (`xid8`), two partitioned indexes, and one `SECURITY DEFINER` function, `mindmount_feed_rows(since)`. The function returns routing columns of the rows that became visible since a snapshot, for every tenant.
- **Server:** a new `feed` module.
  - An in-memory hub (tenant → folder path → connections).
  - One check task per instance: every 250 ms, in one read-only `REPEATABLE READ` transaction, it reads new rows through the function, matches them in memory, filters and stats them under each tenant's row-level security, and sends `lines` and a `cursor`.
  - The `GET /v1/feed` websocket route runs each connection.
- **Proto and client:** message types in `mindmount-proto::feed`; a websocket client in `mindmount-client::feed`.
- **Mount:**
  - A feed task holds the connection and the feed state.
  - One trust function decides when a record is valid beyond 1 s.
  - One line function decides ignore, apply or drop.
  - The kernel is told through `inval_entry` and `inval_inode`.

**Tech Stack:** Rust 2024, axum 0.8 with its `ws` feature, `tokio-tungstenite` (client), sqlx on Postgres 17 (`xid8`, `pg_snapshot`), fuser, testcontainers via `mindmount-testkit`, pytest in `docker/mount-e2e/`, Node in `docker/mount-bench/`.

**Spec:** `docs/specs/2026-11-16-change-feed.md` (issue #59; the owner's decisions are in its comments and the spec's status line). Read it with this plan: "decision N" and "Design §N" refer to it.
- Background: the mount spec `docs/specs/2026-10-24-mindmount-mount-design.md` ("Metadata", "Freshness across mounts", "Status folder"); the several-server-copies spec `docs/specs/2026-11-12-several-server-copies.md`.
- Repo rules: `AGENTS.md`. Terms: `docs/glossary.md`, which already has change feed, feed cursor, feed line and folder subscription.
- Branch: `feat/change-feed` (worktree `.worktrees/change-feed`), on main at 6e3d68e.

## Global Constraints

- **One build, test or benchmark run at a time across all agents** (2 vCPU). Run long commands with `run_in_background` and wait for the completion notice, or use `kill -0 <pid>`. Never `until ! pgrep -f …`. A benchmark run is alone on the box. If a build stalls in sccache, set `RUSTC_WRAPPER=` empty.
- **Test ladder** (AGENTS.md "How to test"):
  - first, `cargo test --workspace --lib --bins`;
  - while building, filtered tests (`cargo test -p <crate> --test it feed::`);
  - once per task, the whole `it` binary of each changed crate;
  - in each task that changes SQL, `cargo test -p mindmount-server --test query_plans`;
  - once, in the last task: `cargo test --workspace`, fmt, clippy, the CLI dependency check, and `docker/mount-e2e/run.sh`.
  - This is a Linux host: no `linux-check.sh`.
- **TDD:** each behaviour starts with a test that fails on an assertion.
- **No compat code** (owner): no switch that turns the feed off in the mount, no old-behaviour path, no backfill. `feed.max_connections = 0` refuses every feed on the same code path.
- **Exact values from the spec:**
  - check interval 250 ms; trust window 1 s, counted from the cursor's snapshot (arrival − `age_ms`);
  - `max_folders` 2,000; `idle_secs` 20; `max_connections` 10,000 per instance;
  - connection age random in 10–15 minutes;
  - catch-up limit 10,000 rows **read**;
  - send queue 1,000 messages; collapse above 100 lines per folder per check (counted after the filter);
  - mount reconnect: a random 0–1 s delay after a drain or a lost connection, none after `going_away {age}`, then exponential backoff 1 s → 30 s;
  - close codes: 1000 unmount, 1001 going away, 1002 protocol error, 1008 token expired, 1013 queue full;
  - `503 unavailable` when draining or at the connection cap.
- **Security** (owner-approved, spec "Reading across tenants" and "Security posture"):
  - `mindmount_feed_rows` is the only way past row-level security, and returns routing columns only;
  - `SET search_path = pg_catalog, pg_temp`; schema-qualified names; owned by the migration role;
  - `REVOKE ALL … FROM PUBLIC`, then `GRANT EXECUTE … TO mindmount_app`;
  - every line's content and access filter run under the subscriber's row-level security (`set_config('mindmount.tenant', …, true)`, transaction-local only).
- **The read is PgQ's exact form:** `xid >= pg_snapshot_xmax(S1) OR xid IN (SELECT pg_snapshot_xip(S1))`, never `>= xmin` (no rescan for long transactions). The catch-up uses the same form, under row-level security.
- **Benchmarks:** never the remote-mount profile (owner's standing rule). Cloud-like and local only.
- **Words:** glossary terms or plain English; never item codes. "Server instance" or "instance", never "pod".
- **Git:**
  - commit messages are `type(scope): what changed`, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`;
  - stage by explicit path; never `git add -A` or a bare `git stash`;
  - do not push.
- **Mount rules (AGENTS.md):**
  - core tests go in `crates/mindmount-mount/tests/it/`;
  - e2e tests go in `docker/mount-e2e/tests/`;
  - the mount spec and the README "Mount" section are updated.
- **Known flake:** "test environment did not start". Rerun that test alone, note it, and go on.
- **Decisions this plan made where the spec left room:**
  - The server code lives in `crates/mindmount-server/src/feed/` with these modules:
    - `rows` (SQL);
    - `hub` (subscriptions);
    - `matching` (rows → paths, pure);
    - `lines` (filter and stat);
    - `check` (the task);
    - `connection` (one websocket);
  - and in `api/feed.rs` (the route).
  - Mount code lives in `crates/mindmount-mount/src/feed/` with these modules:
    - `state` (per-folder state, cursors, LRU);
    - `trust` (the one trust function);
    - `line_rule` (the one line function);
    - `task` (connection loop).
  - Server settings go in a new `FeedConfig` at `Config::feed`. The keys are `max_connections`, `max_folders`, `check_interval_ms`, `idle_secs`, and the env vars are `MINDMOUNT_FEED__…`, as `JobsConfig` does.
  - The batched stat for lines reuses `store::node::nodes_at_paths_sql()` and the stat access code (`store/stat.rs`). It does not add a second stat.
  - The check holds one pooled connection for the length of a check, not between checks.
  - Server tests drive the websocket with `tokio-tungstenite` as a dev-dependency of `mindmount-server`.

## Review Focus

1. **A rename-over save by another mount while this mount reads.** B saves N2 then N3 by write-then-rename. A's stat answers N3 before the N2 line arrives. A must never show N2 again. Task 7: `a_line_for_another_node_drops_the_record`.
2. **A long transaction held open across many checks.** No row is lost, no row is sent twice, and a no-change check stays cheap. Task 1: `a_transaction_open_across_checks_is_read_once_when_it_commits`; Task 9: the bench case.
3. **A grant under a subscribed folder.** A mount holding "not found" there sees the newly readable file within 1 s. Task 4: `a_grant_relists_above_and_ends_below`.
4. **A reconnect while some folders are only requested, not confirmed.** Their catch-up runs from their own trust cursor, so no change in between is lost. Task 8: `requested_folders_resubscribe_from_their_own_trust_cursor`.
5. **A slow check.** When a check takes longer than the interval, trust lapses by the snapshot's age, not by the arrival time. Task 7: `trust_counts_from_the_snapshot_not_the_arrival`.

## File Structure

| File | Responsibility |
|---|---|
| `migrations/0010_change_feed.sql` (new) | `changes.xid`, `changes_xid`, `changes_tenant_xid`, `mindmount_feed_rows` |
| `crates/mindmount-proto/src/feed.rs` (new), `wire.rs` | message and line types; `routes::FEED = "/v1/feed"` |
| `crates/mindmount-server/src/feed/{mod,rows,hub,matching,lines,check,connection}.rs` (new) | the server side (Design §3) |
| `crates/mindmount-server/src/api/feed.rs` (new), `api/mod.rs`, `app.rs`, `config.rs`, `telemetry.rs` | route, drain hook, `FeedConfig`, metrics |
| `crates/mindmount-client/src/feed.rs` (new) | websocket client |
| `crates/mindmount-mount/src/feed/{mod,state,trust,line_rule,task}.rs` (new) | the mount side (Design §5) |
| `crates/mindmount-mount/src/{meta.rs,prefetch.rs,notify.rs,adapter.rs,status.rs}`, `core/{mod,recent_listings,listings,lookup,dir}.rs` | trust check, listings kept, kernel calls, status lines |
| `crates/mindmount-server/tests/it/feed/*.rs`, `tests/query_plans.rs`, `tests/bench.rs` | server tests and gates |
| `crates/mindmount-mount/tests/it/feed.rs` | mount core tests |
| `docker/mount-e2e/tests/test_two_mounts.py`, `docker/mount-bench/suite/{metrics,report}.mjs` | e2e and benchmark report |

---

### Task 0: Baseline benchmark (no code change)

- [ ] **Step 1:** On this branch before any code (main at 6e3d68e plus docs), run `docker/mount-bench/run.sh` for the `npm` and `git` groups, local and cloud-like profiles. Run it alone on the box, in the background. Keep the result directory path.
- [ ] **Step 2:** Write the per-step wall time and requests per route to `target/bench/change-feed-baseline.md` (git-ignored), with the run's path. This is "the latest run" the final report compares against.

### Task 1: Migration, the check read and the catch-up read

**Files:** Create `migrations/0010_change_feed.sql`, `crates/mindmount-server/src/feed/{mod,rows}.rs`. Modify `src/lib.rs`, `tests/query_plans.rs`. Test `tests/it/feed/{mod,rows}.rs` (add `mod feed;` to `tests/it/main.rs`).

**Interfaces:**
- Produces:
  - `pub struct FeedSnapshot(String)`: a `pg_snapshot` as text, validated by a cast. It has `fn as_str(&self) -> &str`.
  - `pub struct FeedRow { tenant: TenantId, xid: i64, op: ChangeOp, path: FsPath, old_path: Option<FsPath>, node_id: NodeId, carrier: CarrierId, old_carrier: Option<CarrierId>, is_link: bool }`. Store `xid8` as text, or cast it with `::text::bigint`; the plan does not need arithmetic on it.
  - `pub const FEED_ROWS_SQL: &str`: the function's statement, also asserted to appear verbatim in the migration.
  - `pub async fn open_check(conn) -> AppResult<(Transaction, FeedSnapshot)>`: `BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY; SELECT pg_current_snapshot()`, as one simple query, like `db.rs` `tenant_scope_sql`.
  - `pub async fn new_rows(tx, since: &FeedSnapshot) -> AppResult<Vec<FeedRow>>`: calls `mindmount_feed_rows`.
  - `pub async fn tenant_rows_since(tx, tenant, since, limit: usize) -> AppResult<CatchUp>`. It runs under row-level security and uses `changes_tenant_xid`. `enum CatchUp { Rows(Vec<FeedRow>), StartOver }`: more than `limit` rows **read** gives `StartOver`.
- [ ] **Step 1:** Write the failing tests in `tests/it/feed/rows.rs`:
  - `new_rows_returns_rows_committed_between_two_snapshots`;
  - `a_transaction_open_across_checks_is_read_once_when_it_commits`: T1 inserts and stays open; T2 inserts and commits. Check 1 returns T2's row only. Two more checks return nothing. T1 commits; the next check returns T1's row (T1's change id < T2's). One more check returns nothing.
  - `feed_rows_isolation`: rows in tenants A and B; each row comes back with its own tenant; a plain `SELECT … FROM changes` on the same connection afterwards sees none (no tenant set); `PUBLIC` cannot execute the function; the app role still reads no other tenant's `changes` without it.
  - `catch_up_reads_one_tenant_and_answers_start_over_above_the_limit`.
  - `is_link_is_true_for_a_link_node`.
- [ ] **Step 2:** Run `cargo test -p mindmount-server --test it feed::rows::`. Expected: FAIL (no migration).
- [ ] **Step 3:** Write the migration exactly as in spec Design §1 (the column, both indexes, the function, the revoke and the grant), then `feed::rows`.
- [ ] **Step 4:** Run the same command. Expected: PASS.
- [ ] **Step 5:** In `tests/query_plans.rs`, plan `FEED_ROWS_SQL` (as the table owner, through the function's text with `$1` for `since`) and the catch-up query (as the app role). Both get the custom and the generic plan. Assert an index scan on `changes_xid` and on `changes_tenant_xid` respectively, and no `Seq Scan`. Assert that `FEED_ROWS_SQL` appears in `migrations/0010_change_feed.sql`. Run `cargo test -p mindmount-server --test query_plans`. Expected: PASS.
- [ ] **Step 6:** Commit: `feat(server): changes.xid and the feed's row reads`.

### Task 2: Wire types

**Files:** Create `crates/mindmount-proto/src/feed.rs`. Modify `lib.rs`, `wire.rs` (`routes::FEED`).

**Interfaces:**
- Produces, all serde, `#[serde(tag = "type", rename_all = "snake_case")]`:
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
  - `RefuseReason { Link, OutsidePaths, Limit }`.
  - `EndReason { Link, AccessChanged }`.
  - `GoingAwayReason { Age, Drain, Token, Slow }`.
  - `pub mod close_code { NORMAL=1000, GOING_AWAY=1001, PROTOCOL=1002, POLICY=1008, TRY_AGAIN_LATER=1013 }`.
- [ ] **Step 1:** Write a failing unit test `feed_messages_have_the_spec_json`. It checks exact JSON for one of each, for example `{"type":"cursor","cursor":"10:12:10","age_ms":3}` and `{"kind":"gone","path":"/a/b"}`, and checks the round trip.
- [ ] **Step 2:** Run `cargo test -p mindmount-proto --lib feed`. Expected: FAIL. **Step 3:** Implement. **Step 4:** Expected: PASS.
- [ ] **Step 5:** Commit: `feat(proto): change feed messages`.

### Task 3: Hub and matching (pure, no database)

**Files:** Create `crates/mindmount-server/src/feed/{hub,matching}.rs` (unit tests in-file).

**Interfaces:**
- Produces:
  - `pub struct ConnectionId(u64)`.
  - `Hub`:
    - `subscribe(tenant, conn, &[FsPath])`;
    - `unsubscribe(tenant, conn, &[FsPath])`;
    - `drop_connection(conn)`;
    - `tenants(&self) -> impl Iterator<Item = TenantId>`;
    - `is_empty`;
    - `subscribers(tenant, &FsPath) -> &[ConnectionId]`.
  - `pub fn match_rows(hub: &Hub, rows: &[FeedRow]) -> Matched`. `Matched { per_tenant: HashMap<TenantId, TenantMatches> }` and `TenantMatches { endings: Vec<(ConnectionId, FsPath, EndReason)>, relists: Vec<(FsPath /*folder*/, Option<CarrierId> /*filter carrier*/)>, paths: Vec<Candidate> }`. `Candidate { path: FsPath, folder: FsPath, row_carriers: RowCarriers }` carries what the decision 6 filter needs.
  - Rows of tenants not in the hub are dropped here.
- [ ] **Step 1:** Write failing unit tests:
  - `a_row_goes_to_its_parent_folder_and_old_parent`;
  - `an_ancestor_gets_its_child_only_for_create_delete_move_restore_link_unlink` (a `write` deep below gives nothing);
  - `one_child_per_folder_per_check`;
  - `a_link_node_row_ends_subscriptions_at_or_below_path_and_old_path`;
  - `an_acl_row_ends_below_and_relists_parent_and_above`;
  - `a_policy_row_with_a_changed_carrier_does_the_same_and_one_without_does_nothing`;
  - `a_move_within_one_carrier_ends_nothing`;
  - `a_row_at_a_subscribed_folders_own_path_relists_it`;
  - `rows_of_tenants_without_subscriptions_are_dropped`.
- [ ] **Step 2:** Run `cargo test -p mindmount-server --lib feed::`. Expected: FAIL. **Step 3:** Implement. **Step 4:** Expected: PASS.
- [ ] **Step 5:** Commit: `feat(server): feed hub and row matching`.

### Task 4: Lines, the check task, settings and metrics

**Files:** Create `feed/{lines,check}.rs`. Modify `config.rs` (`FeedConfig`), `telemetry.rs`, `app.rs` (start the task with the server, stop it at shutdown). Test `tests/it/feed/lines.rs`. The tests drive `check::run_once` directly, with a hub filled in-process and no sockets.

**Interfaces:**
- Consumes: Task 1 `open_check` and `new_rows`; Task 3 `match_rows`.
- Produces:
  - `pub struct CheckOutcome { snapshot: FeedSnapshot, age: Duration, per_connection: HashMap<ConnectionId, Vec<Line>> }`.
  - `pub async fn run_once(state: &AppState, hub: &Hub, since: &FeedSnapshot) -> AppResult<CheckOutcome>`. On error, nothing advances.
  - `pub fn collapse(lines: Vec<Line>, limit: usize) -> Vec<Line>` turns more than 100 lines for one folder into `Relist`. The count is taken after the filter.
  - Metrics, in `telemetry.rs`:
    - `mindmount_feed_connections`;
    - `mindmount_feed_folders`;
    - `mindmount_feed_lines_total{kind}`;
    - `mindmount_feed_frames_total`;
    - `mindmount_feed_start_overs_total`;
    - `mindmount_feed_check_seconds` (histogram);
    - `mindmount_feed_rows_read_total`.
- [ ] **Step 1:** Write failing tests:
  - `write_create_delete_and_move_give_entry_and_gone_lines`;
  - `a_deep_create_and_last_delete_give_the_ancestor_its_implicit_child`;
  - `no_line_for_a_path_the_token_cannot_read_not_even_gone`, before and after a move into or out of a readable folder;
  - `token_paths_filter_lines`;
  - `a_grant_relists_above_and_ends_below` (`access_changed`);
  - `a_revoke_ends_below`;
  - `removing_an_anchor_with_an_acl_does_the_same`;
  - `relist_counts_only_lines_that_passed_the_filter`;
  - `entry_lines_carry_the_stat_answer` (equal to `GET /v1/stat` for the same token);
  - `ten_connections_of_one_principal_cost_one_stat`, counted with `statements_of` (`tests/common`).
  - `FeedConfig` defaults and the `MINDMOUNT_FEED__*` env vars, in the existing `config.rs` test style.
- [ ] **Step 2:** Run `cargo test -p mindmount-server --test it feed::lines::`. Expected: FAIL. **Step 3:** Implement. Each tenant with matches gets `set_config` (transaction-local) and one batched stat per (principal, token paths) group, inside the check's transaction. **Step 4:** Expected: PASS. Then run `--test query_plans`, then the whole `it` binary.
- [ ] **Step 5:** Commit: `feat(server): feed check task builds lines under row-level security`.

### Task 5: The `GET /v1/feed` route and connections

**Files:** Create `api/feed.rs`, `feed/connection.rs`. Modify `api/mod.rs`, `app.rs` (drain sends `going_away {drain}` then 1001), `Cargo.toml` (axum `ws`; `tokio-tungstenite` dev-dependency). Test `tests/it/feed/connection.rs`.

**Interfaces:**
- Consumes: Tasks 1–4.
- Produces the protocol in spec Design §2–§3:
  - `hello` with the instance's last snapshot, or a fresh one when it has none (decision 12);
  - subscribe, then the catch-up inside the check task, then `lines`, then `confirmed`;
  - refusals `link`, `outside_paths` and `limit`. An unreadable or missing folder is accepted (decision 6).
  - On every successful check, `cursor { age_ms }` goes to every connection: one serialized frame, shared bytes. A failed check sends no `cursor`.
  - `start_over { cursor }`;
  - `going_away { age | drain | token | slow }`, with the close codes from Global Constraints.
  - The instance forgets its snapshot when the hub becomes empty.
- [ ] **Step 1:** Write failing tests:
  - `hello_then_subscribe_then_confirmed_then_cursors`;
  - `a_change_between_the_cursor_and_confirmed_arrives_before_confirmed`;
  - `resume_on_the_other_instance_from_the_cursor_loses_nothing`, with `TestApp::spawn_instance` and an out-of-order commit between;
  - `start_over_carries_a_fresh_cursor_above_the_rows_read_limit`;
  - `an_unparsable_cursor_is_start_over`;
  - `refusals_never_tell_existence` (an unreadable folder and a missing folder get the same answer);
  - `a_folder_under_a_link_is_refused_with_link`;
  - `limits_max_folders_and_max_connections_503`;
  - `a_full_send_queue_closes_with_1013`;
  - `the_token_exp_closes_with_1008` (JWT test app);
  - `the_age_limit_sends_going_away_age` (the age set short through a test-only config value);
  - `a_drain_sends_going_away_drain_then_1001`;
  - `a_failed_check_sends_no_cursor`.
- [ ] **Step 2:** Run `cargo test -p mindmount-server --test it feed::connection::`. Expected: FAIL. **Step 3:** Implement. **Step 4:** Expected: PASS. Run the whole `it` binary and `--test openapi`, since the route needs no OpenAPI body but the route list test may count it.
- [ ] **Step 5:** Commit: `feat(server): GET /v1/feed websocket`.

### Task 6: Client

**Files:** Create `crates/mindmount-client/src/feed.rs`. Modify `lib.rs`, `Cargo.toml` (`tokio-tungstenite` with rustls and the same root store as reqwest 0.13). Test: a case in `crates/mindmount-server/tests/it/client.rs`.

**Interfaces:**
- Produces:
  - `pub struct FeedConnection`;
  - `pub async fn Client::open_feed(&self) -> Result<FeedConnection>`: the same base URL, and the same auth (`Auth::Bearer`, token file read at connect, or open-mode identity headers);
  - `FeedConnection::send(&mut self, MountMessage) -> Result<()>`;
  - `FeedConnection::next(&mut self) -> Option<Result<ServerMessage>>`;
  - `FeedConnection::close(self, code: u16)`.
- [ ] **Step 1:** Write a failing test `the_client_opens_a_feed_and_gets_hello_with_each_auth_mode`. **Step 2:** FAIL. **Step 3:** Implement. **Step 4:** PASS.
- [ ] **Step 5:** Run the CLI dependency check (AGENTS.md command). Expected: no `mindmount-server`, `sqlx` or `aws-sdk-s3`.
- [ ] **Step 6:** Commit: `feat(client): change feed connection`.

### Task 7: Mount feed state, the trust function and the line function (no network)

**Files:** Create `crates/mindmount-mount/src/feed/{mod,state,trust,line_rule}.rs` (unit tests in-file).

**Interfaces:**
- Produces:
  - `FeedState`:
    - per folder `FolderFeed { trust_cursor: String, trust_cursor_at: Instant, status: Requested | Confirmed { connection: u64 } | Refused, last_use: Instant }`;
    - `last_cursor: Option<(String, Instant /*snapshot time = arrival − age*/, u64 /*connection*/)>`;
    - `previous_connection_last_snapshot: Option<Instant>`;
    - an LRU over folders.
  - `pub fn trust::is_valid(record: &RecordFacts, folder: Option<&FolderFeed>, feed: &FeedState, now: Instant) -> bool`. This is the **one** trust function. Its doc comment lists each condition and its reason (spec Design §5 "One trust check"):
    - the request was sent less than 1 s ago; or all of these:
    - the record is not a link;
    - the request was sent after `trust_cursor_at`;
    - no line raced the request (`RecordFacts::raced`);
    - the folder is confirmed on a connection whose last snapshot is less than 1 s old (the current connection or, during a reconnect, the previous one).
  - `pub fn line_rule::decide(held: Held, line: &Line) -> LineAction { Ignore, Apply, Drop }`. This is the **one** line function. Its doc comment gives the ordered list and the reason for "drop, don't replace": versions order one node only, and a rename-over save is a new node.
  - `FeedState::subscribe_on_use(&mut self, folder, now) -> bool` (true when it must be sent).
  - `FeedState::due_unsubscribes(now) -> Vec<FsPath>`, for idle and LRU.
  - `FeedState::on_reconnect(&mut self) -> Vec<(String /*cursor*/, Vec<FsPath>)>`: confirmed folders from the last cursor; requested folders grouped by their own oldest trust cursor.
  - `FeedState::on_start_over(&mut self, cursor)`: resets every trust cursor.
- [ ] **Step 1:** Write failing unit tests, one per trust condition:
  - `recent_answers_are_valid_without_a_feed`;
  - `a_link_entry_is_never_trusted_beyond_1s`;
  - `an_answer_sent_before_the_trust_cursor_is_not_trusted`;
  - `a_raced_answer_is_not_trusted`;
  - `trust_counts_from_the_snapshot_not_the_arrival`;
  - `a_new_connection_does_not_renew_trust_before_confirmation`;
  - `the_previous_connection_keeps_trust_for_1s`.
- [ ] **Step 2:** Also write failing unit tests for the line rule:
  - `a_matching_line_is_ignored`;
  - `an_older_or_equal_version_of_the_held_node_is_ignored`, covering "own save v6 acknowledged, then a v5 line";
  - `a_newer_version_of_the_held_node_is_applied`;
  - `a_line_for_a_path_with_no_record_is_applied`;
  - `a_line_for_another_node_drops_the_record`: the editor sequence B saves N2, the check stats N2, B saves N3, A's stat answers N3, then the N2 line → `Drop`;
  - `a_gone_where_an_entry_is_held_drops`;
  - `a_gone_for_an_implicit_child_drops`.
- [ ] **Step 3:** Also write failing unit tests for the state:
  - `the_first_use_records_the_trust_cursor`;
  - `a_batch_carries_its_oldest_trust_cursor`;
  - `idle_folders_end_after_20s`;
  - `the_least_recently_used_folder_goes_past_max_folders`;
  - `requested_folders_resubscribe_from_their_own_trust_cursor`;
  - `start_over_resets_every_trust_cursor`.
- [ ] **Step 4:** Run `cargo test -p mindmount-mount --lib feed::`. Expected: FAIL. **Step 5:** Implement. **Step 6:** Expected: PASS.
- [ ] **Step 7:** Commit: `feat(mount): feed state, trust rule and line rule`.

### Task 8: Mount wiring, the feed task and the kernel

**Files:** Create `feed/task.rs`.

**Modify:**
- `meta.rs`: `fresh_record` and `fresh_absent` call `trust::is_valid`, and subscribed records are not pruned at 120 s.
- `core/recent_listings.rs`, `prefetch.rs:120`: use the same function.
- `core/listings.rs`, `core/dir.rs`: keep a confirmed folder's listing, answer `readdir` from it, and relist at next use after a `relist`.
- `core/lookup.rs`, `core/mod.rs`: subscribe on use (lookup, `stat`, open, read and write subscribe the parent; a listing subscribes the folder; a path walk subscribes every folder; the subtree prefetch subscribes every folder it fetched). Record in-flight requests per path for the race guard.
- `notify.rs`: `KernelNotifier::inval_entry(parent: Ino, name: &OsStr)`, and `RecordingNotifier` records it.
- `adapter.rs`: implement `inval_entry` over `fuser::Notifier`.
- `status.rs`: the feed lines of the status file.
- `runner.rs`: start the task.

Test `crates/mindmount-mount/tests/it/feed.rs` (add `mod feed;`). The test server is the real one from `tests/common`.

**Interfaces:**
- Consumes: Task 6 `Client::open_feed`; Task 7.
- Produces the status lines `feed: connected|reconnecting|refused`, `feed folders: N`, `feed cursor age: N ms`, `answers trusted by feed: N` and `repeat requests in subscribed folders: N`.
- The feed task calls the kernel without holding any mount lock (spec Design §5 "Kernel").
- [ ] **Step 1:** Write failing tests:
  - `a_subscribed_folder_answers_lookups_and_not_found_with_no_request_after_1s` (count with `Remote::counts`);
  - `a_change_from_another_client_shows_within_1s_and_clears_the_kernel_entry` (`RecordingNotifier` sees `inval_entry` and `inval_inode`);
  - `readdir_of_a_confirmed_folder_sends_no_request`;
  - `relist_lists_once_at_next_use`;
  - `own_saves_echo_without_requests`;
  - `own_delete_and_recreate_is_not_rolled_back`;
  - `ended_access_changed_drops_and_resubscribes_on_use`;
  - `losing_the_feed_falls_back_to_the_1s_rule`;
  - `reconnect_resubscribes_and_loses_nothing`;
  - `requested_folders_resubscribe_from_their_own_trust_cursor` (end to end);
  - `going_away_age_reconnects_at_once`;
  - `a_refused_feed_keeps_the_1s_rule` (server `max_connections = 0`);
  - `status_shows_the_feed_lines`.
- [ ] **Step 2:** Run `cargo test -p mindmount-mount --test it feed::`. Expected: FAIL. **Step 3:** Implement. **Step 4:** Expected: PASS. Run the whole mount `it` binary: the existing freshness tests (`lookup`, `folder_prefetch`, `prefetch`) must still pass unchanged.
- [ ] **Step 5:** Commit: `feat(mount): answer subscribed folders from the cache through the change feed`.

### Task 9: e2e, benchmark gates, docs, and the final runs

**Files:**
- Modify `docker/mount-e2e/tests/test_two_mounts.py` and `docker/mount-e2e/run.sh` if it needs a server restart helper.
- Modify `docker/mount-bench/suite/{metrics,report,compare}.mjs` and `README.md`.
- Modify `crates/mindmount-server/tests/bench.rs`.
- Docs:
  - mount spec: remove the non-goal "Push notifications" (line 75) and the future-work line "Change notifications (long-poll on `changes.id`)"; update "Configuration", "Metadata", "Freshness across mounts" and "Status folder";
  - server spec: `GET /v1/feed`, `changes.xid`, the function, the hub, the settings and the metrics;
  - README "Mount" section;
  - `docs/product/initiatives/15-change-feed.md`: status and a link to the spec.
- [ ] **Step 1: e2e tests (failing first, against the Task 8 build).** Mount A, through toxiproxy, sees mount B's change within 1 s in each of these:
  - `test_a_polling_loop_sees_the_other_mounts_file_within_1s` (`while [ ! -f done ]`);
  - `test_a_folder_quiet_for_60s_shows_a_change_within_1s`;
  - `test_a_read_then_write_script_is_not_refused` (refused saves counted from `/.mindmount/errors`, no more than on main);
  - `test_a_drained_server_loses_no_change` (SIGTERM and restart of the `mindmount` service, then every change arrives, and no answer is older than 1 s);
  - `test_a_killed_server_loses_no_change` (SIGKILL);
  - `test_a_cut_connection_loses_no_change` (a toxiproxy `timeout` toxic on mount A's proxy, no close).
  - Run `docker/mount-e2e/run.sh -k two_mounts`. Expected: PASS.
- [ ] **Step 2: Server benchmark gates** (`tests/bench.rs`, a new ignored test `feed_check_cost`, local Postgres). Hub subscriptions are filled in-process; there are no sockets except in the last case.
  - median no-change check ≤ 2 ms at 1, 1,000 and 10,000 tenants with a subscription;
  - ≤ 2 ms while one transaction stays open across 100 checks and other tenants write;
  - ≤ 20 ms median at 1,000 changes a second spread over 100 tenants;
  - report the cursor fan-out time for 1,000 real connections of one tenant;
  - report the write cost of the extra index: the existing write targets, before and after, one line.
  - Run `cargo test --release -p mindmount-server --test bench -- --ignored --nocapture feed_check_cost`. Expected: every gate printed as PASS.
- [ ] **Step 3: Mount benchmark report.**
  - `metrics.mjs` and `report.mjs` add per step: answers trusted by feed, repeat requests in subscribed folders (the 1% goal), folders subscribed, feed frames per second, checks per second, feed statements per second, rows read per check, ms per check (median, p99), and `relist` lines.
  - Run `npm` and `git`, local and cloud-like, alone on the box. Then run `run.sh compare` against Task 0.
  - **Never the remote-mount profile.**
- [ ] **Step 4: Docs** as listed above.
- [ ] **Step 5: Final checks, once each, alone:**
  - `cargo fmt --all --check`;
  - `cargo clippy --all-targets -- -D warnings`;
  - `cargo test --workspace`;
  - the CLI dependency check;
  - `docker/mount-e2e/run.sh` (full);
  - `docker/mount-e2e/known-pjdfstest-failures.txt` unchanged, or updated with a reason.
- [ ] **Step 6:** Commit: `test(feed): e2e, benchmark gates and docs for the change feed`.
