# Speed, faster lookups: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A stat costs about three Postgres round trips instead of six or more, `unlink` stops asking the server before it queues its delete, and a folder the mount misses in twice within 1 s is listed once instead of stat-ed per name; judged by one cloud-like benchmark run against `20261113T082225Z`.

**Architecture:**
- Server: `store/stat.rs` runs one statement for the chain rows, the caller's permission on their carriers and, when needed, "something readable below"; the rows go through the resolver's `evaluate_chain` and the answer through a pure decision shared with `Access::classify_target`. A path with a link keeps today's code.
- Mount: `unlink_at` takes the path's record of any age (a file or link with an ETag) before it stats; the delete's `IfMatch` protects it.
- Mount: a new kernel-free module `core/recent_listings.rs` counts lookup misses per folder, runs one listing page on the second miss (single flight), and answers "listed / not listed in range / unknown" for 1 s from when the request was sent. Opendir listings and fresh recursive-read snapshots feed it too.

**Tech Stack:** Rust 2024, axum 0.8, sqlx (Postgres 17, `pg_stat_statements` in tests), fuser, testcontainers via `mindmount-testkit`; pytest in `docker/mount-e2e/`; bash and node in `docker/mount-bench/`.

**Spec:** `docs/specs/2026-11-13-speed-lookups.md`. Read it with this plan. Background: `docs/specs/2026-11-12-speed-fast.md` (§5 group commit, "Failures of one item"), mount spec `docs/specs/2026-10-24-mindmount-mount-design.md` ("Read path and caching"). Repo rules: `AGENTS.md`. Terms: `docs/glossary.md`. Branch: `feat/speed-lookups` (worktree `.worktrees/speed-lookups`), stacked on `feat/speed-fast` (PR #48).

## Global Constraints

- **One build or test run at a time across all agents** (2 vCPU, 7 GB, arm64). Long commands run with `run_in_background` and wait for the completion notice, or `kill -0 <pid>`; never `until ! pgrep -f …`. The benchmark run is alone on the box: no cargo, no other docker work while it runs.
- **Test ladder (AGENTS.md "How to test"):** `cargo test --workspace --lib --bins` first; filtered tests while building (`cargo test -p <crate> --test it <module>::`); the whole `it` binary of each changed crate once per task; `cargo test -p mindmount-server --test query_plans` in Task 1 (new SQL); `cargo test --workspace`, `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, the CLI dependency check and `docker/mount-e2e/run.sh` once, in Task 6. This is a Linux host: no `linux-check.sh`.
- **TDD:** each behaviour starts with a test that fails on an assertion. Guard tests (answers that must not change) pass before and after.
- **No compat code, no new settings:** the windows reuse `metadata_freshness` (1 s) and `negative_ttl` (1 s); the page is `remote::LIST_PAGE_SIZE` (1,000). No switch to turn the prefetch off.
- **No migration.** The new statement uses existing indexes; `query_plans` proves it.
- **Existing tests whose counts change** (a `List` where two `Stat`s were, no `Stat` before an `unlink`): change the count or the operation counted, never weaken the assertion. A test that is about the stat path itself keeps its lookups in different folders or more than 1 s apart, and says why in one line.
- **Words:** glossary terms or plain English; the one new term, **folder prefetch**, goes into `docs/glossary.md` in Task 5. Never item codes. Commits `type(scope): what changed`, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Stage by explicit path; never `git add -A`, never bare `git stash`. Do not push.
- **Mount rules (AGENTS.md):** each mount behaviour change has a core test in `crates/mindmount-mount/tests/it/`, an e2e test in `docker/mount-e2e/tests/` where the kernel path matters, and the mount spec and README "Mount" updated (Task 5).
- **Known flake:** "test environment did not start" (testkit start under load): rerun that test alone, note it, go on.

## Review Focus

1. **Same stat answers** for hidden vs `404`, implicit folders, an anchor the caller cannot read, obstructions by a file on the way, token paths, admin (Task 1).
2. **"Not found" from a listing never hides this mount's own work:** a create, save, rename-in or queued entry after the listing request was sent; a folder this mount emptied and keeps (Task 4).
3. **A failed listing is never "not found"**, and waiters on a failed listing stat instead (Task 4).
4. **An old record never answers `EISDIR`** and never sends an unconditional delete (Task 2).

---

### Task 1: One-query `stat` (server)

**Files:**
- Modify: `crates/mindmount-server/src/store/stat.rs` (`stat`; new `STAT_SQL` (pub, for `query_plans`), `fetch_stat_rows`, private `StatRows`)
- Modify: `crates/mindmount-server/src/store/resolver.rs` (new `pub fn resolve_loaded(requested: &FsPath, rows: HashMap<FsPath, NodeRow>, follow_final: FollowFinal) -> AppResult<Option<Resolved>>`: `evaluate_chain` on already-loaded rows; `Ok(None)` when it says `Follow`; `resolve` keeps its loop)
- Modify: `crates/mindmount-server/src/store/access.rs` (extract the decision of `classify_target` and `folder_visibility` into a pure `pub(crate) fn decide_target<'r>(resolved: &'r Resolved, perm: Perm, readable_below: Option<bool>, need: Need) -> AppResult<Target<'r>>`; `classify_target` keeps its signature and queries, then calls it; the route check stays first in `classify_target`)
- Modify: `crates/mindmount-testkit/src/lib.rs` (`start_postgres`: `with_cmd(["-c", "fsync=off", "-c", "shared_preload_libraries=pg_stat_statements"])`: the module's default command is `["-c", "fsync=off"]` (arguments to the image's entrypoint), which `with_cmd` replaces, so `fsync=off` is repeated; `migrate_and_create_app_role`: `CREATE EXTENSION IF NOT EXISTS pg_stat_statements` as the admin. Test setup only, not a migration.)
- Test: `crates/mindmount-server/tests/it/browse.rs`, unit tests in `access.rs`, `crates/mindmount-server/tests/query_plans.rs`

**The statement** (shape; exact SQL is the developer's, built with `select_nodes`/`NODE_COLUMNS` and `principal_match` so the column list and the principal rule stay in one place):
- `$1` tenant, `$2` the chain's paths (`ancestors_and_self`), `$3`/`$4` principal and groups, `$5`/`$6` the path's `descendant_bounds()`, `$7` `caller.bypasses_acl()`.
- `chain`: the node rows at `$2` with their link targets.
- per row: `bool_or(can_read)`, `bool_or(can_write)` of the caller's entries on that row's `acl_node_id` (`false` when none).
- one `readable_below` value, computed only when no non-folder row is at the path: `EXISTS` a node in `($5, $6)` whose `acl_node_id` the caller can read (an `acl_entries … can_read AND principal` sub-select), or any node there when `$7`.
- Rust caps by scopes as `carrier_perm` does (`read && caller.scopes.read`, `write && caller.scopes.write`; all true when bypassing) and `readable_below && (bypass || caller.scopes.read)`.

**`stat` after the change:** open `tenant_read_tx`; `fetch_stat_rows` (one statement); `resolve_loaded(path, rows, FollowFinal::No)`: an error is returned as today (same `not_a_directory` and obstruction, since `resolve`'s first hop is the same rule on the same rows); `None` (a link on the way) or a final row of kind `Link` → today's code (`resolve`, `classify_target`, `link_target_perm`) in the same transaction; otherwise `check_route` (no query without links), then `decide_target(resolved, perm_of(resolved.carrier_id), readable_below, Need::Read)`, then the entry exactly as today's `match`; commit.

- [ ] **Step 1: Guard test** (passes before and after): `stat_answers_for_each_kind_of_path` in `browse.rs`, one row per case with expected status and, for 200, `kind`, `implicit` and `can_write`: a file; a file the caller cannot read (per-file ACL: `404`); an anchor; an anchor the caller cannot read with a readable file below (implicit folder, `can_write` false); an implicit folder; a missing name in an existing folder (`404`); a missing name in a missing folder (`404`); a name below a file (`/a.md/x`: today's answer, recorded once from today's code); a path outside the token's paths (`403`); a link as the final entry (lstat answer); a path through a link; the root; the same file as an `fs:admin` caller. Read the existing helpers in `access.rs`, `concealment.rs` and `links.rs` tests for ACL and link setup.
- [ ] **Step 2: Failing test:** `a_stat_without_links_runs_one_query` in `browse.rs`. As the admin: `CREATE ROLE stat_count_<random> LOGIN IN ROLE mindmount_app`; spawn the app with `config.database_url` pointing at that role (same host and port as `env().app_db_url`; trust auth, no password); seed: a file, an anchor, a file below an implicit folder; `SELECT pg_stat_statements_reset(<role oid>)`; then for each of: a file, an anchor, an implicit folder, a missing name: reset, one `stat`, read `query, calls FROM pg_stat_statements WHERE userid = <role oid>`. Assert, for each: exactly one statement that reads `nodes` or `acl_entries`, one `BEGIN…`, one `COMMIT`; any other statement is printed in the failure. (If the request path runs statements outside the stat's transaction, such as a tenant lookup, exclude them by text and say so in a comment.) Today: 2–4 statements read those tables, so it fails.
- [ ] **Step 3: Unit tests** in `access.rs` for `decide_target`: `a_file_needs_read_on_its_carrier`, `a_readable_folder_row_needs_no_look_below`, `a_missing_path_is_a_folder_only_with_something_readable_below`, `an_unreadable_anchor_shows_as_an_implicit_folder_without_write`. Unit test in `resolver.rs`: `loaded_rows_with_a_link_on_the_way_are_left_to_resolve` (`resolve_loaded` gives `Ok(None)`), and `loaded_rows_give_the_same_resolved_as_one_hop` (file, missing name, file on the way: same `physical`, `node`, `carrier_id`, `keeps_snapshots`, or the same error).
- [ ] **Step 4:** Run them (`cargo test -p mindmount-server --lib access::` and `resolver::`, `cargo test -p mindmount-server --test it browse::`); the new ones fail.
- [ ] **Step 5:** Implement as above. Make `evaluate_chain` reachable from `resolve_loaded` only (it stays private to `resolver.rs`).
- [ ] **Step 6:** `query_plans.rs`: add `STAT_SQL` to `hot_queries_use_indexes_as_the_rls_role` (beside `"readable descendants"`), bound for a deep file path and for a missing name under a folder with many readable files; it must use the `nodes` path index and the `acl_entries` index, no sequential scan.
- [ ] **Step 7:** Tests pass; whole server `it` (`cargo test -p mindmount-server --test it`); `cargo test -p mindmount-server --test query_plans`; the mount `it` binary too, since the testkit changed (`cargo test -p mindmount-mount --test it`).
- [ ] **Step 8: Commit** `perf(server): a stat without links is one query`. The message states the statement counts per case before and after (from Step 2's output).

### Task 2: `unlink` uses an older record (mount)

**Files:**
- Modify: `crates/mindmount-mount/src/core/namespace.rs` (`unlink_at`: `self.fetch_meta(path)` becomes `self.meta_for_unlink(path)`)
- Modify: `crates/mindmount-mount/src/core/mod.rs` (new `pub(crate) async fn meta_for_unlink(&self, path: &FsPath) -> Result<Option<EntryMeta>, Errno>`; split the "the server has `path`" bookkeeping out of `fetch_meta` (`forget_emptied_unless_deleting` and `mark_folder_on_server` for the folders above) into `fn note_on_server(&self, path)`, used by both)
- Test: `crates/mindmount-mount/tests/it/group_commit.rs` (beside the existing unlink tests: `unlink_sends_nothing_until_the_batch`, `a_failed_delete_shows_the_file_and_its_folders_again`)

**Rule (`meta_for_unlink`):** a path the queue hides → `Ok(None)` (as `fetch_meta`). A record from `meta.latest(path)` of kind file or link with an ETag → `note_on_server(path)`, return it. Anything else (no record, a folder record, no ETag) → `fetch_meta(path)`, as today. The rest of `unlink_at` is unchanged: `base_etag_for` and `Condition::IfMatch` from it.

- [ ] **Step 1: Failing tests** (short freshness, `Harness::with_short_freshness`):
  - `unlink_after_the_record_aged_sends_no_stat` (10 server files, `opendir` of their folder, wait past freshness, `unlink` each: 0 `Stat`; `settle`: 1 `Batch`; server lacks them);
  - `unlink_without_a_record_still_stats` (core `unlink` of a never-looked-up server file: 1 `Stat`, then the delete);
  - `unlink_with_an_aged_folder_record_stats_and_is_eisdir` (a folder recorded by a listing, aged: 1 `Stat`, `EISDIR`);
  - `an_aged_record_of_a_file_changed_elsewhere_fails_at_the_batch` (record, the second mount rewrites the file, wait past freshness, `unlink` returns `Ok`; `settle`; `errors` has a delete line with `ESTALE`; `lookup` finds the file again with the second mount's bytes; the server still has it);
  - `an_aged_record_of_a_file_deleted_elsewhere_counts_as_done` (the second mount deletes it first: `unlink` `Ok`, `settle`, no `errors` line).
- [ ] **Step 2:** Run (`cargo test -p mindmount-mount --test it group_commit::unlink`, `group_commit::an_aged`); they fail where a `Stat` is counted.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Tests pass; whole mount `it`; update counts in existing tests per Global Constraints.
- [ ] **Step 5: Commit** `perf(mount): unlink queues its delete on the record it holds, whatever its age`.

### Task 3: Recent listings: the pure part (mount)

**Files:**
- Create: `crates/mindmount-mount/src/core/recent_listings.rs` (module declared in `core/mod.rs`; `Inner.recent_listings: RecentListings`, built with `config.metadata_freshness`)
- Test: unit tests in `recent_listings.rs`

**Interfaces** (kernel-free, no I/O; time passed in, as `LastListings` and `MetaCache` do):
- `pub(crate) struct RecentListings` (a `Mutex` inside; `new(window: Duration)`).
- `pub(crate) enum Miss { Stat, List(ListTicket), Wait(ListWait) }` from `fn note_miss(&self, folder: &FsPath, now: Instant) -> Miss`: the first miss in a folder (or the first after the last miss is older than `window`) → `Stat`; the second within `window` → `List` (the folder becomes "listing"); any miss while listing → `Wait`.
- `ListTicket`: `fn listed(self, sent_at: Instant, names: Vec<String>, covers: Covers)` and `fn failed(self)` (the folder's misses count from zero; waiters are woken with "no answer"). Dropping a ticket without either counts as failed (a cancelled lookup must not leave waiters stuck).
- `ListWait`: `async fn done(self)` (a `tokio::sync::watch` or `Notify` underneath; the waiter then asks `answer` again).
- `pub(crate) enum Covers { All, UpTo(String) }` (`UpTo` = the last listed name, byte order).
- `fn record(&self, folder, sent_at, names, Covers)` for complete listings (opendir, snapshot); replaces an older answer for the folder, never a newer one (compare `sent_at`).
- `fn answer(&self, path: &FsPath, now: Instant) -> Answer` with `Answer::Listed`, `Answer::NotListed { left: Duration }` (time left until `sent_at + window`), `Answer::Unknown` (no answer, expired, or outside the range).
- `fn forget(&self, folder: &FsPath)` (for a folder renamed or removed by this mount; called from `apply_own_change` paths that already drop records of a folder).
- Memory: answers expire after `window`; expired folders are dropped when the map passes `REMEMBERED_FOLDERS = 4_096` (named constant, same reasoning as `REMEMBERED_LISTINGS`).

- [ ] **Step 1: Failing unit tests:** `the_first_miss_stats`, `a_second_miss_within_the_window_lists`, `a_miss_after_the_window_starts_over`, `misses_while_listing_wait`, `a_failed_listing_wakes_waiters_and_starts_over`, `a_dropped_ticket_counts_as_failed`, `a_listed_name_is_listed`, `a_name_not_listed_inside_the_range_is_not_listed_for_the_time_left`, `a_name_past_the_last_listed_one_is_unknown` (byte order: `"Z" < "a"`), `a_complete_listing_covers_every_name`, `an_answer_ends_one_window_after_its_request_was_sent`, `an_older_listing_never_replaces_a_newer_one`, `expired_folders_are_dropped_past_the_cap`.
- [ ] **Step 2:** Run (`cargo test -p mindmount-mount --lib recent_listings`); they fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Pass; `cargo test -p mindmount-mount --lib`.
- [ ] **Step 5: Commit** `feat(mount): remember recent folder listings and count lookup misses per folder`.

### Task 4: Folder prefetch in `lookup` (mount)

**Files:**
- Modify: `crates/mindmount-mount/src/core/lookup.rs` (`lookup`; new private `async fn server_meta_for_lookup(&self, path: &FsPath) -> Result<LookupMeta, Errno>` with `LookupMeta::{Found(EntryMeta), Absent { cache_for: Duration }}`; new `fn not_listed_here(&self, path) -> Option<Duration>`)
- Modify: `crates/mindmount-mount/src/core/dir.rs` (new `async fn prefetch_folder(&self, folder: &FsPath, ticket: ListTicket)`: one `remote.list_page(folder, None)`, each entry through `push_listed` with the request's `sent_at`, the raw page names and `Covers` to `ticket.listed`; any error → `ticket.failed()`; `list_server_folder` and `entries_from_snapshot` call `recent_listings.record(..., Covers::All)` once a listing is complete, with the first page's `sent_at` or the snapshot's `taken()`)
- Modify: `crates/mindmount-mount/src/core/own_changes.rs` (`recent_listings.forget` where a folder is renamed or removed)
- Test: `crates/mindmount-mount/tests/it/lookup.rs` (or a new module `folder_prefetch.rs` added to `tests/it/main.rs`, if `lookup.rs` grows past its current size by more than half)

**`lookup` after the change** (order kept: virtual names, status folder, `local_entry`, `absent_in_new_folder`, then):
1. A fresh record or a hidden path: `fetch_meta` answers as today (no miss).
2. `not_listed_here(path)`: `recent_listings.answer` is `NotListed { left }` and no inode is at the path, no queue entry at or below it (`group_commit.holds_at_or_below`), no own change of the path since the answer's `sent_at` (`meta.own_changes().path_changed_since`) → absent, kernel cache `left.min(negative_ttl)`.
3. Otherwise a miss: `note_miss(folder)`. `Stat` → `fetch_meta`. `List(ticket)` → `prefetch_folder`, then step 1–2 again, then `fetch_meta` if still unknown. `Wait(wait)` → `wait.done().await`, then the same.
4. An absent answer (from 2 or a `404`) still goes through `keep_emptied_folder`, as today.
A record from the listing makes step 1 answer, so `getattr` and `unlink` gain without changes. A `404` on the listing is a failure: `ticket.failed()`, lookups stat.

- [ ] **Step 1: Failing tests:**
  - `the_second_miss_in_a_folder_lists_it_once` (server folder of 50 files; look up 10 present and 10 absent names: 1 `Stat` (the first miss), 1 `List`, no other `Stat`; answers correct);
  - `a_name_not_in_the_listing_is_cached_for_the_time_left` (`NotFound.cache_for` ≤ freshness minus the time since the listing was sent);
  - `a_folder_larger_than_a_page_answers_only_inside_the_page` (1,100 files via `put_many`; an absent name sorting before the 1,000th listed: no `Stat`; one sorting after it: 1 `Stat`);
  - `a_failed_listing_never_answers_not_found` (`core.lose_answers(RequestKind::List)`; present names found and absent names `404` through `Stat`; then, after release and the window, two misses list again);
  - `misses_during_the_listing_wait_for_it` (`hold_answers(List)`, 20 concurrent lookups after the second miss: 1 `List`, 0 more `Stat` after release);
  - `a_file_created_here_after_the_listing_was_sent_is_found` (`hold_answers(List)`, create and close a file in that folder, release, lookup: found);
  - `a_file_saved_and_settled_after_the_listing_was_sent_is_found` (the same with `settle` before release, so the inode is a server file);
  - `a_file_deleted_here_after_the_listing_was_sent_is_not_found` (the listing names it; `unlink` while held; lookup after release: not found, and nothing is resurrected after `settle`);
  - `a_name_another_mount_creates_shows_after_the_window` (absent from the listing; the second mount writes it; lookup within the window: not found; after it: found);
  - `getattr_after_a_prefetch_sends_no_stat` and `unlink_after_a_prefetch_sends_no_stat` (with Task 2);
  - `an_opendir_listing_answers_absent_names` (`opendir`, then a lookup of an absent name: 0 `Stat`);
  - `a_kept_emptied_folder_is_still_found` (the `emptied_folders.rs` setup, then a prefetch whose listing lacks it: found as a local folder).
- [ ] **Step 2:** Run (`cargo test -p mindmount-mount --test it lookup::`); they fail.
- [ ] **Step 3:** Implement. No mount file lock or path pass is held while waiting for a listing.
- [ ] **Step 4:** Tests pass; whole mount `it`; `cargo test -p mindmount-mount --test write_memory`; update counts in existing tests (expect `lookup.rs`, `prefetch.rs`, `group_commit.rs`, `dirs.rs`, `emptied_folders.rs`, `namespace.rs`) per Global Constraints.
- [ ] **Step 5: Commit** `perf(mount): the second lookup miss in a folder lists it; the listing answers for one second`.

### Task 5: Docs and mount-e2e tests

**Files:**
- Modify: `docs/specs/2026-10-24-mindmount-mount-design.md`: "Metadata" (replace "A listing never answers 'not found' for a name that was not looked up" with the folder prefetch rule; "Not found is cached … only after a real `404`, a local answer in a new folder, or a listing's answer, for the time it has left"), "Freshness across mounts" (new names from another mount: within 1 s, also in a prefetched folder), the `unlink` points under "Writing" (lines around "An `unlink` of a server file queues a `delete`": the record of any age, the stat cases, how a refusal shows), the request-count table if it lists lookups.
- Modify: `README.md` "Mount" (two short points: folder prefetch, `unlink` without a stat) and "Mount limitations" if it states lookups cost one request each.
- Modify: `docs/glossary.md`: **Folder prefetch**: the mount's listing of a folder after the second lookup miss in it within 1 s; for 1 s from when it was asked for, lookups in that folder answer from it.
- Modify: `docs/specs/2026-10-23-mindmount-server-design.md` only where it describes the queries of `stat` (grep `stat`): one statement without links.
- Modify: `docker/mount-e2e/tests/test_two_mounts.py`, `docker/mount-e2e/tests/test_behaviour.py`, `docker/mount-e2e/tests/bench.py`

- [ ] **Step 1: e2e tests** (kernel path):
  - `test_two_mounts.py::test_a_name_created_elsewhere_shows_within_a_second_in_a_prefetched_folder` (mount A: two `os.path.exists` misses in a server folder; mount B writes a third name and syncs; on A, `exists` is true within 1.5 s, polled);
  - `test_two_mounts.py::test_rm_of_a_file_rewritten_elsewhere_shows_it_again` (A `ls` the folder, waits 1.5 s; B rewrites the file; A `rm` returns 0; A `sync` of a marker; the file is listed again on A with B's bytes, and `.mindmount/errors` has a line for it);
  - `test_behaviour.py::test_probing_absent_names_lists_the_folder_once` (status file request counts around 30 `os.path.exists` of absent names in one server folder: `list` +1, `stat` +1 at most);
  - `bench.py`: update the request budgets the new counts change; never raise a budget to hide a regression.
- [ ] **Step 2:** Docs as above. `grep -n "never answers \"not found\" for a name that was not looked up" docs/specs/2026-10-24-mindmount-mount-design.md` → no output.
- [ ] **Step 3:** Run the new e2e tests alone first: `docker/mount-e2e/run.sh -k "prefetched_folder or rewritten_elsewhere or probing_absent"`.
- [ ] **Step 4: Commit** `docs: folder prefetch and unlink without a stat in the mount spec and README` and `test(mount-e2e): folder prefetch and unlink on a real mount` (two commits, docs first).

### Task 6: Whole checks and the cloud-like benchmark

- [ ] **Step 1:** One at a time: `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; the CLI dependency check from AGENTS.md; `cargo test --workspace`; `docker/mount-e2e/run.sh`. Expected: all clean or green; note any rerun of a known flake. A pjdfstest change updates `docker/mount-e2e/known-pjdfstest-failures.txt` with a reason line; prefer fixing the behaviour.
- [ ] **Step 2:** Alone on the box: `docker/mount-bench/run.sh --profile cloud-like` (background run; wait for its notice). Expected: exit 0 and `target/bench/<UTC time>/report.md`.
- [ ] **Step 3:** `docker/mount-bench/run.sh compare /home/ubuntu/projects/agent-fs/.worktrees/speed-fast/target/bench/20261113T082225Z target/bench/<after>`. For the PR, a before/after table per step: mount time, ratio, gate (≤ 5× or ≤ 10×, as PR #48), `GET /v1/stat` count and server time, `GET /v1/list` count, `POST /v1/batch` count. No remote-mount run, no local-profile run.
- [ ] **Step 4:** If a fix follows from the run, re-run only what it touches and say so. Nothing else to commit (`target/` is ignored).

---

## Follow-up (2026-11-14): spec sections 4–7

Owner: "do both" (a missing folder answers not found; old records stop costing a stat per
entry), shaped by the trace in the spec's "Measured after 1–3". Same Global Constraints, with
these additions:

- **Baseline benchmark:** `target/bench/20261113T170727Z` (this branch at d9d0f88).
- **Folder record kept for attributes only** (Task 9) must be invisible to every caller but
  `getattr`. Review focus: no `fresh`/`latest` caller changes behaviour.
- **Absences** (Task 8) are never returned by `fresh` or `latest`; every rule that drops a
  record drops an absence too.
- No new term in the glossary unless a name is needed; then it goes there first.

### Task 7: A missing folder answers "not found" (mount)

Spec section 4.

**Files:** `crates/mindmount-mount/src/core/dir.rs` (`prefetch_folder`, `list_server_folder`),
`core/recent_listings.rs` (`note_miss`), `core/lookup.rs` (`server_meta_for_lookup`),
`core/namespace.rs` (`mkdir`), tests in `crates/mindmount-mount/tests/it/folder_prefetch.rs`
and the unit tests of `recent_listings.rs`.

- [ ] **Step 1: Failing tests** (core, request counts through the test seam the existing
  `folder_prefetch.rs` tests use):
  - `a_prefetch_listing_that_answers_404_answers_every_name_absent`: a server folder path with
    nothing on the server, two misses in it → one `List` (404), no `Stat` after it; a third
    name within 1 s → no request; after 1 s → asks again.
  - `an_opendir_of_a_missing_folder_answers_names_absent`: opendir of a folder whose listing
    answers 404 (first page) → a lookup in it within 1 s sends nothing.
  - `a_404_listing_never_hides_this_mounts_own_entries`: a file created (queued) in that folder
    after the listing was sent is found; a name with an inode is found.
  - `a_403_listing_is_not_not_found`: a listing answering 403 (a path outside the token's
    paths) falls back to a stat as today (guard: passes before and after).
  - `the_first_miss_in_a_folder_this_mount_made_lists`: `mkdir d`, wait past `negative_ttl`,
    one lookup `d/x` → one `List`, no `Stat`; `d/y` within 1 s → no request.
  - `mkdir_of_a_name_a_recent_listing_lacks_sends_no_stat`: a listing of `/p` (with
    other names), then `mkdir /p/new` → no `Stat`.
  - Unit (recent_listings): `note_miss` with "list at once" gives `Miss::List` on the first
    miss; single flight still holds (a second caller waits).
- [ ] **Step 2:** Run (`cargo test -p mindmount-mount --test it folder_prefetch::`,
  `cargo test -p mindmount-mount --lib recent_listings`); the new ones fail.
- [ ] **Step 3:** Implement:
  - `prefetch_folder`: `Err(error) if is_not_found(&error)` → `ticket.listed(sent_at,
    Vec::new(), Covers::All)`, then `Ok(())`. Keep "no answer" and other HTTP errors as they are.
  - `list_server_folder`: a `404` on the first page (`cursor` is `None`) records
    `(path, first_sent_at, [], Covers::All)` before returning the empty listing; a `404` on a
    later page records nothing.
  - `note_miss` takes whether to list at once (a parameter or a second method; your choice,
    keep it small). `server_meta_for_lookup` asks it to when the folder's inode is
    `Origin::LocalFolder`. Bind the inode lookup alone (no inodes lock held across other locks).
  - `mkdir`: before `fetch_meta`, a name `not_listed_here` answers absent is free.
  - Update the doc comments of `prefetch_folder` and `server_meta_for_lookup` (they say a `404`
    is a failure).
- [ ] **Step 4:** Tests pass; whole mount `it`; `cargo test -p mindmount-mount --lib`; update
  counts in existing tests per Global Constraints (a `Stat` that disappears after a 404 listing).
- [ ] **Step 5: Commit** `perf(mount): a folder the server does not have answers every name not found for 1 s`.

### Task 8: A "not found" answer is kept for 1 s (mount)

Spec section 5.

**Files:** `crates/mindmount-mount/src/meta.rs` (`MetaCache`), `core/mod.rs` (`fetch_record`),
`core/lookup.rs` (`known_without_asking`), unit tests in `meta.rs`, core tests in
`crates/mindmount-mount/tests/it/` (the module that covers `mkdir` and `rename` request counts;
find it with `grep -ln "fn mkdir\|rename" crates/mindmount-mount/tests/it/*.rs`).

- [ ] **Step 1: Failing tests:**
  - Unit (`meta.rs`): `an_absence_is_fresh_for_the_window`; `an_absence_is_never_fresh_or_latest`
    (`fresh`/`latest` give `None`); `an_older_answer_never_replaces_a_newer_absence` and the
    reverse; `own_change_drops_an_absence`; `own_change_above_drops_absences_of_the_folders_above`;
    `a_subtree_change_drops_absences_below`; `invalidate_drops_an_absence`; `put_own_replaces_an_absence`.
  - Core: `mkdir_right_after_a_lookup_that_missed_sends_no_second_stat` (lookup `x` → one
    `Stat` 404; `mkdir x` → no request); `rename_onto_a_name_just_looked_up_sends_no_stat_for_the_target`;
    `a_name_created_here_after_a_404_is_found` (lookup 404, create, lookup → found);
    `an_absence_ends_after_the_window` (`with_short_freshness`: asks again).
- [ ] **Step 2:** Run; the new ones fail.
- [ ] **Step 3:** Implement: `Record` holds a found entry or an absence (an enum or an
  `Option<EntryMeta>`; your choice). `absent_at` stores the absence (unless outdated) instead of
  only removing. `fresh_absent(path) -> bool`. `fresh` and `latest` skip absences. Every
  removal rule (`own_change`, `own_change_above`, `invalidate`, `prune`) covers absences.
  `fetch_record`: a fresh absence → `Ok(None)` with no request. `known_without_asking`: a fresh
  absence answers like a fresh record.
- [ ] **Step 4:** Tests pass; `cargo test -p mindmount-mount --lib`; whole mount `it`;
  `cargo test -p mindmount-mount --test write_memory`; update counts in existing tests per
  Global Constraints.
- [ ] **Step 5: Commit** `perf(mount): a not-found answer is kept for one second like a record`.

### Task 9: A folder's attributes survive this mount's changes below it (mount)

Spec section 6.

**Files:** `crates/mindmount-mount/src/meta.rs` (`own_change_above`, a new reader for
`getattr`), `core/lookup.rs` (`getattr`), unit tests in `meta.rs`, a core test module in
`crates/mindmount-mount/tests/it/` (the one that covers `getattr` request counts, or
`group_commit.rs` beside the unlink tests).

- [ ] **Step 1: Failing tests:**
  - Unit: `own_change_above_keeps_folder_records_for_attributes_only` (after it, `fresh` and
    `latest` give `None` for the folder; the attributes reader gives the record while it is
    younger than the window, then `None`); `a_change_of_the_folder_itself_drops_it`
    (`own_change` Path and Subtree); `a_newer_answer_replaces_an_attributes_only_record`.
  - Core: `getattr_of_a_folder_after_an_unlink_inside_sends_no_stat` (list a folder with three
    files, unlink one, `getattr` the folder → no `Stat`; unlink a second, `getattr` → no `Stat`);
    `getattr_after_the_window_asks_again` (`with_short_freshness`);
    `a_folder_this_mount_emptied_still_answers_as_a_folder` (unlink every file of an implicit
    folder, `getattr` → a folder, as today, before and after the window);
    `lookup_of_the_folder_still_asks` (guard: a lookup of the folder's name after a change
    below it behaves as today).
- [ ] **Step 2:** Run; the new ones fail.
- [ ] **Step 3:** Implement: `own_change_above` marks each ancestor's record attributes-only
  (keeping the time its request was sent, so it answers for at most 1 s) instead of removing it; `fresh`, `latest` and `is_outdated`'s newer-
  record test ignore such records; a new `fresh_folder_attrs(path)` gives a folder record
  (kind folder only) still younger than the window. `getattr`: after `local_entry`, when there
  is no fresh record and `fresh_folder_attrs` has one, answer `attr_of` from it with no request.
  Do not call `keep_emptied_folder` on that path.
- [ ] **Step 4:** Tests pass; `cargo test -p mindmount-mount --lib`; whole mount `it`; update
  counts per Global Constraints.
- [ ] **Step 5: Commit** `perf(mount): getattr of a folder answers from its record through this mount's changes below it`.

### Task 10: No subtree read while this mount deletes below it (mount)

Spec section 7.

**Files:** `crates/mindmount-mount/src/core/prefetcher.rs` (`prefetch_for_walk`), core tests
beside the existing recursive-read tests (`grep -ln "read_subtree\|ReadBatch\|read-batch" crates/mindmount-mount/tests/it/*.rs`).

- [ ] **Step 1: Failing test:** `a_walk_that_deletes_starts_no_subtree_read`: a walk that would
  start a subtree read (copy the setup of the existing test that proves a read starts), with a
  delete of this mount queued below the root → no read-batch request; the opendir lists the
  folder. Guard: `a_walk_without_deletes_still_reads_the_subtree` (passes before and after).
- [ ] **Step 2:** Run; the new one fails.
- [ ] **Step 3:** Implement: in `prefetch_for_walk`, return before `start_reading` when
  `group_commit.deletes_at_or_below(&root)`.
- [ ] **Step 4:** Tests pass; whole mount `it`.
- [ ] **Step 5: Commit** `perf(mount): a walk that deletes below its root starts no subtree read`.

### Task 11: Docs and mount-e2e tests

**Files:** `docs/specs/2026-10-24-mindmount-mount-design.md` ("Read path and caching",
"Folder prefetch", "Recursive reads"), README "Mount", `docker/mount-e2e/tests/` (the module
with the folder-prefetch tests), `docker/mount-e2e/tests/bench.py` budgets if they move.

- [ ] **Step 1: e2e tests** (kernel path, request counts from the mount's status file as the
  existing prefetch e2e tests read them):
  - `rm -r` of a folder of 200 files on the server sends at most 10 stats (today about 200).
  - In a folder made on the mount more than 1 s ago, looking up 50 missing names sends at most
    3 requests.
  - `mkdir` of 20 new names in a listed folder sends no stat beyond the lookups' own.
- [ ] **Step 2:** Docs: the four rules (spec 4–7) in the mount spec, one line each in the README.
- [ ] **Step 3:** Run the new e2e tests alone first (`docker/mount-e2e/run.sh -k "<names>"`).
- [ ] **Step 4: Commit** docs and tests as two commits, docs first.

### Task 12: Whole checks and the cloud-like benchmark

- [ ] **Step 1:** As Task 6 Step 1, one at a time, including `docker/mount-e2e/run.sh --bench`
  (budgets may only go down; a budget that goes up needs a stated reason).
- [ ] **Step 2:** Alone on the box: `docker/mount-bench/run.sh --profile cloud-like`.
- [ ] **Step 3:** `docker/mount-bench/run.sh compare target/bench/20261113T170727Z target/bench/<after>`,
  plus the PR #48 baseline `/home/ubuntu/projects/agent-fs/.worktrees/speed-fast/target/bench/20261113T082225Z`.
  A table per step: mount time, ratio, gate, stat / list / batch / read-batch counts.
