# Open bugs, wave 6 (mount) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fix the wave 6 items of the open-bugs spec in the FUSE mount: an `O_RDWR` open after a lost append (B-27), a range answer of the wrong length (B-26), an inode reused across kinds (B-28), metadata records that never age out (B-07, part) and the per-file facts growth (B-25, documented), a small file that grew before its whole `GET` (B-05), large buffer work on the runtime's workers (B-06), creates in a read-only folder (X-5), a local folder that hides another client's files (X-7), links that leave the mount root (H-2), saves and creates racing a folder rename (B-04, X-8), and the `ftruncate` ctime check (X-6, reproduce first).

**This wave changes kernel-visible behaviour.** Every change is listed under "Kernel-visible changes" below; the PR says so. The project is not live, so behaviour changes are allowed. No server API changes; one client signature changes (B-05).

**Architecture:**
- One task per bug or fix group, smallest and most local first, so each later task builds on a green tree: B-27, B-26 (both `core/write/open.rs`), B-28 (`inodes.rs`), B-07 part and B-25 (`meta.rs`, docs), B-05 (`core/read.rs`, client), B-06 (`buffer.rs` and the content-cache copies), X-5 and X-7 (local entries), H-2 (`attr.rs`, a rooted mount in the e2e stack), then B-04 with X-8 (a new rename gate and a lock-order rule), then X-6 (reproduce in the e2e stack; fix only on evidence). The last task runs every check, the mount e2e once, and updates the spec summary.
- The rename gate (B-04, X-8) is a set of in-flight rename roots, not a mount-wide lock: only saves and creates at or below a path being renamed wait, and only for that rename.
- B-07's FUSE `forget` half is not implemented (see "Flagged as dangerous"). Its safe half, pruning old metadata records, is.

**Tech Stack:** Rust 2024, tokio (`spawn_blocking`, `sync::Notify`), fuser 0.18, the mount's in-process core tests (`crates/mindmount-mount/tests/it/`, real server through `mindmount-testkit`, the `hold_requests`/`hold_answers` test seams in `remote.rs`), the real-mount e2e (`docker/mount-e2e/`, pytest, pjdfstest, fsx).

**Spec:** `docs/specs/2026-11-08-mindmount-open-bugs.md` (sections "Owner decisions", "Waves", "Rules for every fix", "Fix groups", and the evidence sections of B-04, B-05, B-06, B-07, B-25, B-26, B-27, B-28, H-2, X-5, X-6, X-7, X-8). Mount design: `docs/specs/2026-10-24-mindmount-mount-design.md`.

**Stacked on:** `fix/open-bugs-wave-6` starts from `fix/open-bugs-wave-5` once wave 5 is committed; its PR is stacked on wave 5's. Interfaces this plan relies on:
- Wave 5 (`docs/plans/2026-11-09-open-bugs-wave-5.md`): `ClientError::Api` has a third field (`unrecognized`), so every new pattern on it ends with `..`; `ClientConfig` has `queued_timeout` (already set in `tests/common/mod.rs` `no_retry_config`); `Retry-After` is honoured only for retries the server marked as not started (`Retry::NotStarted`). The mount does not use the client's `Download` type.
- Wave 4 (`docs/plans/2026-11-09-open-bugs-wave-4.md`, B-11): a folder move over the server's subtree cap answers `413`, which the mount already maps to `EFBIG`. This wave keeps that (see "Decisions for the controller").
- Wave 3: on a read, `If-Match` and `If-None-Match` together are allowed; the server checks `If-Match` first (`crates/mindmount-server/src/api/files.rs`, `check_read_if_match` before `client_holds`). B-05 relies on it.

## Kernel-visible changes

| Bug | Change a program sees |
|---|---|
| B-27 | `open(O_RDWR)` on a file whose last append's answer was lost now succeeds (the append is replayed first) instead of failing with `EIO`. |
| B-26 | A range answer of another length than asked, while loading a file for writing, fails the open or switch with `ESTALE` (logged, record dropped) instead of leaving a misplaced buffer. |
| B-28 | A path that changes kind on the server (file to folder or back) gets a new inode number. `stat` shows the new kind instead of `EIO`; handles on the old file keep working. The mount root keeps its number. |
| B-05 | A file that grew past `whole_file_max_bytes` between its `stat` and its whole `GET` is opened by ranges instead of being downloaded whole into memory, and the kernel re-reads its size. |
| B-06 | None in results: a large save no longer stalls other operations on the mount while it hashes or copies. |
| X-5 | `create` and `mkdir` in a folder whose record says `can_write: false` fail with `EACCES` at once (also for root, who bypasses the mode bits), instead of succeeding and failing at the save. |
| X-7 | A folder made with `mkdir` that another client then wrote into (at any depth) is listed from the server once an entry below it is looked up, and `rmdir` of it answers `ENOTEMPTY`. |
| H-2 | `readlink` of a link whose target is outside the mount root returns a relative text into the status folder, `[../…/].mindmount/outside-root/<target path without its leading slash>`, which never resolves on the host. Was: the absolute server path. |
| B-04, X-8 | A save (`flush`, `fsync`, `release`, `truncate`, the shutdown save) or a create (`create`, `mkdir`) at or below a path being renamed waits for that rename, then uses the new path. |
| B-07 | None: metadata records older than 120 s are dropped from memory; the next use asks the server. |

## Global Constraints

- **Owner decision H-2:** a link whose target is outside the mount root must never resolve on the host. Its `readlink` text is relative and points into the status folder (`.mindmount/outside-root/<server path>`), so it always dangles.
- **Owner decision B-51:** a poisoned lock means a bug and fails loudly. New locks follow `core/tables.rs` (`lock().unwrap()` / `expect`), no `parking_lot`.
- **Every fix starts with a test that fails before it and passes after it** (spec, "Rules for every fix"). A compile error never counts as the red step: when a test needs a new name, first add the name with today's behaviour, see the test fail on an assertion, then change the behaviour. X-6 is not fixed by guess: reproduce first (Task 11).
- **Mount rules (CLAUDE.md):** each behaviour change has a core test in `crates/mindmount-mount/tests/it/` (or a unit test next to the code when the rule is local to one module), an e2e test in `docker/mount-e2e/tests/` when the kernel path matters, and updates `docs/specs/2026-10-24-mindmount-mount-design.md` and the README "Mount" section (and "Mount limitations") in the same commit. Mount lock order changes only with a spec update (B-04).
- **pjdfstest baseline:** `docker/mount-e2e/known-pjdfstest-failures.txt`. A change that fixes a listed failure removes its line; a change that adds one adds a line with its reason from the header list. Prefer fixing the behaviour.
- **Every task leaves the workspace green:**
  - `cargo fmt --all --check`;
  - `cargo clippy --locked --all-targets -- -D warnings` and `cargo clippy --locked --all-targets --features mindmount-cli/mount -- -D warnings` (the host is Linux: the second lints `adapter.rs`, `runner.rs` and the CLI's mount code natively). The workspace lints include `clippy::unchecked_time_subtraction`: tests subtract from an `Instant` with `checked_sub` or a scoped `#[expect]` as `own_change_log.rs` tests do;
  - the task's own test filters while working;
  - before the commit, `cargo test --locked -p mindmount-mount` (lib, `it`, `write_memory`; needs Docker). Task 5 also runs `cargo test --locked -p mindmount-server --test it client::` (a client signature changes). A task that changes `adapter.rs` or `runner.rs` also runs `docker/dev/linux-check.sh`.
- **E2E tests:** a task whose fix the kernel path decides (B-28, X-7, H-2) writes its e2e test in the same commit, but does not run the e2e: each run rebuilds the release images (more than 10 min on this host). The core test is the task's red/green gate. Task 12 runs the whole e2e once, so every new e2e test runs green there; Task 11 (X-6) runs its own targeted stack.
- **Valid cargo commands only.** `cargo test` takes one test-name filter. To run two filters, run two commands.
- **One heavy command at a time.** The host is Linux aarch64 with 2 cores and 3 GB RAM. Never overlap `cargo test`, `cargo clippy`, `docker/dev/linux-check.sh`, a Docker build or the mount e2e. Run long commands in the background (`run_in_background`) and wait for the completion notice (or `kill -0 <pid>`); never `until ! pgrep -f ...`. Dev builds compile dependencies without optimisation, so tests must not hash or copy large buffers.
- **Never mount on the host.** Real mounts run only in `docker/mount-e2e/run.sh`, `linux-check.sh` (no mount) and the playground. Core tests never mount.
- **Known flake:** a test can fail with "test environment did not start" (testkit container start under load). Rerun that test alone; if it passes, note it in the report and go on.
- **Docker hygiene:** throwaway compose projects (`-p <name>`), each ended with `down -v`; then `docker/mount/cleanup-share.sh` for the share folder. Never a global `docker system prune` or `volume prune`. Build images one service at a time, as `run.sh` does (parallel Rust image builds can run out of memory here).
- **No new dependencies.** No manifest changes. `Cargo.lock` does not change.
- **Spec tables:** each fix task marks its bug in the table row of `docs/specs/2026-11-08-mindmount-open-bugs.md` in the same commit: the "Bug" cell starts with `**Fixed** (wave 6). ` (B-07: `**Partly fixed** (wave 6). `; B-25: `**Documented** (wave 6). `) and the evidence section gets a `**Status:**` line right under its heading:

  ```markdown
  **Status:** fixed in wave 6 (this commit): <one sentence>; <test names>.
  ```

  Task 12 replaces each `(this commit)` with the short hash.
- **House style:** match the surrounding code; comments only for a non-obvious why; named constants; doc comments state the rule and its reason (see `crates/mindmount-mount/src/core/write/`). Find code by its text, not by line number.
- **Commits:**
  - message `<type>(<scope>): <what changed>` in plain words, ending with the `Co-Authored-By` line your harness provides;
  - stage files by explicit path, never `git add -A` (the tree has untracked `.agents/`, `TASK.md`, `skills-lock.json` and other waves' plan files that are not ours).

## Review Focus

Inputs no task's red test is built around, most likely to bite first; each has its test in the owning task:

1. **A rename of the file itself while one of its handles flushes** (the rename root is the file's own path, the save's pass is on the same path): neither may wait on the other forever. Task 10, `concurrent_renames_and_saves_never_deadlock`.
2. **Nested renames overlapping while a file below both is saved:** the save must land at the final path. Task 10, same test (outer and inner renames in separate tasks on a multi-thread runtime).
3. **A path that changes kind while a write handle is open on the old file:** the write handle's save must not upload into the new folder's path (the old inode is an orphan). Task 3, `a_write_handle_on_a_file_replaced_by_a_folder_saves_nothing`.
4. **A whole open of a file whose record has no ETag:** it must still open, with no `If-Match`. Task 5 keeps this path; the existing `read_small` tests cover it; the Task 5 test names the case in its doc comment.
5. **A create in a folder whose only record is an implicit one from a subtree prefetch** (it inherits `root_can_write`): X-5 trusts it. Task 7, `a_create_in_a_prefetched_folder_follows_its_record`, pins that the answer follows the record it has.

## Task order

| Task | Item | Area | Red test |
|---|---|---|---|
| 1 | B-27 | `core/write/open.rs` `join_write_state` | `it::append::an_rdwr_open_after_a_lost_append_replays_it` |
| 2 | B-26 | `core/write/open.rs` `load_into` | `core::write::open::tests::a_range_answer_of_another_length_is_stale` |
| 3 | B-28 | `inodes.rs` `ino_for`, e2e | `inodes::tests::a_path_that_changes_kind_gets_a_new_inode`, `it::lookup::a_file_replaced_by_a_folder_gets_a_new_inode_and_its_handle_keeps_reading`, `it::write::a_write_handle_on_a_file_replaced_by_a_folder_saves_nothing` |
| 4 | B-07 (part), B-25 | `meta.rs` pruning; spec and README growth note | `meta::tests::records_older_than_the_retention_are_pruned` |
| 5 | B-05 | `core/read.rs` whole open with `If-Match`; client `get_if_changed` | `it::read_small::a_file_that_grew_after_its_record_opens_by_ranges` |
| 6 | B-06 | `buffer.rs`, content-cache copies off the runtime | `buffer::tests::building_an_upload_body_yields_to_other_tasks` |
| 7 | X-5 | `create`/`mkdir` refuse in a read-only folder | `it::write::a_create_in_a_read_only_folder_is_refused_at_once` |
| 8 | X-7 | a lookup hit below local folders marks them on the server; e2e | `it::dirs::a_local_folder_lists_another_mounts_files_after_a_lookup_inside`, `it::dirs::nested_local_folders_list_and_refuse_rmdir_after_a_lookup_inside` |
| 9 | H-2 | `attr.rs` `link_text`; a rooted mount in the e2e stack | `attr::tests::link_text_outside_the_root_dangles_in_the_status_folder` |
| 10 | B-04, X-8 | `core/rename_gate.rs`, entrants, spec lock order | `it::namespace::a_save_opened_during_a_folder_rename_lands_at_the_new_path`, `it::namespace::an_exclusive_create_during_a_folder_rename_lands_at_the_new_path` |
| 11 | X-6 | reproduce in the e2e stack; fix only on evidence | none unless the cause is shown |
| 12 | all | full checks, `linux-check.sh`, mount e2e, baseline, spec summary | none |

## Decisions for the controller

- **B-07: `forget` is not implemented; metadata pruning is.** See "Flagged as dangerous".
  - `MetaCache` drops records whose `asked_at` is older than `RECORD_RETENTION`, defined as `ANSWER_WINDOW.max(freshness)` (`ANSWER_WINDOW` is 120 s in `own_change_log.rs`; make it `pub(crate)` there and reuse it), the same reason `OwnChangeLog::retention` exists: no answer still in flight and no record a running listing just stored is ever dropped, so the newest-answer rule and `has_record` (`dir.rs`) keep working.
  - Trigger: when the table holds more than `PRUNE_AT` (1024) records and either it doubled since the last prune or `PRUNE_INTERVAL` (1 s) passed, the way `OwnChangeLog::prune` does. The prune compares against the `at`/`sent_at` instant the call was given, not `Instant::now()`, so the unit test can stamp the triggering call in the future.
  - The mount root's record is kept (`last_known_root_attr` answers from it while the server is down).
  - The `latest` callers handle `None` by asking the server (`readlink`, `fetch_record`) or by a default.
- **B-25: documented, as the spec's fallback says.** Without `forget`, per-file facts cannot be dropped safely (the served ETag must outlive the open). The mount spec "Known limitations" and the README "Mount limitations" name the growth: one inode and one small per-file entry for every path the mount has seen, until it exits.
- **B-26: a pure check, tested on its own.** A wrong-length answer cannot be produced through the real server today (a stale served ETag already ends in `412`, spec Verified paragraph). `load_into` calls `fn check_range_answer(requested: &Range<u64>, received: usize) -> Result<(), RangeMismatch>` after each chunk (mismatch = `received != end - start`, longer or shorter; a longer answer misplaces bytes too). On `Err` it invalidates the path's record (as `RecordOnFailure::DropIfStale` does, so the kernel's retry re-stats) and returns `ESTALE`, logged with both lengths. The unit test pins the check; the review checks the call.
- **B-28: orphan and renumber in `ino_for`.**
  - When the stored kind differs, `ino_for` orphans the old inode (its handles keep working, nothing is uploaded) and maps the path to a fresh number.
  - When the old kind was `Dir`, everything below the path is orphaned too (the folder's children no longer exist under a file), the way `detach_replaced` treats a rename over a folder.
  - `ROOT_INO` is never renumbered: for the root, `ino_for` keeps today's behaviour (it only updates the kind).
  - `add_local` goes through `ino_for`, so a local create over a path whose old inode had another kind gets a fresh number too.
  - `GENERATION` stays 0: numbers are never reused, which the adapter's comment already claims.
- **B-05: `If-Match` on the whole `GET`, one retry, and the kernel re-reads the size.**
  - `get_if_changed` gains `if_match: Option<&ETag>` (the only callers are the mount and `crates/mindmount-server/tests/it/client.rs`).
  - `open_whole` and both `GET`s in `fetch_whole` send the record's ETag (none when the record has none).
  - A `412` means the file changed after its record: `open` invalidates the record and calls `self.inner.notifier.inval_inode(ino)` (as `store_whole` does for a changed version, so the kernel drops the old size), then runs the size decision once more with a fresh `stat` (`WHOLE_OPEN_ATTEMPTS = 2`). A second `412` is `ESTALE`, logged.
  - No byte cap on the client: with `If-Match`, a body of another version never arrives.
- **B-06: one helper, `spawn_blocking` with cloned file handles, and no await inside the save's publish window.**
  - `buffer.rs` gets `async fn off_runtime<T: Send + 'static>(work: impl FnOnce() -> io::Result<T> + Send + 'static) -> io::Result<T>` (a join error becomes `io::Error::other`).
  - `WriteBuffer::upload_body` and `WriteBuffer::append_from` become `async` and run their file work through it on `File::try_clone()`d handles (`append_from` adds `other.len()` to `self.len` after the copy).
  - `store_whole`'s `content.insert` and `load_into`'s copy from a cached file run in `spawn_blocking` (clone `MountCore`).
  - `cache_saved` copies **in the background**, detached like `cache_chunk_in_background`, calling `files.set_cached` from the task. Rule (stated in Task 6): nothing awaits between `mark_saved` and `apply_own_change` in `after_upload`; an await there lets a `getattr` answer the old times (it would also blur the X-6 reproduction).
  - `drop_front` stays: it is bounded (spec Verified paragraph). The prefetcher's `cache_inline_content` stays too: it is bounded by `prefetch_inline_max_bytes` (64 KiB).
  - Awaiting under the WriteState mutex and the InodeLock is allowed (spec).
- **B-06 test: deterministic, small.** On a current-thread runtime, a spawned task sets a flag; then `upload_body().await` on a few-KiB buffer (the in-memory branch); then the flag must be set. Before the fix `upload_body` has no await point, so the task cannot run (red); after it, awaiting the `spawn_blocking` handle lets it run (green). No large buffer: dev builds hash slowly, and a timing bound would depend on the host's load. The streamed branch (above 64 MiB) goes through the same helper; the review checks it. No e2e: the kernel path does not decide it.
- **X-5: the parent's fresh record decides, with no request.** `create` (plain and exclusive) and `mkdir` refuse with `EACCES` when the parent is not local and its **fresh** record (`MetaCache::fresh`) says `can_write == false`. No fresh record means the server decides (as today); a local parent counts as writable. This matches what the kernel already does for non-root callers with the same attributes (mode `0555`, `default_permissions`). Core test only: the e2e stack runs in open mode.
- **X-7: in `fetch_meta`, every ancestor.** When a `fetch_meta` answer is a hit, `inodes.mark_folder_on_server(&folder)` runs for **every** ancestor of the path up to the mount root, next to the existing `forget_emptied_up_to` (one lock). It changes only `LocalFolder` inodes (a no-op otherwise, so the path itself and pending creates are untouched) and sends no request; then those folders' listings and `rmdir` go to the server. Marking only the parent would lose a nested local folder from its local parent's listing (`merge_local_children`). The optional `rmdir` `stat` from the spec is not done (YAGNI). E2E in `test_two_mounts.py`, as the spec asks.
- **H-2 text.** For a link at `link` with a target outside `root`: one `..` for each segment of the link's folder below the root, then `.mindmount/outside-root/`, then the target's segments. A link in the root folder gets `.mindmount/outside-root/elsewhere/x`; one at `/r/a/b/l` under root `/r` gets `../../.mindmount/outside-root/elsewhere/x`. Lookups below `.mindmount` answer `ENOENT` (`core/lookup.rs`), so it always dangles. The constant `OUTSIDE_ROOT_DIR_NAME = "outside-root"` lives in `names.rs` next to `STATUS_DIR_NAME`. The e2e stack gets a fourth mount, `mount-rooted`, with `--root /rooted` (a missing root folder answers default root attributes, `getattr_root`).
- **B-04 and X-8: a rename gate of in-flight roots.** New `crates/mindmount-mount/src/core/rename_gate.rs`:
  - `pub(crate) struct RenameGate` (a `std::sync::Mutex` over the registered roots and passes, each with an id, plus a `tokio::sync::Notify`);
  - `pub(crate) async fn begin_rename(&self, from: &FsPath) -> RenameRoot`: registers `from` as a root and creates the `RenameRoot` guard **at once, before its first await**, then waits (holding the guard) until no pass at or below `from` is left. A `begin_rename` future dropped while it waits drops the guard, which unregisters the root;
  - `pub(crate) async fn pass(&self, path: &FsPath) -> PathPass`: waits while a root is at or above `path`, then registers the pass;
  - dropping a `RenameRoot` or `PathPass` unregisters it and wakes waiters (`notify_waiters`); a waiter creates and `enable()`s its `notified()` future before it checks, so no wake-up is lost.
  - `MountCore` gets `async fn pass_for(&self, ino: Ino) -> Result<Option<PathPass>, Errno>`: none for an orphan or a virtual node; else it takes a pass on the inode's path and, if a rename changed that path while it waited, drops it and tries again with the new path.
  - **Entrants** take the pass before any InodeLock: `save_handle` (flush, fsync), `release_write`, `setattr` with a size (both branches), `save_for_shutdown` (`core/shutdown.rs`); `create` and `mkdir` take a pass on the parent (`pass_for(parent)`) before they resolve the parent's path, and hold it until the new entry is in the inode table. `release_write` returns `()`: a `pass_for` error there (an unknown inode) means no pass, and the uninstall and detach that follow still run.
  - **Not entrants, on purpose:** `open_for_write`. Its commits (`truncate_buffer`, Task 1's B-27 commit) only settle a pending append, and a pending append comes only from a gated save or from a state already in the rename's lock set. Written into the spec's "Lock order" paragraph so nobody "fixes" it.
  - **Renames** call `begin_rename(&from)` right after `from == to` and the descendant check, before `find`, `writers_below` and `lock_inodes`, and hold it until `apply_own_change` has run.
  - **Lock order (added to the mount spec):** rename root, then InodeLocks; path pass, then InodeLock. Nothing waits for a root or a pass while holding an InodeLock. A rename's own internal saves (`settle_pending_upload`, `upload_pending_create`) call `commit` directly and take no pass.
  - **Out of scope:** the rename *target* is not a root. A create inside an empty folder that a rename is replacing (`mv a b` over an empty `b`) is not gated. Named in the spec's "Known limitations".
  - Rejected alternative: one mount-wide `RwLock` (the spec's smallest change). Writers are preferred, so one `mv` would make every save on the mount wait.
- **B-04 test harness: the existing seam.** `h.core.hold_answers(RequestKind::Move)` sends the move and holds its answer: the server has moved the folder and the mount has not applied it yet, exactly the window of the bug. `hold.entered().await` signals that the answer is held; `hold.release()` lets it through. No proxy change. The harness is `Harness::with_config` with `metadata_freshness = 60 s`, so opens during the hold make no `stat`.
- **B-04 e2e:** none. The race is a userspace ordering, deterministic only in the core test with the held answer; an e2e `mv` during a write would pass or fail by timing.
- **B-11 errno (wave 4 left it here): unchanged.** A folder rename over the server's subtree cap stays `EFBIG`. `EXDEV` would make `mv` copy the tree file by file through the mount, a larger change nobody asked for.
- **X-6: reproduce, then decide.** Task 11 runs `ftruncate/00.t` alone in a throwaway e2e stack with `RUST_LOG=mindmount_mount=debug`. If the logs show the window the spec names (a `getattr` between `mark_saved` and `put_own` in `after_upload` answering the old ctime), the task writes a core test that shows the old ctime and fixes it by publishing the saved change before clearing the unsaved time; it then drops the baseline line. If not, nothing is changed in code: the evidence goes into X-6's section and X-6 stays open.
- **Per-task test scope:** each task runs `cargo test --locked -p mindmount-mount`; Task 5 adds the server's `client::` tests; tasks that touch `adapter.rs`/`runner.rs` add `linux-check.sh`. Task 12 runs the whole workspace and the e2e.

## Flagged as dangerous

- **B-07, the FUSE `forget` half: skipped.** Dropping an inode on `forget` is safe only if the mount counts every entry the kernel was given exactly as the kernel does: `lookup`, `create`, `mkdir`, the negative-entry rule (ino 0 is not counted), and `readdirplus`, where an entry counts only if `reply.add` accepted it and the kernel itself sends a `forget` for entries it failed to link. A count that is one too low drops an inode the kernel still uses: later `getattr`/`read` on a valid handle answer `ENOENT`/`EIO`. The core suite cannot model the kernel's counting, and the e2e can only show the common path (`drop_caches` in a privileged container); a miscount would show as rare `EIO`s on live handles. Needed before doing it: a counting layer in the adapter with a property test against a model of the kernel's `nlookup`, plus an e2e that drops caches during fsx. Until then, B-07 is `**Partly fixed**` (records pruned) and the growth is documented (B-25).
- **B-04 and X-8: done, but the riskiest change of the wave.** A new wait sits in front of every save and create. Deadlock freedom rests on the lock-order rule above and on the root guard existing before `begin_rename` waits; Task 10 adds a deadlock guard test (concurrent renames and saves on a multi-thread runtime under a timeout) and a cancellation test besides the two red tests, and the e2e runs pjdfstest's `rename` suite and fsx through it. Reviewers check every entrant takes its pass before its InodeLock, and that no code waits for a pass while holding an InodeLock.
- **H-2** changes what `readlink` returns for out-of-root links: a script that read the absolute server path from it now gets the status-folder text. Accepted (owner decision).
- **X-5** can refuse a create the server would allow when the parent's fresh record predates an ACL change (at most the freshness window, 1 s by default; the kernel refuses non-root callers on the same attributes anyway). Accepted.

---

### Task 1: B-27, `open(O_RDWR)` after a lost append replays it first

**Files:**
- Modify: `crates/mindmount-mount/src/core/write/open.rs` (`join_write_state`)
- Test: `crates/mindmount-mount/tests/it/append.rs`
- Modify: mount spec "Lost saves", open-bugs spec (B-27)

**Interfaces:**
- Consumes: `MountCore::commit(&InodeGuard, &mut WriteState)`, `WriteState::pending()`.

- [ ] **Step 1: Write the failing test** `an_rdwr_open_after_a_lost_append_replays_it` in `tests/it/append.rs`, after `a_lost_append_response_is_replayed_not_applied_twice` (same setup: `Harness::behind_proxy()`, seed `/log` with `"a\n"`, open with `append_mode()`, write `"b\n"` at the end, `proxy.set(Mode::DropResponse)`, `flush` is `Err(Errno::EIO)`, `proxy.set(Mode::Pass)`). Then:

  ```rust
  let rdwr = OpenMode { read: true, write: true, ..OpenMode::default() };
  let opened = h.core.open(ino, rdwr).await.expect("the pending append is settled first");
  assert_eq!(h.core.read(opened.fh, 0, 64).await.unwrap(), &b"a\nb\n"[..]);
  h.core.release(opened.fh).await;
  h.core.release(append.fh).await;
  assert_eq!(h.server_bytes("/log").await, b"a\nb\n");
  ```

- [ ] **Step 2: Run it.** `cargo test --locked -p mindmount-mount --test it append::an_rdwr_open_after_a_lost_append_replays_it`. Expected: FAIL at the `open` (`EIO`, "fsync first").
- [ ] **Step 3: Implement.** In `join_write_state`'s read branch, before `switch_to_whole`: `if state.pending().is_some() { self.commit(inode, state).await?; }`, with a doc line: the InodeLock is held, so the unknown append is settled the way `truncate_buffer` settles it.
- [ ] **Step 4: Run it.** Expected: PASS. Then the whole `append::` filter.
- [ ] **Step 5: Docs.** Mount spec "Lost saves": one sentence, an `O_RDWR` open of a file with an unsettled append replays the append first. Spec B-27 row and Status: `fixed in wave 6 (this commit): `join_write_state` commits a pending append before switching to the whole file; `it::append::an_rdwr_open_after_a_lost_append_replays_it`.`
- [ ] **Step 6: Checks** (Global Constraints), then commit: `fix(mount): replay a lost append before an O_RDWR open`.

### Task 2: B-26, a range answer of another length is `ESTALE`

**Files:**
- Modify: `crates/mindmount-mount/src/core/write/open.rs` (`load_into`, new `check_range_answer`, unit tests)
- Modify: open-bugs spec (B-26)

**Interfaces:**
- Produces: `fn check_range_answer(requested: &Range<u64>, received: usize) -> Result<(), RangeMismatch>` (private; `struct RangeMismatch { expected: u64, received: u64 }`).

- [ ] **Step 1: Add the check with today's behaviour** (always `Ok(())`) and the test module at the end of `open.rs`:

  ```rust
  #[test]
  fn a_range_answer_of_another_length_is_stale() {
      assert!(check_range_answer(&(0..10), 10).is_ok());
      let short = check_range_answer(&(1_048_576..2_097_152), 4).unwrap_err();
      assert_eq!((short.expected, short.received), (1_048_576, 4));
      assert!(check_range_answer(&(0..10), 11).is_err());
  }
  ```

- [ ] **Step 2: Run it.** `cargo test --locked -p mindmount-mount --lib core::write::open::tests`. Expected: FAIL (`unwrap_err` on `Ok`).
- [ ] **Step 3: Implement** the comparison (`u64::try_from(received)` against `requested.end - requested.start`, `!=`), and in `load_into` call it after each `read_range`; on `Err`, invalidate the path's record (`self.inner.meta.lock().invalidate(path)`) and return `self.log_failure(Op::Load, path, Errno::ESTALE, &format!("range {start}..{end} answered {received} bytes"))`. Doc comment: the version is not the size the buffer expects, so its bytes would land at the wrong offsets.
- [ ] **Step 4: Run it.** Expected: PASS.
- [ ] **Step 5: Spec** B-26 row and Status: `fixed in wave 6 (this commit): `load_into` refuses a range answer of another length than asked with `ESTALE`, logged, and drops the record (defence in depth; the real server answers `412` first); `core::write::open::tests::a_range_answer_of_another_length_is_stale`.`
- [ ] **Step 6: Checks**, then commit: `fix(mount): treat a range answer of the wrong length as a changed version`.

### Task 3: B-28, a path that changes kind gets a new inode

**Files:**
- Modify: `crates/mindmount-mount/src/inodes.rs` (`ino_for`, doc of `InodeTable`, unit tests)
- Modify: `crates/mindmount-mount/src/adapter.rs` (the `GENERATION` comment, only if its wording no longer holds)
- Test: `crates/mindmount-mount/tests/it/lookup.rs`, `crates/mindmount-mount/tests/it/write.rs`
- Test (e2e): `docker/mount-e2e/tests/test_behaviour.py`
- Modify: mount spec "Metadata" (inode numbers), README "Mount", open-bugs spec (B-28)

**Interfaces:**
- Produces: `InodeTable::ino_for(&mut self, path, kind) -> Ino` unchanged in signature; a kind change now returns a fresh number and orphans the old inode (and, for an old folder, everything below it). `ROOT_INO` keeps its number.

- [ ] **Step 1: Unit tests** in `inodes.rs`:
  - `a_path_that_changes_kind_gets_a_new_inode`: `ino_for(/a, File)` then `ino_for(/a, Dir)` differ; the old inode is `orphaned` with kind `File`; `find(/a)` is the new one; `ino_for(/a, Dir)` again returns the new one.
  - `a_folder_that_becomes_a_file_orphans_its_children`: `ino_for(/a, Dir)`, `ino_for(/a/x, File)`, then `ino_for(/a, File)`: `find(/a/x)` is `None` and the old `/a/x` inode is orphaned.
  - `the_root_keeps_its_number`: `ino_for(&FsPath::root(), Kind::File)` returns `ROOT_INO`.
- [ ] **Step 2: Core tests.**
  - `tests/it/lookup.rs`, `a_file_replaced_by_a_folder_gets_a_new_inode_and_its_handle_keeps_reading` (`Harness::with_short_freshness()`): put `/a` = `"file"`, look it up, open it read-only and read it; through the API delete `/a` and put `/a/inner`; sleep `PAST_FRESHNESS`; lookup `/a` again: found, kind `Dir`, ino different; the old handle still reads `"file"`; `getattr(old_ino)` answers kind `File`.
  - `tests/it/write.rs`, `a_write_handle_on_a_file_replaced_by_a_folder_saves_nothing` (`Harness::with_short_freshness()`): put `/w` = `"old"`; open `/w` with `write_mode()`, write `"new"`; through the API delete `/w` and put `/w/inner`; sleep `PAST_FRESHNESS`; lookup `/w` (a folder now); `flush(fh)` is `Ok` and uploads nothing (`h.counts()` shows no new `Put`); the server still has `/w/inner`. Before the fix the flush is an `If-Match` PUT to the folder's path and fails (`ESTALE`).
- [ ] **Step 3: Run them.** `cargo test --locked -p mindmount-mount --lib inodes::tests`, then `--test it lookup::a_file_replaced`, then `--test it write::a_write_handle_on_a_file_replaced`. Expected: FAIL.
- [ ] **Step 4: Implement** in `ino_for`: for any path but the root, when the stored kind differs, detach the path (and, when the old kind was `Dir`, every path below it, as `detach_replaced` does) and fall through to the fresh-number branch. Update the `InodeTable` doc ("a path that changes kind gets a new number; the old inode is an orphan for its handles").
- [ ] **Step 5: Run** the tests and `cargo test --locked -p mindmount-mount`. Expected: PASS.
- [ ] **Step 6: E2E test** (not run here; Task 12 runs it) in `test_behaviour.py`, `test_a_file_replaced_by_a_folder_shows_as_a_folder_and_its_handle_keeps_working(folder)`: `put(f"{folder}/f", "old")`; `fd = os.open(f"{MOUNT_B}{folder}/f", os.O_RDONLY)`; `os.read(fd, 16) == b"old"`; `api("DELETE", f"/v1/files{folder}/f")`; `put(f"{folder}/f/inner", "x")`; `time.sleep(PAST_FRESHNESS_SECONDS)`; `assert os.path.isdir(f"{MOUNT_B}{folder}/f")` (was `EIO`); `assert os.fstat(fd).st_size == 3`; `os.pread(fd, 16, 0) == b"old"`; close.
- [ ] **Step 7: Docs.** Mount spec "Metadata": inode numbers are never reused; a path that changes kind gets a new number (a folder's children are orphaned with it). README "Mount": one line, same. Spec B-28 row and Status: `fixed in wave 6 (this commit): `ino_for` orphans the old inode (and a folder's children) and gives the path a new number when its kind changes; `inodes::tests::a_path_that_changes_kind_gets_a_new_inode`, `it::lookup::a_file_replaced_by_a_folder_gets_a_new_inode_and_its_handle_keeps_reading`, `it::write::a_write_handle_on_a_file_replaced_by_a_folder_saves_nothing`, e2e `test_a_file_replaced_by_a_folder_shows_as_a_folder_and_its_handle_keeps_working`.`
- [ ] **Step 8: Checks** (also `linux-check.sh` if `adapter.rs` changed), then commit: `fix(mount): give a path that changes kind a new inode number`.

### Task 4: B-07 (records pruned) and B-25 (growth documented)

**Files:**
- Modify: `crates/mindmount-mount/src/meta.rs` (`MetaCache::new` gains the root, pruning, unit test; its four existing tests pass `FsPath::root()`), its constructor call in `core/mod.rs` (`config.root.clone()`), `crates/mindmount-mount/src/own_change_log.rs` (`ANSWER_WINDOW`, `PRUNE_AT`, `PRUNE_INTERVAL` become `pub(crate)` for reuse)
- Modify: mount spec "Metadata" and "Known limitations", README "Mount limitations", open-bugs spec (B-07, B-25)

**Interfaces:**
- Produces: `MetaCache::new(freshness: Duration, root: FsPath) -> Self`; `RECORD_RETENTION` = `ANSWER_WINDOW.max(freshness)` (computed in `new`).

- [ ] **Step 1: Test with today's behaviour.** Add the `root` parameter (stored, unused) and a `#[cfg(test)] fn len(&self) -> usize`. Test `records_older_than_the_retention_are_pruned` (freshness 1 s, root `/r`; `now = Instant::now() + ANSWER_WINDOW + Duration::from_secs(10)`, as `own_change_log.rs` tests do, with the same scoped `#[expect(clippy::unchecked_time_subtraction, ...)]` or `checked_sub`):
  - `put_at` the root and `PRUNE_AT` other paths with `sent_at = now - ANSWER_WINDOW - 1 s`;
  - `put_at` one path with `sent_at = now - ANSWER_WINDOW + 1 s` (inside the retention);
  - `put_at` one new path with `sent_at = now` (the trigger: more than `PRUNE_INTERVAL` after construction);
  - `assert_eq!(cache.len(), 3)` (the root, the one inside the retention, the new one) and `assert!(cache.latest(&p("/r")).is_some())`.
- [ ] **Step 2: Run it.** `cargo test --locked -p mindmount-mount --lib meta::tests`. Expected: FAIL (`PRUNE_AT + 3`).
- [ ] **Step 3: Implement** pruning in `put_at` and `put_own`: with the trigger described in "Decisions for the controller" and the given instant as "now", drop records whose `asked_at` is older than `now - retention` (`checked_sub`), except the root. Doc comment: why the retention is `ANSWER_WINDOW.max(freshness)` (no in-flight answer and no record a running listing just stored is dropped).
- [ ] **Step 4: Run** the test and `cargo test --locked -p mindmount-mount`. Expected: PASS.
- [ ] **Step 5: Docs.** Mount spec "Metadata": records unused for 120 s (or the freshness window, if longer) are dropped from memory. "Known limitations": the mount keeps an inode and a small per-file entry for every path it has seen until it exits (FUSE `forget` is not honoured); the README "Mount limitations" gets the same line. Spec rows and Status lines:
  - B-07: `**Partly fixed** (wave 6). ` and `**Status:** partly fixed in wave 6 (this commit): `MetaCache` drops records older than `ANSWER_WINDOW.max(freshness)`; `forget` is not honoured (flagged in the wave 6 plan: the kernel's lookup counting cannot be tested here), so inodes still live for the mount's lifetime; `meta::tests::records_older_than_the_retention_are_pruned`.`
  - B-25: `**Documented** (wave 6). ` and `**Status:** documented in wave 6 (this commit): the growth is listed in the mount spec "Known limitations" and the README; dropping the entries needs B-07's `forget`.`
- [ ] **Step 6: Checks**, then commit: `fix(mount): drop metadata records nobody can still need`.

### Task 5: B-05, a file that grew after its record opens by ranges

**Files:**
- Modify: `crates/mindmount-client/src/endpoints/files.rs` (`get_if_changed` gains `if_match`), `crates/mindmount-server/tests/it/client.rs` (its two calls pass `None`)
- Modify: `crates/mindmount-mount/src/remote.rs` (`get_if_changed`), `crates/mindmount-mount/src/core/read.rs` (`open`, `open_whole`, `fetch_whole`, `get_whole`)
- Test: `crates/mindmount-mount/tests/it/read_small.rs`
- Modify: mount spec "Content", open-bugs spec (B-05)

**Interfaces:**
- Produces: `Client::get_if_changed(&self, path: &FsPath, if_none_match: Option<&ETag>, if_match: Option<&ETag>) -> Result<Fetched>`; `Remote::get_if_changed(path, if_none_match, if_match)`. In `read.rs`, `open_whole` answers `Result<WholeOpen, Errno>` with `enum WholeOpen { Opened(Opened), Changed }` (`Changed` = the server answered `412` to `If-Match`). Constant `WHOLE_OPEN_ATTEMPTS: usize = 2`.

- [ ] **Step 1: Write the failing test** `a_file_that_grew_after_its_record_opens_by_ranges` in `tests/it/read_small.rs`. Harness with `whole_file_max_bytes = 64 * 1024` and `metadata_freshness = 60 s` (so the small record stays fresh). Put `/g` = 8 KiB; look it up (records 8 KiB). Through the API put `/g` = 1 MiB of a known pattern. Record `before = h.counts()`. Open `/g` read-only and read 4 KiB at 512 KiB:

  ```rust
  assert_eq!(read, pattern[512 * 1024..516 * 1024]);
  assert!(
      !h.cached_content_files().iter().any(|(name, _)| name.ends_with("-whole")),
      "the grown file was not downloaded whole"
  );
  assert!(delta(&before, &h.counts())[RequestKind::Range] > 0);
  assert!(h.notifier.invalidated_inodes().contains(&ino), "the kernel re-reads the size");
  ```

  (use the counts helper the other `read_small` tests use). Doc comment: the record has an ETag; a record without one opens whole with no `If-Match` (Review Focus 4).
- [ ] **Step 2: Run it.** `cargo test --locked -p mindmount-mount --test it read_small::a_file_that_grew`. Expected: FAIL on the `-whole` assertion.
- [ ] **Step 3: Client.** Add `if_match`: when given, send `If-Match` with it. Update the mount's `Remote` wrapper and the two server test calls (`None`).
- [ ] **Step 4: Mount.** As "Decisions for the controller" (B-05) says: `If-Match` on the whole `GET`s; a `ClientError::Api { status: 412, .. }` from them returns `WholeOpen::Changed` without logging; `open` loops up to `WHOLE_OPEN_ATTEMPTS`, and on `Changed` runs `meta.invalidate(&path)` and `notifier.inval_inode(ino)`, then `existing_meta` again and the size decision; after the last attempt, `ESTALE` through `log_failure` ("changed during open"). Update the stale doc comment on `open_whole` ("a file that grew ... never reaches this whole-body GET").
- [ ] **Step 5: Run** the test, `cargo test --locked -p mindmount-mount`, `cargo test --locked -p mindmount-server --test it client::`. Expected: PASS.
- [ ] **Step 6: Docs.** Mount spec "Content", small files: the whole `GET` carries `If-Match` with the record's ETag; a file that changed since answers `412`, the kernel's cached size is dropped, and the open re-stats once (a file now large switches to ranges). Spec B-05 row and Status: `fixed in wave 6 (this commit): the whole `GET` sends `If-Match` with the record's ETag and a `412` drops the record and the kernel's size and re-runs the size decision once; `it::read_small::a_file_that_grew_after_its_record_opens_by_ranges`.`
- [ ] **Step 7: Checks**, then commit: `fix(mount): pin the whole-file GET to the version its size came from`.

### Task 6: B-06, large buffer and cache copies run off the runtime

**Files:**
- Modify: `crates/mindmount-mount/src/buffer.rs` (`off_runtime`, async `upload_body`, async `append_from`, unit test)
- Modify: `crates/mindmount-mount/src/core/write/upload.rs` (`send_whole` awaits `upload_body`; `cache_saved` copies in a detached `spawn_blocking` task that calls `files.set_cached`), `core/write/mod.rs` (`switch_to_whole` awaits `append_from`), `core/read.rs` (`store_whole` inserts in `spawn_blocking`), `core/write/open.rs` (`load_into`'s cached-file copy in `spawn_blocking`), any other caller the compiler names (`tests/write_memory.rs`, buffer unit tests)
- Modify: open-bugs spec (B-06)

**Interfaces:**
- Produces: `async fn off_runtime<T: Send + 'static>(work: impl FnOnce() -> io::Result<T> + Send + 'static) -> io::Result<T>` (crate-private in `buffer.rs`); `pub async fn upload_body(&self) -> io::Result<(reqwest::Body, String)>`; `pub async fn append_from(&mut self, other: &WriteBuffer) -> io::Result<()>`.

- [ ] **Step 1: Make `upload_body` `async` with today's body** (still synchronous inside) and fix the callers' `.await`. Write the test in `buffer.rs`:

  ```rust
  /// Building an upload body awaits its file work, so other tasks on the runtime run
  /// meanwhile (FUSE requests are answered from the same workers).
  #[tokio::test(flavor = "current_thread")]
  async fn building_an_upload_body_yields_to_other_tasks() {
      let dir = tempfile::tempdir().unwrap();
      let mut buffer = WriteBuffer::new(dir.path()).unwrap();
      buffer.write_at(0, &[7u8; 4096]).unwrap();
      let ran = Arc::new(AtomicBool::new(false));
      tokio::spawn({
          let ran = ran.clone();
          async move { ran.store(true, Ordering::SeqCst) }
      });
      buffer.upload_body().await.unwrap();
      assert!(ran.load(Ordering::SeqCst), "the other task ran while the body was built");
  }
  ```

- [ ] **Step 2: Run it.** `cargo test --locked -p mindmount-mount --lib buffer::tests::building_an_upload_body`. Expected: FAIL (no await point, the task never ran).
- [ ] **Step 3: Implement** `off_runtime` and move `upload_body`'s file work (both branches) into it on a `try_clone`d `File` and the length; then `append_from` the same way; then the content-cache copies as "Decisions for the controller" (B-06) says. In `after_upload`, nothing awaits between `mark_saved` and `apply_own_change`: `cache_saved` only starts its detached task. Doc comment on `off_runtime`: FUSE requests are answered from the runtime's workers, so work that reads or hashes up to 5 GiB must not run on them.
- [ ] **Step 4: Run** the test and `cargo test --locked -p mindmount-mount` (`write_memory` included). Expected: PASS.
- [ ] **Step 5: Spec** B-06 row and Status: `fixed in wave 6 (this commit): the upload body (read and hash), the append-to-whole copy and the content-cache copies run in `spawn_blocking`; the saved-file cache copy is detached so a save publishes its new record without an await; `buffer::tests::building_an_upload_body_yields_to_other_tasks`.`
- [ ] **Step 6: Checks**, then commit: `fix(mount): hash and copy large buffers off the async workers`.

### Task 7: X-5, a create in a read-only folder is refused at once

**Files:**
- Modify: `crates/mindmount-mount/src/core/write/open.rs` (`create`), `core/namespace.rs` (`mkdir`), `core/mod.rs` (new `check_parent_writable`)
- Test: `crates/mindmount-mount/tests/it/write.rs`
- Modify: mount spec "Permissions and modes", README "Mount", open-bugs spec (X-5)

**Interfaces:**
- Produces: `pub(crate) fn check_parent_writable(&self, parent: &FsPath) -> Result<(), Errno>` (no request; `EACCES` only when the parent is not local and its fresh record has `can_write == false`).

- [ ] **Step 1: Write the tests** in `tests/it/write.rs`, with the setup `it::lookup::unwritable_entries_show_read_only_modes` uses (`Harness::as_user("alice")`, `h.server.set_acl("/ro", &[(PrincipalType::User, "alice", true, false)])` after seeding `/ro/seed`):
  - `a_create_in_a_read_only_folder_is_refused_at_once`: look up `/ro`; record `h.counts()`; `create(ro, "x", write_mode())` and `mkdir(ro, "d")` are both `Err(Errno::EACCES)`; no request was sent (`counts` unchanged).
  - `a_create_in_a_prefetched_folder_follows_its_record` (Review Focus 5): `Harness::new()` (open mode); put `/p/q/seed`; drive a subtree prefetch the way `it::prefetch` tests do (the `opendir`s within the recursive window); then `create` in `/p/q` (whose record came from the prefetch, `root_can_write` true) is `Ok`. It passes before and after the fix: it pins that a prefetched record allows.
- [ ] **Step 2: Run them.** `cargo test --locked -p mindmount-mount --test it write::a_create_in_a`. Expected: the first FAILS (`create` succeeds).
- [ ] **Step 3: Implement** `check_parent_writable` and call it in `create` (both modes) and `mkdir` right after `check_create_name`.
- [ ] **Step 4: Run** them and `cargo test --locked -p mindmount-mount`. Expected: PASS.
- [ ] **Step 5: Docs.** Mount spec "Permissions and modes": `create` and `mkdir` in a folder whose fresh record says it is not writable answer `EACCES` at once, for root too (no request). README "Mount": one line. Spec X-5 row and Status: `fixed in wave 6 (this commit): `create` and `mkdir` refuse with `EACCES` when the parent's fresh record says `can_write: false`; `it::write::a_create_in_a_read_only_folder_is_refused_at_once`.`
- [ ] **Step 6: Checks**, then commit: `fix(mount): refuse a create in a read-only folder at once`.

### Task 8: X-7, local folders another client wrote into are found by a lookup inside them

**Files:**
- Modify: `crates/mindmount-mount/src/core/mod.rs` (`fetch_meta`)
- Test: `crates/mindmount-mount/tests/it/dirs.rs`; e2e `docker/mount-e2e/tests/test_two_mounts.py`
- Modify: mount spec "Folders", README "Mount limitations" (the bullet "An empty folder this mount keeps or made with `mkdir` shows only this mount's entries until a listing of its parent ..."), open-bugs spec (X-7)

**Interfaces:**
- Consumes: `InodeTable::mark_folder_on_server(&mut self, folder: &FsPath)`.

- [ ] **Step 1: Write the failing tests** in `tests/it/dirs.rs`, mount A (`Harness::new()`) and B (`h.second_mount()`); A never lists the root:
  - `a_local_folder_lists_another_mounts_files_after_a_lookup_inside`: A `mkdir(root, "d")`; B `mkdir(root, "d")`, then B writes `/d/f` (`write_file`); A looks up `f` inside A's `d` (found); then `h.names_in(d_on_a).await == ["f"]`, and `rmdir(root, "d")` on A is `Err(Errno::ENOTEMPTY)`.
  - `nested_local_folders_list_and_refuse_rmdir_after_a_lookup_inside`: A `mkdir d`, `mkdir d/e`; B writes `/d/e/f`; A looks up `f` inside A's `d/e`; then `names_in(d_on_a)` still contains `"e"`, `names_in(e_on_a) == ["f"]`, and `rmdir(root, "d")` on A is `Err(Errno::ENOTEMPTY)`.
- [ ] **Step 2: Run them.** `cargo test --locked -p mindmount-mount --test it dirs::a_local_folder_lists`, then `dirs::nested_local_folders`. Expected: FAIL (`names_in` is empty; `rmdir` succeeds).
- [ ] **Step 3: Implement** in `fetch_meta`: on a hit, under the same lock as `forget_emptied_up_to`, `mark_folder_on_server` for every ancestor of the path below or at the mount root.
- [ ] **Step 4: Run** them and `cargo test --locked -p mindmount-mount`. Expected: PASS.
- [ ] **Step 5: E2E test** (Task 12 runs it), `test_a_local_folder_shows_another_mounts_files_once_one_is_looked_up(folder)`: `put(f"{folder}/.keep", "")`; `os.mkdir(f"{MOUNT_A}{folder}/d")`; `os.mkdir(f"{MOUNT_B}{folder}/d")`; write `f"{MOUNT_B}{folder}/d/f"` = `"x"`; `wait_until(lambda: get(f"{folder}/d/f") == b"x")`; `open(f"{MOUNT_A}{folder}/d/f").read() == "x"`; `os.listdir(f"{MOUNT_A}{folder}/d") == ["f"]`; `os.rmdir` on A raises `OSError` with `errno.ENOTEMPTY`. Do not list `f"{MOUNT_A}{folder}"` in the test.
- [ ] **Step 6: Docs.** Mount spec "Folders": replace "Until the parent is listed, the folder's own listing shows only this mount's entries" with: the folder (and every local folder above it) is listed from the server once a listing of its parent shows it or a lookup finds an entry below it. README "Mount limitations": the same change to the bullet named above. Spec X-7 row and Status: `fixed in wave 6 (this commit): a lookup hit below local folders marks them as on the server; `it::dirs::a_local_folder_lists_another_mounts_files_after_a_lookup_inside`, `it::dirs::nested_local_folders_list_and_refuse_rmdir_after_a_lookup_inside`, e2e `test_a_local_folder_shows_another_mounts_files_once_one_is_looked_up`.`
- [ ] **Step 7: Checks**, then commit: `fix(mount): list local folders from the server once an entry below them is found`.

### Task 9: H-2, a link outside the mount root dangles inside the status folder

**Files:**
- Modify: `crates/mindmount-mount/src/attr.rs` (`link_text`, its tests), `crates/mindmount-mount/src/names.rs` (`OUTSIDE_ROOT_DIR_NAME`)
- Modify (e2e): `docker/mount-e2e/docker-compose.yaml` (service `mount-rooted`; runner `depends_on`), `docker/mount-e2e/tests/conftest.py` (`MOUNT_ROOTED = "/share/rooted/fs"`), `docker/mount-e2e/tests/test_behaviour.py` (new test)
- Modify: mount spec "Links", README "Mount", open-bugs spec (H-2)

**Interfaces:**
- Produces: `pub const OUTSIDE_ROOT_DIR_NAME: &str = "outside-root";`; `link_text(link, target, root) -> String` keeps its signature.

- [ ] **Step 1: Replace the test** `link_text_outside_the_root_is_absolute` with `link_text_outside_the_root_dangles_in_the_status_folder`:

  ```rust
  assert_eq!(link_text(&p("/r/l"), &p("/elsewhere/x"), &p("/r")), ".mindmount/outside-root/elsewhere/x");
  assert_eq!(link_text(&p("/r/a/b/l"), &p("/elsewhere/x"), &p("/r")), "../../.mindmount/outside-root/elsewhere/x");
  ```

- [ ] **Step 2: Run it.** `cargo test --locked -p mindmount-mount --lib attr::tests`. Expected: FAIL (absolute text).
- [ ] **Step 3: Implement** the text (see "Decisions for the controller", H-2) with `STATUS_DIR_NAME` and `OUTSIDE_ROOT_DIR_NAME`; update the doc comment.
- [ ] **Step 4: Run** it and `cargo test --locked -p mindmount-mount`. Expected: PASS.
- [ ] **Step 5: E2E stack and test** (Task 12 runs them). Compose: `mount-rooted`, like `mount-ro` but `command: ["--server", "http://mindmount:7070", "mount", "/share/rooted/fs", "--root", "/rooted", "--uid", "1000", "--gid", "1000"]` and its healthcheck on `/share/rooted/fs/.mindmount/status`; the runner waits for it healthy. Test `test_a_link_outside_the_root_dangles_in_the_status_folder(folder)`: `put(f"{folder}/target.txt", "host must not see this")`; `put(f"/rooted{folder}/.keep", "")`; `api("POST", "/v1/links", {"path": f"/rooted{folder}/out", "target": f"{folder}/target.txt"})`; then (with `wait_until`, up to `PAST_FRESHNESS_SECONDS`) `os.readlink(f"{MOUNT_ROOTED}{folder}/out") == f"../.mindmount/outside-root{folder}/target.txt"`; opening it raises `FileNotFoundError`.
- [ ] **Step 6: Docs.** Mount spec "Links": the out-of-root text and why it always dangles (owner decision H-2). README "Mount": the same in one sentence. Spec H-2 row and Status: `fixed in wave 6 (this commit): `readlink` of an out-of-root link answers `[../…/].mindmount/outside-root/<target>`, which never resolves on the host; `attr::tests::link_text_outside_the_root_dangles_in_the_status_folder`, e2e `test_a_link_outside_the_root_dangles_in_the_status_folder`.`
- [ ] **Step 7: Checks**, then commit: `fix(mount): point out-of-root links into the status folder`.

### Task 10: B-04 and X-8, saves and creates wait for a rename above them

**Files:**
- Create: `crates/mindmount-mount/src/core/rename_gate.rs` (gate and its unit tests); register it in `core/mod.rs` (module, `Inner::renames`, `pass_for`)
- Modify: `core/namespace.rs` (`rename` begins the root; `mkdir` takes a pass), `core/write/open.rs` (`create` takes a pass), `core/write/release.rs` (`save_handle`, `release_write`), `core/write/mod.rs` (`setattr`), `core/shutdown.rs` (`save_for_shutdown`)
- Test: `crates/mindmount-mount/tests/it/namespace.rs`
- Modify: mount spec ("Rename": the wait; a new "Lock order" paragraph; "Known limitations": drop the misplaced-create line, add the rename-target gap), README "Mount" / "Mount limitations" (drop the same limitation if listed), open-bugs spec (B-04, X-8)

**Interfaces:**
- Produces: `RenameGate::begin_rename(&self, from: &FsPath) -> RenameRoot`, `RenameGate::pass(&self, path: &FsPath) -> PathPass` (both `async`, `pub(crate)`); `MountCore::pass_for(&self, ino: Ino) -> Result<Option<PathPass>, Errno>`.
- Consumes: the test seam `MountCore::hold_answers(RequestKind::Move) -> Arc<Hold>` (`Hold::entered().await`, `Hold::release()`).

- [ ] **Step 1: Write the failing tests** in `tests/it/namespace.rs` (`Harness::with_config` with `metadata_freshness = 60 s`, so opens during the hold make no `stat`; `#[tokio::test(flavor = "multi_thread", worker_threads = 4)]` like the existing rename/upload tests):
  - `a_save_opened_during_a_folder_rename_lands_at_the_new_path`. Doc comment: the file is opened **after** the rename computed its lock set (spec B-04). Put `/d/x` = `"old"` and look up `/d` and `/d/x`; `let hold = h.core.hold_answers(RequestKind::Move)`; spawn `rename(root, "d", root, "e")`; `hold.entered().await` (the server has moved `d`); `open(x_ino, truncate_mode())`, write `"new"`, spawn `flush(fh)`; `let early = tokio::time::timeout(Duration::from_millis(300), &mut flush).await`; `hold.release()`; the rename joins `Ok`; the flush (from `early` or awaited after the release) is `Ok`; `h.server_bytes("/e/x") == b"new"`; `h.server_lacks("/d/x")`. Before the fix the flush PUTs `If-Match` to `/d/x`, which the server already moved, and fails with `ESTALE`.
  - `an_exclusive_create_during_a_folder_rename_lands_at_the_new_path`: put `/d/seed`, look up `/d`; same hold; after `entered`, spawn `create(d_ino, "n", exclusive_mode())`; `let early = timeout(300 ms, &mut create).await`; `hold.release()`; both `Ok`; the server has `/e/n` and `h.server_lacks("/d/n")`. Before the fix the create completes inside `early` and the server has `/d/n` (it re-created `d`).
- [ ] **Step 2: Run them.** `cargo test --locked -p mindmount-mount --test it namespace::a_save_opened_during_a_folder_rename` and, separately, `namespace::an_exclusive_create_during`. Expected: FAIL.
- [ ] **Step 3: Gate.** Create `rename_gate.rs` with the API above (the `RenameRoot` guard exists before `begin_rename`'s first await) and unit tests (tokio tests with `tokio::time::timeout` guards):
  - `a_pass_below_a_root_waits_for_it`;
  - `a_root_waits_for_passes_below_it`;
  - `passes_elsewhere_do_not_wait`;
  - `a_cancelled_rename_leaves_no_root`: take a pass on `/d/x`; `timeout(50 ms, gate.begin_rename(&p("/d")))` times out; drop the pass; a new `pass(&p("/d/y"))` completes at once.

  Run `cargo test --locked -p mindmount-mount --lib core::rename_gate`.
- [ ] **Step 4: Wire it** as "Decisions for the controller" says: `rename` holds a `RenameRoot` from before `find`/`writers_below` until after `apply_own_change`; `save_handle`, `release_write`, `setattr` and `save_for_shutdown` take `pass_for(ino)` before `lock_inode` (`release_write` goes on without a pass if `pass_for` fails); `create` and `mkdir` take `pass_for(parent)` before resolving the parent's path and hold it until the entry is in the table.
- [ ] **Step 5: Deadlock guard** `concurrent_renames_and_saves_never_deadlock` (`flavor = "multi_thread", worker_threads = 4`; no hold; `tokio::time::timeout(60 s)`): 3 files in `/o/i/`, each written and flushed 20 times by its own task, while **separate** tasks rename `/o` to `/o2` and back, `/o/i` (or `/o2/i`, whichever exists; tolerate `ENOENT`) to `j` and back, and one of the files itself to another name and back, 20 times each. All tasks finish; each file's last content is on the server at its final path (Review Focus 1 and 2).
- [ ] **Step 6: Run** the namespace tests and `cargo test --locked -p mindmount-mount`. Expected: PASS.
- [ ] **Step 7: Docs.** Mount spec:
  - "Rename": a save or create at or below a path being renamed waits for the rename and then uses the new path.
  - New paragraph "Lock order" in the write path: a rename registers its source as an in-flight root before it computes its lock set, waits for the saves and creates already running below it, then takes InodeLocks. A save or create takes a path pass (it waits while a root is at or above its path) before its InodeLock. Nothing waits for a root or a pass while holding an InodeLock; a rename's own saves take no pass. `open_for_write` takes no pass: its commits only settle a pending append, which comes only from a gated save or a state already in the rename's lock set.
  - "Known limitations": remove "A new file created inside a folder while that folder is being renamed can be saved under the old folder path"; add "A create inside an empty folder that a rename is replacing is not held back (only the rename's source is)".
  - README: drop the removed limitation if it is listed.
  - Spec rows and Status lines for B-04 and X-8: `fixed in wave 6 (this commit): a rename gate (in-flight rename roots, `core/rename_gate.rs`) makes saves and creates below a path being renamed wait for it; <the two test names>, deadlock guard `concurrent_renames_and_saves_never_deadlock`.`
- [ ] **Step 8: Checks** (also `linux-check.sh`: the core entry points the adapter calls change), then commit: `fix(mount): make saves and creates wait for a rename above them`.

### Task 11: X-6, reproduce the stale ctime after `ftruncate`

**Files:**
- No code change unless the cause is shown. Then: the file the logs point at, a core test in `tests/it/write.rs`, the baseline line `ftruncate/00.t:15` in `docker/mount-e2e/known-pjdfstest-failures.txt`.
- Modify: open-bugs spec (X-6: findings, or Status if fixed)

- [ ] **Step 1: Reproduce** in a throwaway stack (nothing else heavy runs; the image build is long). An override file in the scratch directory sets `RUST_LOG: mindmount_mount=debug` on `mount-a`. Build one service per image, as `run.sh` does:

  ```bash
  P=mindmount-x6-repro
  C=(docker compose -p $P -f docker/mount-e2e/docker-compose.yaml -f <scratch>/x6-override.yaml)
  "${C[@]}" build mount-a runner
  "${C[@]}" build migrate
  "${C[@]}" up -d --no-build --wait
  "${C[@]}" exec -T runner python3 -c 'import sys; sys.path.insert(0, "/tests"); from conftest import put; put("/x6/.keep", "")'
  "${C[@]}" exec -T runner sh -c 'cd /share/a/fs/x6 && for i in 1 2 3 4 5; do sh /opt/pjdfstest/tests/ftruncate/00.t; done' > target/x6-run.log 2>&1
  "${C[@]}" logs mount-a > target/x6-mount-a.log
  "${C[@]}" down -v
  docker/mount/cleanup-share.sh "${MINDMOUNT_SHARE_DIR:-/var/lib/docker/mindmount-share}/e2e"
  ```

  (The working folder comes from a server `put`, as the suite's `.keep` does, not from `mkdir` through the mount.) If `setattr`/`getattr` answers are not logged at debug, add a temporary `tracing::debug!` (not committed) and repeat.
- [ ] **Step 2: Decide.** Does test 15 fail on every run, and do the logs show a `getattr` answer with the old ctime after the `setattr` reply? Name the code path.
  - **Cause shown:** write a core test that reproduces the order through `MountCore` (fails), fix it (for the spec's window: publish the saved change before `mark_saved` clears the unsaved time), run it green, remove the baseline line, and set X-6's row to `**Fixed** (wave 6). ` with a Status line naming the test.
  - **Not shown:** no code change. Add the findings (what was logged, which window it rules out) to X-6's section under a `**Wave 6 (reproduction):**` line; X-6 stays open.
- [ ] **Step 3: Checks** (if code changed), then commit: `fix(mount): <what changed>` or `docs(specs): x-6 reproduction notes`.

### Task 12: full checks, the mount e2e, and the spec summary

**Files:**
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (intro line, Summary table, the `(this commit)` markers)

- [ ] **Step 1: Host checks**, one at a time: `cargo fmt --all --check`; `cargo clippy --locked --all-targets -- -D warnings`; `cargo clippy --locked --all-targets --features mindmount-cli/mount -- -D warnings`; `cargo test --locked --workspace` (background; wait for the notice).
- [ ] **Step 2:** `docker/dev/linux-check.sh` (background). Expected: exit 0.
- [ ] **Step 3: Mount e2e, once.** `docker/mount-e2e/run.sh --bench > target/wave6-e2e.log 2>&1` (background, about 20 min here). Expected: "e2e: all green", including the new tests (`test_a_file_replaced_by_a_folder_...`, `test_a_local_folder_shows_...`, `test_a_link_outside_the_root_...`), pjdfstest with no unexpected failure, fsx, and the shutdown checks. Bench rows over their time targets are informational on this host; report them. If a new e2e test fails, fix it in its own commit (`test(mount-e2e): ...`) and run the e2e again.
- [ ] **Step 4: Baseline.** If Task 11 removed `ftruncate/00.t:15`, the green pjdfstest above proves it. No other baseline line is expected to change; the suite does not fail on lines that no longer fail, so the report says that only Task 11 touched the baseline.
- [ ] **Step 5: Spec.** Replace every `(this commit)` with its task's short hash (`git log --oneline` on this branch). Update the intro sentence (what wave 6 fixed, partly fixed and documented) and the Summary table counts: B-04, B-05, B-06, B-26, B-27, B-28 fixed; B-07 partly fixed (still open); B-25 documented (still open); H-2, X-5, X-7, X-8 fixed; X-6 per Task 11.
- [ ] **Step 6: Commit** `docs(specs): open bugs summary after wave 6`, then report: `git log --oneline` of the wave, the test and e2e results, the bench rows, and every decision taken on the way.
