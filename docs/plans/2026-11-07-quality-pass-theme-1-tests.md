# Quality pass, theme 1 (test code) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make the test suite trustworthy: delete redundant tests, make weak assertions exact, share duplicated test helpers, and move misplaced tests, without changing production behaviour.

**Architecture:**
- Shared helpers come first: the server's `tests/common`, the testkit, the mount's `tests/common`, and the CLI harness.
- The deletions and stronger assertions that use them come next.
- Each task is limited to one crate's test code. Production code changes only where a task says it adds a test hook.

**Tech Stack:** Rust 2024; tokio tests; testcontainers (Postgres, S3) through `mindmount-testkit`; axum test server; clap CLI.

**Spec:** `docs/specs/2026-11-07-mindmount-quality-pass-design.md` (section "Theme 1: test code"). The evidence for every ID is in `docs/specs/2026-11-07-mindmount-quality-review.md`.

## Global Constraints

- No wire or API behaviour change. Status codes, JSON shapes and header names stay as they are. Theme 1 changes test code only, plus the test hooks named in a task.
- External config keys and `MINDMOUNT_*` env vars do not change.
- Mount performance does not change. Mount lock order does not change.
- Every task leaves the workspace green:
  - `cargo fmt --all --check`;
  - `cargo clippy --all-targets -- -D warnings`;
  - the task's test modules while working. Several module filters go after `--`, as in `cargo test -p mindmount-server --test it -- acl:: links::`;
  - then `cargo test --workspace` before the commit (spec binding rule 5);
  - for mount and CLI changes, also `docker/dev/linux-check.sh`.
- Mount code is never mounted on the macOS host. Linux-only code (`adapter.rs`, `runner.rs`) is checked with `docker/dev/linux-check.sh`.
- Never run two `cargo test` at once.
- A test is deleted only when another test still covers its behaviour. The task names that covering test.
- No new dependencies or dev-dependencies. Property and snapshot tests become table tests.
- Integration tests stay one `tests/it` binary per crate. Add modules there, not new test binaries.
- Follow the house style: match the surrounding code, comments only for a non-obvious why, named constants, early returns.
- Commits:
  - the message is `test(<crate>): <what changed>`, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`;
  - stage files by explicit path;
  - commit on branch `test/quality-pass-theme-1`, created from `docs/quality-pass-spec`. That branch holds the spec, the evidence and this plan;
  - never push or open a PR without the user's go-ahead.
- At the end, run the full `cargo test --workspace`, `docker/dev/linux-check.sh` and `docker/mount-e2e/run.sh`.

---

## Task order and labels

Tasks are numbered 1–49 for execution. Each heading also keeps its section label (S1–S25, M1–M12, C1–C12); the notes and cross-references inside tasks use those labels.

- Tasks 1–25 (S): server and testkit test code. Task 1 (S1) changes the testkit `anchor()` signature and also edits `crates/mindmount-mount/tests/it/namespace.rs`.
- Tasks 26–37 (M): mount test code. M12 runs before M11 (M11 stays last). Run after the S tasks (M3 uses the testkit).
- Tasks 38–49 (C): proto, client and CLI test code. Task 44 (C7) changes `Cargo.lock` (removes an unused dev-dependency).
- Order inside each section is binding; the notes below list the dependencies.

The R-tests-02 site tables for tasks 15–17 (S15–S17) are in `docs/plans/2026-11-07-quality-pass-theme-1-tests-appendix.md`.

## Notes from the section authors

These notes record where the plan departs from the review evidence, and why. Read them before the tasks they name.

### Section S: Server and testkit tests (tasks 1–25)

All paths are relative to the repo root `/Users/orlevi/work_dev/mindmount`. Server test paths are
under `crates/mindmount-server/`. **Line numbers are those of commit `ec1aacb`** (before any task of
this plan). Earlier tasks move lines, so every edit also quotes the code it changes: find the edit
by the quoted code, use the line only as a hint.

Commands used below:

- server integration tests (need Docker; testcontainers start by themselves):
  `cargo test -p mindmount-server --test it <module>::`
- server unit tests: `cargo test -p mindmount-server --lib <path>::`
- the other server test binaries that include `tests/common`: `cargo test -p mindmount-server --test openapi`,
  `cargo test -p mindmount-server --test query_plans`, and `cargo build --release -p mindmount-server --tests`
  for `tests/bench.rs` (its tests are `#[ignore]`d; a build is enough to check it compiles).
- every task ends with `cargo fmt --all --check` and `cargo clippy --all-targets -- -D warnings`.

Never run two `cargo test` at once (CLAUDE.md).

Task order: shared helpers (S1-S9), deletions (S10-S11), strengthening (S12-S21), restructuring
(S22-S25). Appendices S-A, S-B and S-C hold the site tables for R-tests-02 (S15-S17).

---

**Evidence corrections and narrowed items**

1. **ST-D01 carrier option dropped.** Every "explicit carrier" copy (access.rs:50-58,
   files_read.rs:186-193, files_write.rs:405-410, resolver.rs:27-35) names the nearest existing
   ancestor of the link path, which `db_insert_link` already uses; an option would have no caller.
   Task S5 converts them to plain `db_insert_link`.
2. **ST-T01 `files_delete.rs:47-54`:** the evidence also calls the following root delete redundant.
   It is not: the root delete of `/real.md` and the counts after it check that deleting a link's
   target removes the link and records one `unlink` change. Task S10 deletes only the 403.
3. **ST-T01 `links.rs:142-145`:** deleted with the 403 as the spec says, although the count also
   covered the 400/404/409 refusals above it. Those now assert their codes (S16), but no test
   checks that a refused link writes nothing. Restore the count (without the 403) if the reviewer
   prefers.
4. **ST-D03 narrowed further:** `Actor::list` is not added (no caller after the rewrites). `stat`,
   `move_path`, `edit` are. `idempotency.rs` keyed builders and the `concealment.rs` `Route` arms stay
   (as the spec says). The four `status_with_token` copies collapse into per-module actor helpers
   (`acl_request`, `anchor_request`, `link_request`) because each sends a different body.
5. **R-tests-12:** a process-wide pool is unsafe here: each `#[tokio::test]` has its own runtime
   and a sqlx connection dies with the runtime that opened it. S2 uses one lazily opened owner pool
   per `TestApp` (1 connection).
6. **R-tests-13:** `dead_code` cannot simply be dropped: `openapi`, `query_plans` and `bench` include
   `tests/common` and use a few items. S2 moves the allow onto their `mod common;` lines and marks
   the two items only those binaries use (`owner_raw`, `neighbour_roots_sql`).
7. **R-tests-11 (server):** no `tempfile` dev-dependency on the server (binding rule 8); a small
   drop guard does the job (S1 testkit, S9 client.rs).
8. **R-tests-08 (server):** one table test for `required_literals` (S20). The proto `path.rs` and
   mount `buffer.rs` parts belong to the proto and mount sections.
9. **R-tests-02 size:** the real count of status-only refusals in scope is about 205 assertion
   sites (the ~135 of the evidence plus table rows and loops). Appendices S-A/S-B/S-C list each with
   its code and producing line. Stay-status-only exceptions: axum rejections (history.rs:112) and
   HEAD answers (no body); tallies of racing 412s in concurrency.rs.
10. **PR #3 item 1:** the settings 403s come from the paths check, not the scope check; S15 asserts
    `message == OUTSIDE_PATHS` (a public production constant) to tell them apart.
11. **R-tests-15:** `client.rs:188` (`next_cursor.is_some()`, an opaque cursor) stays. history.rs:247
    now asserts the exact stored context; S14's proof step confirms the stored shape.
12. **`assert_refused` takes no label.** Loop sites keep the body (which names the path) in the
    failure message; `rejects_bad_moves` (S25) reads the body itself to keep its case labels.

**Cross-section dependencies**

- S1 edits `crates/mindmount-mount/tests/it/namespace.rs:196` (`anchor(path)` gains `None`). The mount
  section must not also change that line, or must run after S1.
- S1 puts `JwtIssuer`, `TestServer::spawn_jwt`, `ADMIN_SCOPES`, `READ_WRITE_SCOPES` in the testkit.
  The CLI section can replace its harness `Issuer`/`Fs::jwt` (`crates/mindmount-cli/tests/it/harness.rs:24-108`)
  with them (R-tests-06 CLI part) and drop its own temp-file handling (R-tests-11 CLI part).
- R-client-cli-15's optional `ClientError::Api.status: StatusCode` is a client-crate change: not
  done here.
- Not in this section (mount or CLI sites of shared IDs): R-tests-03 mount `read_large.rs`,
  `prefetch.rs`, `write.rs:79`; R-tests-05 (all mount); R-tests-07 CLI `every_command.rs:41`;
  R-tests-08 proto and mount; R-tests-10 mount races; R-tests-11 mount `unreachable_core` and CLI
  harness; R-tests-13 mount `tests/common/mod.rs:1` and CLI `harness.rs:1`; R-tests-15 mount
  `workdir.rs:102`.
- Left out on purpose: R-tests-04's `tests/bench.rs:174` loop (a separate `#[ignore]`d binary; it
  could use `common::wait_until` now, but nobody runs it in CI); R-tests-07's `folders.rs:73` and
  `acl.rs:75` (long, but each asserts one behaviour through several steps; no split was specified).

**Order inside this section:** S1 → S2 → (S3..S9 in order) → S10 → S11 → S12..S14 (independent) →
S15, S16, S17 (S17 before S22) → S18 → S19 → S20, S21 → S22 → S23 → S24 → S25 (after S15 and S16).
Test-count changes: S10 −2, S11 −2, S22 −2, S23 −2, S25 +2.

**Size:** 25 tasks, above the 6-12 guideline, because this section carries most of theme 1. Safe
merges if the coordinator wants fewer: S3+S4, S12+S13+S14, S19+S20, S23+S24.

**Reviewer checks:** S2's `owner_pool` must stay per `TestApp`; S8's `wait_for_lock_waiter` and `wait_until_blocked_by` rely on
the app role seeing the server's query text in `pg_stat_activity` (same role, as concurrency.rs does
today); S19 may surface a real race: report, do not loosen.

---

### Section M: Mount tests (tasks 26–37)

All paths are relative to the repo root `/Users/orlevi/work_dev/mindmount`. Mount paths are under
`crates/mindmount-mount/`. Line numbers are those of commit `ec1aacb`; tasks earlier in this
section move lines, so every edit below is given as exact old/new text. Locate it by the text and
the test name, not by the number alone.

Commands used in this section:

- core integration tests (need Docker, containers start automatically):
  `cargo test -p mindmount-mount --test it <module>::`
- lib unit tests: `cargo test -p mindmount-mount --lib`
- list tests without running them: `cargo test -p mindmount-mount --test it -- --list 2>/dev/null | grep -c ': test$'`
- Linux-only `src/adapter.rs` / `src/runner.rs`: `docker/dev/linux-check.sh` (never build or run the mount natively for a real mount).
- Every task ends with `cargo fmt --all`, then `cargo fmt --all --check` and `cargo clippy --all-targets -- -D warnings`.
- Never run two `cargo test` at once.

---

**Evidence corrections**
- M-D04: the offline `core()` builder is at `src/core/mod.rs:503-507` (review: `:500-507`) and `src/core/prefetcher.rs:320-324` (review: `:317-324`).
- R-tests-03: `prefetch.rs:264` does not wait for read-ahead. It waits out a configured 200 ms freshness window, which is the R-tests-05 pattern, so it is handled in M9.
- R-tests-15, mount: `workdir.rs:102` (`assert!(mount.is_ok(), "{:?}", mount.err())`) expects success and prints the error. It is fine as it is and is left alone. The real mount instance is `remote.rs:19` (a known 404 asserted as `is_err()`), done in M5. `failures.rs:150` (`flushing.await.unwrap().is_err()` after a shutdown deadline) is left: which errno a flush gets there is not pinned by the spec.
- R-tests-05: the count is 24 freshness sleeps of 1100 ms plus `LONG_AFTER_FAILURE`. 22 of them change, and so does `prefetch.rs:264` (23 sites in M9's table); `lookup.rs:55` (it asserts the 1 s default) and `prefetch.rs:96` (the window is also the snapshot lifetime, see M9) stay at 1 s; `LONG_AFTER_FAILURE` stays.
- M-D01: the review's suggestion `core.create` for `a_server_name_wins_...` does not work as written. A create installs a live write state, whose size (0) overrides the server's size in the listing. M2 uses a `mkdir` folder as the local entry instead (reason in the M2 table).

**IDs with no mount sites (skipped)**
- R-tests-01: the mount `Harness::put` already unwraps (`tests/common/mod.rs:115-117`), and every `h.api()` setup call unwraps. There are no mount sites.
- R-tests-04: every listed site is in the server. The one similar mount loop (`failures.rs:177-184`) moves to `wait_until` in M8.
- R-tests-07: no mount sites are listed. One mount grab-bag name (`dirs.rs:9`) is renamed in M2 rather than split; the reason is there.
- R-tests-13: the mount part is only the blanket `#![allow(dead_code)]` (M11). The import and `impl` layout items are server-only.

**Scope choices to check**
- M3 Step 10 goes slightly beyond the review's four exclusive-create literals. It also replaces seven literals that copy the existing `truncate_mode()` / `write_mode()`: `namespace.rs` (3), `prefetch.rs` (3), `write_memory.rs` (1). It is the same finding. Drop Step 10 if you want the strict list.
- R-mount-rest-09: `NoopNotifier` (`src/notify.rs:13-17`) has no user anywhere in the workspace. It is left as it is, because deleting unused production code is not a test hook. It is a theme 2 candidate.
- M9 values: 250 ms window, 500 ms wait (stated default). `lookup.rs:67` `a_record_read_often_still_expires` (4 × 400 ms) could also use the short window, but it is not in the review's list and was not touched.
- M10 flips 11 tests to multi-thread. A failure there is a production bug, not a test task. Step 2 says to stop and report.
- R-tests-08 (mount part, `src/buffer.rs`) is Task 36 (M12): a table of step sequences checked against a `Vec<u8>` model, in place of `proptest`. It did not fit an existing M task, so it is a new task. The three hand-written buffer tests stay as examples.

**Cross-section dependencies**
- R-tests-03/04: the server section adds its own `wait_until` in `crates/mindmount-server/tests/common`. The mount one in M8 is separate (each test crate has its own `common`), with the same name and contract. The mount version takes a sync closure, because every mount condition is a sync counter read.
- M1 must come before M3 (`test_support` uses `RecordingNotifier` under `cfg(test)`, which the gate allows).
- M2 must come before M3 (M2 deletes `dir.rs`'s `p()`).
- M11 must come last in this section (dead_code). M12 (Task 35a) only touches `src/buffer.rs` and can go anywhere before it.
- The order of M4-M10 is free. They touch shared files (`write.rs`, `failures.rs`, `tests/common/mod.rs`), so every edit is given as text, not line numbers.

**For the reviewer**
- M2's `a_server_name_wins_over_a_local_entry_of_the_same_name` was not run while drafting. It depends on `merge_local_children` skipping a server-listed name and on `ino_for` updating the local inode's kind to `File`. Both were read in `src/core/dir.rs:225-238` and `src/inodes.rs:67-89`.
- M8 Step 5's comment about the current-thread runtime is load-bearing. If anyone later flips that test to multi-thread, the "nothing logged" check could race.
- No spec or README change: no mount behaviour changes in this section.

### Section C: Proto, client and CLI tests (tasks 38–49)

Scope: the `#[cfg(test)]` modules of `mindmount-proto` and `mindmount-client`, and the CLI's
`tests/it` binary and `#[cfg(test)]` modules. The client's integration tests in
`crates/mindmount-server/tests/it/client*.rs` belong to another section.

Commands used in this section (all from the repo root `/Users/orlevi/work_dev/mindmount`):

- proto unit tests: `cargo test -p mindmount-proto <filter>`
- client unit tests: `cargo test -p mindmount-client --lib <filter>`
- CLI unit tests: `cargo test -p mindmount-cli --bin mindmount <filter>` (the CLI is a bin-only
  crate: there is no `--lib` target, see the notes)
- CLI integration tests: `cargo test -p mindmount-cli --test it <module>::` (needs Docker)
- Linux-only CLI code (`src/mount.rs`, the `mount` tests in `src/main.rs`): `docker/dev/linux-check.sh`
  (several minutes; run it in the background and wait for its completion notice)
- Every task ends with `cargo fmt --all --check` and `cargo clippy --all-targets -- -D warnings`.
  CLI tasks also run `docker/dev/linux-check.sh` (binding rule 5).
- Never run two `cargo test` at once.

---

**Evidence corrections**
- The CLI crate has no library target (`src/main.rs` only, `[[bin]] name = "mindmount"`). The brief's `cargo test -p mindmount-cli --lib` does not exist; unit tests run with `--bin mindmount`, as `docker/dev/linux-check.sh` already does.
- CC-T04's second review says `mint_rejects_a_ttl...`'s `-1` case is the only guard against reverting `ttl` to `i64`. That is wrong for clap 4.6.7: `--ttl -1` is refused as an unknown short flag before any value parser runs (no `allow_negative_numbers`), so `-1` would be refused with `i64` too. The guard is actually the `u32::MAX + 1` case. Task C11 makes both cases reach the parser (`--ttl=...`) and asserts `ValueValidation`.
- CC-T01 lists `restore` among the untested text outputs. `restore` prints `Written` (`history.rs:53`), already pinned by `output.rs:207` `a_write_shows_its_version_or_says_it_is_unknown`. No new restore test.
- CC-T03: rather than move the `anchor_removed` assertion into another test (which would make that test assert two things, see R-tests-07), Task C8 narrows `anchor_set_turns_snapshots_on` to that one assertion and renames it `anchor_rm_names_the_removed_anchor`. The duplicate snapshot setup is gone, as the spec wants. Test count stays 26.
- R-tests-09: the text half is Task C10 (CC-T01's formatter unit tests) and the JSON half is Task C12; `insta` is ruled out by binding rule 8. C12 uses unit tests over the printed types: a literal JSON document is read into the proto type, printed with `--json` and compared exactly, so a renamed, added or dropped field fails. The CLI-only types (`Done`, `Written`, `GrepResults`, `CatFile`) are compared with exact `json!` literals. The only server-backed addition is `acl clear` → `{"acl_cleared": ..}` in `tests/it/admin.rs`, the one `Done` mapping no integration test pinned. C12 lists every command covered in a table.
- C12 depends on C6 (`assert_success`), C9 (files.rs test imports) and C10 (the search and history test modules and the `AT` constant). It must come last among the CLI tasks.
- P-T02: the spec keeps `changes_query_encodes_its_time_range_and_op`. The new table fills every `ChangesQuery` field too, so the two overlap on RFC 3339 and `op` encoding. The kept test still adds the fractional-second case (`.500Z`). Kept to follow the spec.
- R-tests-15 CLI sites: the review lists none by file. Task C11 covers the ones where the error has more than one cause (`token.rs`, `settings.rs`, `main.rs` mount owner, `mount.rs` settings file) and Task C10 the two `is_ok()` in `search.rs`. It deliberately leaves `acl_entry.rs:90` (single error path), `cat.rs:180` and `basics.rs:73` (absence checks).

**Behaviour bug for GitHub issues (not fixed here; theme 1 does not change behaviour)**
- `FsPath::root().rebase(&FsPath::root(), &p("/z"))` returns the unvalidated `FsPath("/z/")` (`crates/mindmount-proto/src/path.rs:187-198`: `from` is root so `rest = "/"`, which is not empty, so the result is `"/z" + "/"`). No caller rebases the root itself today (`batch/read.rs:409` excludes `cursor == prefix`; link and move sources are never `/`; mount `inodes.rs:216,242` rename sources are never root), so it is latent. Fix: return `to.clone()` when `self == from` regardless of root, or document the precondition. Task C3 asserts only the reachable root cases.

**Cross-section dependencies**
- Task C7 removes `uuid` from the CLI's `[dev-dependencies]` and updates `Cargo.lock`. If another section edits `Cargo.lock` in the same branch, re-run `cargo check` before committing so the lock stays consistent (`linux-check.sh` uses `--locked`).
- Task C7 fixes only the CLI sites of R-tests-06, R-tests-11 and R-tests-13. The server (`tests/common/mod.rs:306-317`, `#![allow(dead_code)]`) and mount (`tests/common/mod.rs:1`, `:259`) sites belong to other sections.
- Task C7 (Task 44) depends on Task 1 (S1): it uses the testkit's `TestServer::spawn_jwt`, `JwtIssuer::token(.., paths)`, `ADMIN_SCOPES` and `READ_WRITE_SCOPES`, and drops the CLI harness's own `Issuer` and temp key file. The CLI's R-tests-11 site is fixed by S1's `RemovedOnDrop` in `spawn_jwt`.
- Task C6 (rename) must land before C8 (C8's code uses `assert_success()`). Line numbers in C8 shift after C6's `cargo fmt`; C8 identifies the blocks by their text.
- The client integration tests in `crates/mindmount-server/tests/it/client*.rs` are untouched here. Task C2 relies on `client_routes.rs:32-33` as the covering test; if another section edits that file, the coverage claim should be re-checked.

**For the reviewer**
- C5's `sent_headers` builds a real `reqwest::Client` (`Client::new`). On a Linux box without `ca-certificates`, client construction can panic (CLAUDE.md gotcha for the mount); the server `tests/it` client tests already build clients the same way, so this adds no new requirement.
- C10's tests depend on `to_rfc3339` printing `+00:00` for `Utc` (chrono's `to_rfc3339` never uses `Z`); the test pins that, which is the current CLI output.

---

### Task 1 (S1): testkit admin calls through the client, `anchor` snapshots option, JWT issuer in the testkit

**Files:**
- Modify: `crates/mindmount-testkit/src/lib.rs:1-25` (imports), `:258-340` (`admin`, `set_acl`, `link`, `anchor`), end of file (new JWT items)
- Modify: `crates/mindmount-testkit/Cargo.toml:13` (drop `serde_json`, now unused)
- Modify: `crates/mindmount-mount/tests/it/namespace.rs:196` (the only caller of `anchor`)

**Covers:** R-client-cli-15 (testkit `admin()`), ST-D02 (testkit part: `anchor()` takes a snapshots
option), R-tests-06 (testkit part: the JWT keypair and issuer setup move into the testkit),
R-tests-11 (server part: the public-key file is removed even when the spawn panics).

**Interfaces:**
- Consumes: `mindmount_client::Client::{set_acl, create_link, put_anchor}` (`crates/mindmount-client/src/endpoints/admin.rs:39,49,58`), `mindmount_server::auth::dev::{TokenRequest, generate_keypair, mint_token}`.
- Produces:
  - `TestServer::anchor(&self, path: &str, snapshots: Option<bool>)`
  - `TestServer::spawn_jwt() -> (TestServer, JwtIssuer)`
  - `pub struct JwtIssuer` with `token(&self, tenant: &str, subject: &str, scope: &str, paths: Option<&[&str]>) -> String`, `expired_token(&self, tenant: &str, subject: &str, scope: &str) -> String`, `admin_token(&self, tenant: &str) -> String`
  - `pub const ADMIN_SCOPES: &str = "fs:read fs:write fs:admin"`, `pub const READ_WRITE_SCOPES: &str = "fs:read fs:write"`
  - `set_acl`, `restrict`, `link` keep their signatures.

- [ ] **Step 1: Replace `admin()` and the three admin helpers**

In `crates/mindmount-testkit/src/lib.rs`, delete `async fn admin(..)` (lines 258-280) and replace
`set_acl`, `link` and `anchor` (lines 282-340) with:

```rust
    /// `entries`: (principal type, id, can_read, can_write).
    pub async fn set_acl(&self, path: &str, entries: &[(PrincipalType, &str, bool, bool)]) {
        let request = SetAclRequest {
            path: p(path),
            entries: entries
                .iter()
                .map(|(principal_type, id, can_read, can_write)| AclEntry {
                    principal_type: *principal_type,
                    principal_id: (*id).to_owned(),
                    can_read: *can_read,
                    can_write: *can_write,
                })
                .collect(),
        };
        self.client()
            .set_acl(&request)
            .await
            .unwrap_or_else(|error| panic!("set_acl {path}: {error}"));
    }

    /// Makes `path` readable and writable by `user` only.
    pub async fn restrict(&self, path: &str, user: &str) {
        self.set_acl(path, &[(PrincipalType::User, user, true, true)])
            .await;
    }

    /// Creates a link through `POST /v1/links` as root, which also materializes the target's
    /// anchor.
    pub async fn link(&self, path: &str, target: &str, traverse: bool) {
        let request = CreateLinkRequest {
            path: p(path),
            target: p(target),
            traverse,
        };
        self.client()
            .create_link(&request)
            .await
            .unwrap_or_else(|error| panic!("link {path} -> {target}: {error}"));
    }

    /// Anchors `path` as root; `snapshots` as in `PutAnchorRequest` (`None` inherits).
    pub async fn anchor(&self, path: &str, snapshots: Option<bool>) {
        let request = PutAnchorRequest {
            path: p(path),
            snapshots,
        };
        self.client()
            .put_anchor(&request)
            .await
            .unwrap_or_else(|error| panic!("anchor {path}: {error}"));
    }
```

(`restrict` is unchanged; it is repeated so the block replaces lines 282-340 in one piece.)

- [ ] **Step 2: Add the JWT issuer and `spawn_jwt` to the testkit**

Append to `crates/mindmount-testkit/src/lib.rs`:

```rust
pub const ADMIN_SCOPES: &str = "fs:read fs:write fs:admin";
pub const READ_WRITE_SCOPES: &str = "fs:read fs:write";

const JWT_ISSUER: &str = "mindmount-test-issuer";
const JWT_AUDIENCE: &str = "mindmount-test";
const JWT_TTL_SECS: i64 = 3600;
const JWT_ADMIN_SUBJECT: &str = "setup";

/// Signs tokens that a server spawned with `TestServer::spawn_jwt` accepts.
pub struct JwtIssuer {
    private_pem: String,
}

impl JwtIssuer {
    pub fn token(
        &self,
        tenant: &str,
        subject: &str,
        scope: &str,
        paths: Option<&[&str]>,
    ) -> String {
        self.token_expiring_at(tenant, subject, scope, paths, unix_now() + JWT_TTL_SECS)
    }

    /// A token that expired an hour ago, signed like a valid one.
    pub fn expired_token(&self, tenant: &str, subject: &str, scope: &str) -> String {
        self.token_expiring_at(tenant, subject, scope, None, unix_now() - JWT_TTL_SECS)
    }

    /// An unrestricted admin token, for setting data up in JWT mode.
    pub fn admin_token(&self, tenant: &str) -> String {
        self.token(tenant, JWT_ADMIN_SUBJECT, ADMIN_SCOPES, None)
    }

    fn token_expiring_at(
        &self,
        tenant: &str,
        subject: &str,
        scope: &str,
        paths: Option<&[&str]>,
        expires_at: i64,
    ) -> String {
        mint_token(
            &self.private_pem,
            &TokenRequest {
                issuer: JWT_ISSUER.to_owned(),
                audience: JWT_AUDIENCE.to_owned(),
                tenant: tenant.to_owned(),
                subject: subject.to_owned(),
                groups: Vec::new(),
                scope: scope.to_owned(),
                paths: paths.map(|paths| paths.iter().map(|p| (*p).to_owned()).collect()),
                expires_at,
            },
        )
        .expect("mint token")
    }
}

fn unix_now() -> i64 {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after 1970");
    i64::try_from(elapsed.as_secs()).expect("seconds fit in i64")
}

/// A file removed when dropped, so a panicking test leaves nothing behind.
struct RemovedOnDrop(std::path::PathBuf);

impl Drop for RemovedOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl TestServer {
    /// A server in JWT mode with a fresh signing key, and the issuer whose tokens it accepts.
    pub async fn spawn_jwt() -> (Self, JwtIssuer) {
        let keys = generate_keypair();
        let public_key = RemovedOnDrop(
            std::env::temp_dir().join(format!("mindmount-test-{}.pem", Uuid::new_v4())),
        );
        std::fs::write(&public_key.0, &keys.public_pem).expect("write public key");
        let server = Self::spawn_with(|config| {
            config.auth = AuthConfig {
                mode: AuthMode::Jwt,
                issuers: vec![IssuerConfig {
                    issuer: JWT_ISSUER.to_owned(),
                    audience: JWT_AUDIENCE.to_owned(),
                    jwks_url: None,
                    public_key_file: Some(public_key.0.clone()),
                    hs256_secret_env: None,
                }],
                allow_hs256: false,
            };
        })
        .await;
        (
            server,
            JwtIssuer {
                private_pem: keys.private_pem,
            },
        )
    }
}
```

- [ ] **Step 3: Fix the imports**

Replace lines 13-19 of `crates/mindmount-testkit/src/lib.rs`:

```rust
use mindmount_proto::wire::TENANT_HEADER;
use mindmount_proto::wire::routes::{ACL, ANCHORS, LINKS};
use mindmount_server::app::{AppState, build_state, serve_on};
use mindmount_server::config::{
    AuthConfig, AuthMode, BlobBackend, BlobConfig, Config, DatabaseLimits, JobsConfig, Limits,
};
use reqwest::StatusCode;
```

with:

```rust
use mindmount_server::app::{AppState, build_state, serve_on};
use mindmount_server::auth::dev::{TokenRequest, generate_keypair, mint_token};
use mindmount_server::config::{
    AuthConfig, AuthMode, BlobBackend, BlobConfig, Config, DatabaseLimits, IssuerConfig,
    JobsConfig, Limits,
};
```

In `crates/mindmount-testkit/Cargo.toml` delete the line `serde_json = "1.0.154"`.

- [ ] **Step 4: Update the mount caller**

`crates/mindmount-mount/tests/it/namespace.rs:196`: `h.server.anchor("/anchor").await;` becomes
`h.server.anchor("/anchor", None).await;`.

- [ ] **Step 5: Run**

The server's `tests/common` still has its own `JwtIssuer`; Task S2 switches it. Run:

```bash
cargo test -p mindmount-mount --test it namespace::
cargo test -p mindmount-server --test it -- acl:: links:: tree::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: all pass (the server tests use `set_acl`, `restrict` and `link` through `TestApp`'s deref).
If `cargo test` rejects several filters, run them one after the other.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-testkit/src/lib.rs crates/mindmount-testkit/Cargo.toml crates/mindmount-mount/tests/it/namespace.rs Cargo.lock
git commit -m "test(testkit): admin helpers through the client, anchor snapshots option, JWT issuer

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 2 (S2): one layout for `tests/common/mod.rs`, one owner pool per test app, JWT from the testkit

**Files:**
- Rewrite: `crates/mindmount-server/tests/common/mod.rs` (whole file)
- Modify: `crates/mindmount-server/tests/it/concealment.rs:285-292` (builds a `TestApp` by hand)
- Modify: `crates/mindmount-server/tests/openapi.rs:3`, `tests/query_plans.rs:7`, `tests/bench.rs:5` (`mod common;`)

**Covers:** R-tests-13 (imports at the top, one `impl TestApp`, no blanket `dead_code`), R-tests-12
(owner SQL reuses one pool per test app), R-tests-06 (server part: `spawn_jwt` uses the testkit).

**Interfaces:**
- Consumes: `mindmount_testkit::{JwtIssuer, TestServer, ADMIN_SCOPES, READ_WRITE_SCOPES, env, p}` (Task S1).
- Produces: `TestApp::from_server(server: TestServer) -> TestApp`; private `TestApp::owner_pool(&self) -> &PgPool`; `common::{JwtIssuer, ADMIN_SCOPES, READ_WRITE_SCOPES}` re-exported. Every existing helper keeps its name and signature.

Why one pool per `TestApp` and not one per process: each `#[tokio::test]` has its own runtime, and
a sqlx connection dies with the runtime that opened it, so a process-wide pool would hand later tests
dead connections. One connection is enough: owner SQL runs one statement or one transaction at a
time, and many test apps share one Postgres (`max_connections` 100).

- [ ] **Step 1: Write the new file**

Replace the whole content of `crates/mindmount-server/tests/common/mod.rs` with the code below. Every
function body not shown as changed is copied unchanged from the current file (lines given).

```rust
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Deref;

use mindmount_proto::path::FsPath;
use mindmount_proto::wire::{GROUPS_HEADER, PRINCIPAL_HEADER, SCOPE_HEADER, TENANT_HEADER};
use mindmount_server::config::Config;
use reqwest::Method;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tokio::sync::OnceCell;
use uuid::Uuid;

pub use mindmount_testkit::{
    ADMIN_SCOPES, JwtIssuer, READ_WRITE_SCOPES, TestServer, env, p,
};

/// Owner SQL runs one statement or one transaction at a time.
const OWNER_POOL_MAX_CONNECTIONS: u32 = 1;

pub async fn app_pool() -> PgPool {
    PgPool::connect(&env().app_db_url).await.expect("app pool")
}

/// A `TestServer` plus a plain HTTP client; the server's fields and helpers are reachable
/// through `Deref`.
pub struct TestApp {
    pub server: TestServer,
    pub client: reqwest::Client,
    /// Connected on first use as the table owner, which bypasses row-level security. One per
    /// app, not per process: a connection dies with the test runtime that opened it.
    owner_pool: OnceCell<PgPool>,
}

impl Deref for TestApp {
    type Target = TestServer;

    fn deref(&self) -> &TestServer {
        &self.server
    }
}

impl TestApp {
    pub async fn spawn() -> Self {
        Self::spawn_with(|_| {}).await
    }

    pub async fn spawn_with(customize: impl FnOnce(&mut Config)) -> Self {
        Self::from_server(TestServer::spawn_with(customize).await)
    }

    /// A TestApp in JWT mode with a fresh signing key. The open-mode `root()` and `user()`
    /// actors do not authenticate here: set data up through an admin token or the `db_*`
    /// helpers.
    pub async fn spawn_jwt() -> (Self, JwtIssuer) {
        let (server, issuer) = TestServer::spawn_jwt().await;
        (Self::from_server(server), issuer)
    }

    pub fn from_server(server: TestServer) -> Self {
        Self {
            server,
            client: reqwest::Client::new(),
            owner_pool: OnceCell::new(),
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// Root in this test's tenant (open mode, no identity headers).
    pub fn root(&self) -> Actor<'_> {
        Actor {
            app: self,
            principal: None,
            groups: None,
            scope: None,
        }
    }

    pub fn user(&self, principal: &str) -> Actor<'_> {
        Actor {
            app: self,
            principal: Some(principal.to_owned()),
            groups: None,
            scope: None,
        }
    }

    /// A request authenticated with `token` (JWT mode, see `spawn_jwt`).
    pub fn bearer(&self, token: &str, method: Method, url_path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, self.url(url_path))
            .bearer_auth(token)
    }

    pub async fn tenant_uuid(&self) -> Uuid {
        self.state
            .tenants
            .resolve(&self.state.db, &self.tenant)
            .await
            .unwrap()
    }

    async fn owner_pool(&self) -> &PgPool {
        self.owner_pool
            .get_or_init(|| async {
                PgPoolOptions::new()
                    .max_connections(OWNER_POOL_MAX_CONNECTIONS)
                    .connect(&env().admin_db_url)
                    .await
                    .expect("owner pool")
            })
            .await
    }

    /// Runs `sql` as the table owner, which bypasses row-level security. `$1` is this test's
    /// tenant UUID.
    pub async fn owner_sql(&self, sql: &str) {
        let tenant = self.tenant_uuid().await;
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(tenant)
            .execute(self.owner_pool().await)
            .await
            .unwrap();
    }

    /// Owner SQL without parameters (`ANALYZE`, DDL).
    #[allow(dead_code)] // used by the query_plans and bench binaries
    pub async fn owner_raw(&self, sql: &'static str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(self.owner_pool().await)
            .await
            .unwrap();
    }

    // make_carrier: copy lines 107-199 unchanged, with two edits:
    //   - `let pool = owner_pool().await;` becomes `let pool = self.owner_pool().await;`
    //   - delete the last line `pool.close().await;`

    // db_insert_link: copy lines 203-230 unchanged, with the same two edits
    //   (`.execute(&pool)` becomes `.execute(pool)`).

    // db_insert_anchor: copy lines 232-247 unchanged, with the same two edits.
}

pub struct Actor<'a> {
    app: &'a TestApp,
    principal: Option<String>,
    groups: Option<String>,
    scope: Option<String>,
}

impl Actor<'_> {
    // groups, scope, request, file_url, put_text, get_file, delete_file: copy lines 341-398
    // unchanged.
}

// etag_of, count, assert_carrier_invariant: copy lines 401-440 unchanged.

/// Inserts `count` neighbour tenants in the same hash partition as `$1`, each with a root
/// node. Hash partitions are shared by many tenants, so a tenant under test needs neighbours.
#[allow(dead_code)] // used by the query_plans and bench binaries
pub fn neighbour_roots_sql(count: i64) -> String {
    // copy the body of lines 455-468 unchanged
}

// API_ROUTES_SOURCE, ROUTE_CONSTANTS_SOURCE, RouteBlock, route_blocks, routed_operations:
// copy lines 470-514 unchanged, with `std::collections::BTreeMap` written `BTreeMap` and
// `std::collections::BTreeSet` written `BTreeSet`, and `std::collections::HashMap` in
// `assert_carrier_invariant` written `HashMap`.
```

Delete from the old file: `#![allow(dead_code)]` (line 1), the mid-file `use` block (lines 19-24),
the old `owner_pool()` free function (lines 12-17), the JWT constants, `JwtIssuer` and its `impl`
(lines 250-300), the old `spawn_jwt` (lines 302-332), `ADMIN_SCOPES` (line 442) and the separate
`impl TestApp { fn bearer }` block (lines 444-451, now inside the one `impl TestApp`).
`mindmount_server::auth::dev` and `chrono` are no longer used here.

The comments of the form `// copy lines N-M unchanged` above are instructions for this step, not code
to keep: paste the named code in their place.

- [ ] **Step 2: Mark the common module in the three other binaries**

These binaries use only a few helpers, so the rest is dead code for them. In
`crates/mindmount-server/tests/openapi.rs:3`, `tests/query_plans.rs:7` and `tests/bench.rs:5`
replace `mod common;` with:

```rust
#[allow(dead_code)] // this binary uses a few of the shared helpers
mod common;
```

- [ ] **Step 3: Build `TestApp` through `from_server` in concealment.rs**

`crates/mindmount-server/tests/it/concealment.rs:285-292`:

```rust
    let counted = TestApp {
        server: TestServer {
            base_url,
            tenant: app.tenant.clone(),
            state,
        },
        client: reqwest::Client::new(),
    };
```

becomes:

```rust
    let counted = TestApp::from_server(TestServer {
        base_url,
        tenant: app.tenant.clone(),
        state,
    });
```

- [ ] **Step 4: Run**

```bash
cargo test -p mindmount-server --test it
cargo test -p mindmount-server --test openapi
cargo test -p mindmount-server --test query_plans
cargo build --release -p mindmount-server --tests
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: the `it` run reports the same number of passed tests as before this task (note it from a
run on `ec1aacb` or the previous task). If clippy reports another `dead_code` item in the `it` binary,
it is an item only the other binaries use: give it the same `#[allow(dead_code)] // used by ..`
line, naming the binaries.

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-server/tests/common/mod.rs crates/mindmount-server/tests/it/concealment.rs crates/mindmount-server/tests/openapi.rs crates/mindmount-server/tests/query_plans.rs crates/mindmount-server/tests/bench.rs
git commit -m "test(server): one layout for the common helpers, one owner pool per test app

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---
### Task 3 (S3): scope strings come from the shared constants

**Files:** `crates/mindmount-server/tests/it/{acl,anchors,links,batch,edit,folders,moves,concealment,scopes,access}.rs`

**Covers:** ST-D04.

**Interfaces:**
- Consumes: `common::{ADMIN_SCOPES, READ_WRITE_SCOPES}` (Task S2 re-exports them from the testkit).
- Produces: nothing new. Removes the local constants `ADMIN_SCOPE`, `WRITER_SCOPE`, `READ_WRITE` (concealment, scopes) and `RW`.

- [ ] **Step 1: Replace the local constants**

```bash
cd crates/mindmount-server/tests/it
perl -pi -e 's/\bADMIN_SCOPE\b/ADMIN_SCOPES/g' acl.rs anchors.rs links.rs
perl -pi -e 's/\bWRITER_SCOPE\b/READ_WRITE_SCOPES/g' batch.rs edit.rs folders.rs moves.rs
perl -pi -e 's/\bREAD_WRITE\b/READ_WRITE_SCOPES/g' concealment.rs scopes.rs
perl -pi -e 's/\bRW\b/READ_WRITE_SCOPES/g' access.rs
cd -
```

This also rewrote each `const` line; delete those lines now:

| File | Line to delete (after the rewrite) |
|---|---|
| acl.rs:10 | `const ADMIN_SCOPES: &str = "fs:read fs:write fs:admin";` |
| anchors.rs:9 | `const ADMIN_SCOPES: &str = "fs:read fs:write fs:admin";` |
| links.rs:10 | `const ADMIN_SCOPES: &str = "fs:read fs:write fs:admin";` |
| batch.rs:13 | `const READ_WRITE_SCOPES: &str = "fs:read fs:write";` |
| edit.rs:9 | `const READ_WRITE_SCOPES: &str = "fs:read fs:write";` |
| folders.rs:10 | `const READ_WRITE_SCOPES: &str = "fs:read fs:write";` |
| moves.rs:7 | `const READ_WRITE_SCOPES: &str = "fs:read fs:write";` |
| concealment.rs:18 | `const READ_WRITE_SCOPES: &str = "fs:read fs:write";` |
| scopes.rs:19 | `const READ_WRITE_SCOPES: &str = "fs:read fs:write";` |
| access.rs:39 | `const READ_WRITE_SCOPES: &str = "fs:read fs:write";` |

- [ ] **Step 2: Import the shared constants**

| File | `use` line before | after |
|---|---|---|
| acl.rs:7 | `use common::{Actor, JwtIssuer, TestApp, assert_carrier_invariant, count};` | `use common::{ADMIN_SCOPES, Actor, JwtIssuer, TestApp, assert_carrier_invariant, count};` |
| anchors.rs:6 | `use common::{JwtIssuer, TestApp, assert_carrier_invariant, count};` | `use common::{ADMIN_SCOPES, JwtIssuer, TestApp, assert_carrier_invariant, count};` |
| links.rs:7 | `use common::{Actor, JwtIssuer, TestApp, count};` | `use common::{ADMIN_SCOPES, Actor, JwtIssuer, TestApp, count};` |
| batch.rs:10 | `use common::{Actor, JwtIssuer, TestApp, count};` | `use common::{Actor, JwtIssuer, READ_WRITE_SCOPES, TestApp, count};` |
| edit.rs:6 | `use common::{Actor, JwtIssuer, TestApp, count};` | `use common::{Actor, JwtIssuer, READ_WRITE_SCOPES, TestApp, count};` |
| folders.rs:7 | `use common::{Actor, JwtIssuer, TestApp, assert_carrier_invariant, count, p};` | `use common::{Actor, JwtIssuer, READ_WRITE_SCOPES, TestApp, assert_carrier_invariant, count, p};` |
| moves.rs:4 | `use common::{Actor, JwtIssuer, TestApp, assert_carrier_invariant, count, etag_of, p};` | `use common::{Actor, JwtIssuer, READ_WRITE_SCOPES, TestApp, assert_carrier_invariant, count, etag_of, p};` |
| concealment.rs:15 | `use common::{Actor, JwtIssuer, TestApp, TestServer};` | `use common::{Actor, JwtIssuer, READ_WRITE_SCOPES, TestApp, TestServer};` |
| scopes.rs:11 | `use common::{Actor, TestApp, routed_operations};` | `use common::{Actor, READ_WRITE_SCOPES, TestApp, routed_operations};` |
| access.rs:8 | `use common::TestApp;` | `use common::{READ_WRITE_SCOPES, TestApp};` |

Then check that no copy is left:

```bash
grep -rn '"fs:read fs:write' crates/mindmount-server/tests/it/
```

Expected: only `files_write.rs:440` (deleted by Task S22) and the doc comment `client_routes.rs:20`.

- [ ] **Step 3: Run**

```bash
cargo test -p mindmount-server --test it -- acl:: anchors:: links:: batch:: edit:: folders:: moves:: concealment:: scopes:: access::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: same pass count as before. (Run `cargo fmt --all` first if the longer import lines need
wrapping.)

- [ ] **Step 4: Commit**

```bash
git add crates/mindmount-server/tests/it/acl.rs crates/mindmount-server/tests/it/anchors.rs crates/mindmount-server/tests/it/links.rs crates/mindmount-server/tests/it/batch.rs crates/mindmount-server/tests/it/edit.rs crates/mindmount-server/tests/it/folders.rs crates/mindmount-server/tests/it/moves.rs crates/mindmount-server/tests/it/concealment.rs crates/mindmount-server/tests/it/scopes.rs crates/mindmount-server/tests/it/access.rs
git commit -m "test(server): scope strings come from the shared constants

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4 (S4): rename `make_carrier` to `db_make_carrier`

**Files:** `crates/mindmount-server/tests/common/mod.rs`, every `crates/mindmount-server/tests/it/*.rs` that calls it, `crates/mindmount-server/tests/openapi.rs:222`

**Covers:** ST-D06 (narrowed: rename only, calls do not switch to the API).

**Interfaces:**
- Produces: `TestApp::db_make_carrier(&self, path: &str, entries: &[(&str, &str, bool, bool)])` (was `make_carrier`). Later tasks use the new name.

- [ ] **Step 1: Rename**

```bash
perl -pi -e 's/\bmake_carrier\b/db_make_carrier/g' crates/mindmount-server/tests/common/mod.rs crates/mindmount-server/tests/*.rs crates/mindmount-server/tests/it/*.rs
cargo fmt --all
grep -rn '\bmake_carrier\b' crates/mindmount-server/tests
```

Expected: the grep prints nothing. (`make_carrier_locked` in `src/store/acl.rs` is not touched: the
glob covers only `tests/`.)

In `tests/common/mod.rs` the doc comment of the method stays as is; it already says the rows are
written directly.

- [ ] **Step 2: Run**

```bash
cargo test -p mindmount-server --test it
cargo test -p mindmount-server --test openapi
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: same pass count as before.

- [ ] **Step 3: Commit**

```bash
git add crates/mindmount-server/tests
git commit -m "test(server): name the DB-bypass carrier fixture db_make_carrier

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

(`git add crates/mindmount-server/tests` is safe here only if `git status` shows no other change
under that folder; otherwise list the files the grep before Step 1 found.)

---

### Task 5 (S5): shared DB fixtures for files, anchors and links

**Files:**
- Modify: `crates/mindmount-server/tests/common/mod.rs` (`db_insert_anchor`, new `db_insert_file`)
- Modify: `crates/mindmount-server/tests/it/access.rs:41-59,179-180,197-199`
- Modify: `crates/mindmount-server/tests/it/resolver.rs:11-35` and the calls listed below
- Modify: `crates/mindmount-server/tests/it/concealment.rs:77-91,97,111-112,223-224`
- Modify: `crates/mindmount-server/tests/it/browse.rs:262-271,345-349`
- Modify: `crates/mindmount-server/tests/it/files_write.rs:366-376,393-411,418,436`
- Modify: `crates/mindmount-server/tests/it/files_read.rs:173-178,186-193`

**Covers:** ST-D01.

**Interfaces:**
- Consumes: `TestApp::owner_pool` (Task S2).
- Produces: `TestApp::db_insert_file(&self, path: &str)`; `TestApp::db_insert_anchor` now does
  nothing when a node exists at `path`. `db_insert_link` is unchanged.

The evidence asked for a carrier option on `db_insert_link`. Every explicit-carrier copy names the
nearest existing ancestor of the link (access.rs `/private` and `/`, files_read.rs `/hid` and `/pub`,
files_write.rs `/me` or the root, resolver.rs the root with no node in between), which is exactly
what `db_insert_link` already picks. So no option is added (YAGNI); each copy becomes a plain
`db_insert_link`.

- [ ] **Step 1: Add `db_insert_file`, make `db_insert_anchor` idempotent**

In `tests/common/mod.rs`, replace `db_insert_anchor` with the two methods below (inside `impl TestApp`):

```rust
    /// A dir anchor that inherits the root's carrier, so that links can target it. Does
    /// nothing when a node already exists at `path`.
    pub async fn db_insert_anchor(&self, path: &str) {
        let tenant = self.tenant_uuid().await;
        sqlx::query(
            "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, created_by, modified_by)
             SELECT $1, $2, 'dir', acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'
             ON CONFLICT DO NOTHING",
        )
        .bind(tenant)
        .bind(path)
        .execute(self.owner_pool().await)
        .await
        .unwrap();
    }

    /// A one-byte file (`x`) that inherits the root's carrier, written directly: no audit row,
    /// no version history.
    pub async fn db_insert_file(&self, path: &str) {
        let tenant = self.tenant_uuid().await;
        sqlx::query(
            "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content, content_sha256, size_bytes, created_by, modified_by)
             SELECT $1, $2, 'file', acl_node_id, 'x', '\\x00', 1, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
        )
        .bind(tenant)
        .bind(path)
        .execute(self.owner_pool().await)
        .await
        .unwrap();
    }
```

- [ ] **Step 2: access.rs**

Delete `add_shared_dir` and `add_link_to_shared` (lines 41-59). Replace the calls:

| Line | Before | After |
|---|---|---|
| 179 | `add_shared_dir(&app).await;` | `app.db_insert_anchor("/shared").await;` |
| 180 | `add_link_to_shared(&app, "/private/alias", "/private").await;` | `app.db_insert_link("/private/alias", "/shared", true).await;` |
| 197 | `add_shared_dir(&app).await;` | `app.db_insert_anchor("/shared").await;` |
| 198 | `add_link_to_shared(&app, "/private/alias", "/private").await;` | `app.db_insert_link("/private/alias", "/shared", true).await;` |
| 199 | `add_link_to_shared(&app, "/open-alias", "/").await;` | `app.db_insert_link("/open-alias", "/shared", true).await;` |

- [ ] **Step 3: resolver.rs and concealment.rs**

Delete `add_dir`, `add_file`, `add_link` in resolver.rs (lines 11-35) and `add_file`, `add_dir` in
concealment.rs (lines 77-91). Then:

```bash
cd crates/mindmount-server/tests/it
perl -pi -e 's/\badd_dir\(&app, /app.db_insert_anchor(/g; s/\badd_file\(&app, /app.db_insert_file(/g; s/\badd_link\(&app, ("[^"]+"), ("[^"]+")\)/app.db_insert_link($1, $2, true)/g' resolver.rs concealment.rs
grep -n 'add_dir\|add_file\|add_link' resolver.rs concealment.rs
cd -
```

Expected: the grep prints nothing. The rewritten calls are resolver.rs 66, 87-89, 115-117, 141-142,
158, 182, 208-210, 243-244 and concealment.rs 97, 111-112, 223-224.

- [ ] **Step 4: browse.rs**

Replace `link_folder` (lines 262-271) with:

```rust
async fn link_folder(app: &TestApp, link: &str, target: &str) {
    app.db_insert_anchor(target).await;
    app.db_insert_link(link, target, true).await;
}
```

Replace lines 345-349:

```rust
    app.owner_sql(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content, content_sha256, size_bytes, created_by, modified_by)
         SELECT $1, '/shared/d/f.md', 'file', acl_node_id, 'x', '\\x00', 1, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .await;
```

with `app.db_insert_file("/shared/d/f.md").await;`.

- [ ] **Step 5: files_write.rs**

Lines 366-376 (in `writes_through_a_folder_link_land_at_the_target`), the two `app.owner_sql(..)`
statements, become:

```rust
    app.db_insert_anchor("/projects/p-1").await;
    app.db_insert_link("/me/p-1", "/projects/p-1", true).await;
```

Replace `link_to_shared_file` (lines 391-411, with its doc comment) with:

```rust
/// `/shared` holds the file `f.md`; `/me/l` links to `/shared` and inherits the carrier of its
/// nearest node: `/me` when the test made it a carrier, else the root.
async fn link_to_shared_file(app: &TestApp) {
    app.db_insert_anchor("/shared").await;
    app.db_insert_file("/shared/f.md").await;
    app.db_insert_link("/me/l", "/shared", true).await;
}
```

Calls: line 418 `link_to_shared_file(&app, Some("/me")).await;` and line 436
`link_to_shared_file(&app, None).await;` both become `link_to_shared_file(&app).await;`.

- [ ] **Step 6: files_read.rs**

Lines 173-178 (in `reads_through_a_file_link`) become
`app.db_insert_link("/alias.md", "/real.md", false).await;`.

Replace `link_to_shared` (lines 185-193, with its doc comment) with:

```rust
/// A folder link `<carrier_path>/l` to `/shared`, inheriting the carrier at `carrier_path`.
async fn link_to_shared(app: &TestApp, carrier_path: &str) {
    app.db_insert_link(&format!("{carrier_path}/l"), "/shared", true)
        .await;
}
```

- [ ] **Step 7: Check that no inline node insert is left**

```bash
grep -n "INSERT INTO nodes" crates/mindmount-server/tests/it/{access,resolver,concealment,browse,files_write,files_read}.rs
```

Expected: exactly two lines, both in `files_write.rs`: the racer's keyed insert in
`a_concurrent_external_key_claim_is_a_conflict` (an `external_key` row, not a
plain fixture) and the `pg_stat_activity` probe text in `wait_for_blocked_node_insert` (Task S8
removes it).

- [ ] **Step 8: Run**

```bash
cargo test -p mindmount-server --test it -- access:: resolver:: concealment:: browse:: files_write:: files_read::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: same pass count as before.

- [ ] **Step 9: Commit**

```bash
git add crates/mindmount-server/tests/common/mod.rs crates/mindmount-server/tests/it/access.rs crates/mindmount-server/tests/it/resolver.rs crates/mindmount-server/tests/it/concealment.rs crates/mindmount-server/tests/it/browse.rs crates/mindmount-server/tests/it/files_write.rs crates/mindmount-server/tests/it/files_read.rs
git commit -m "test(server): shared db_insert fixtures with bound paths

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---
### Task 6 (S6): a typed JWT actor, shared request builders and `seed_text` on `Actor`

**Files:**
- Modify: `crates/mindmount-server/tests/common/mod.rs` (`Actor`, `TestApp::{root, user, bearer}`, new `TestApp::with_token`)
- Modify (collapse local copies): `tests/it/acl.rs:392-418,426-427,442,464`; `anchors.rs:215-228,237-246,252,273,277`;
  `links.rs:38-45,228-243,250-259,278,285,297,301,314,320,325,348,353,357,360,367-375`;
  `concealment.rs:39-59,100-101,116-117`; `moves.rs:18-25,404-414,451,461,480-485`;
  `folders.rs:8,21-30,273,282`; `isolation.rs:761-767,779`; `browse.rs:380-394,403,408`;
  `search.rs:303-314,353-356,679-682`; `history.rs:33-48,347-356,367-371`;
  `concurrency.rs:150-164`; `edit.rs:26-33,311-321`; `batch.rs:49-59,1383-1390,1396-1397`;
  `tree.rs:224-246`

**Covers:** R-tests-06 (an `Actor` that carries a bearer token; the `put_with_token`,
`status_with_token`, `jwt_put`, `jwt_app` helpers and the inline `"setup"` admin tokens collapse),
ST-D03 (narrowed: shared `stat`, `move_path`, `edit` builders on `Actor`; `idempotency.rs`'s keyed
builders and the `concealment.rs` `Route` arms stay), R-tests-01 (the helper `seed_text`).

**Interfaces:**
- Consumes: `JwtIssuer::admin_token` (Task S1).
- Produces:
  - `TestApp::with_token(&self, token: &str) -> Actor<'_>` (JWT mode; sends only `Authorization: Bearer`)
  - `Actor::seed_text(&self, fs_path: &str, body: &str) -> EntryMeta` (panics with the server's answer unless 2xx)
  - `Actor::stat(&self, fs_path: &str) -> reqwest::Response`
  - `Actor::move_path(&self, request: &MoveRequest) -> reqwest::Response`
  - `Actor::edit(&self, request: &EditRequest) -> reqwest::Response`
  - module helpers taking an actor: `acl.rs::acl_request(actor, method, path)`, `anchors.rs::anchor_request(actor, method, path)`, `links.rs::link_request(actor, method, path, target)`, each returning `reqwest::Response`.
  - `TestApp::bearer(token, method, url)` stays (78 call sites); it now delegates to `with_token`.

- [ ] **Step 1: Give `Actor` a bearer token and the builders**

In `tests/common/mod.rs`:

Add to the imports:

```rust
use mindmount_proto::api::{EditRequest, MoveRequest};
use mindmount_proto::types::EntryMeta;
```

Replace the `Actor` struct with:

```rust
pub struct Actor<'a> {
    app: &'a TestApp,
    principal: Option<String>,
    groups: Option<String>,
    scope: Option<String>,
    /// A JWT (JWT mode, see `TestApp::spawn_jwt`). It is the whole identity, so no open-mode
    /// header is sent with it.
    bearer: Option<String>,
}
```

In `TestApp::root` and `TestApp::user` add the field `bearer: None,`. Replace `TestApp::bearer` and
add `with_token` next to it:

```rust
    /// The caller `token` names (JWT mode, see `spawn_jwt`).
    pub fn with_token(&self, token: &str) -> Actor<'_> {
        Actor {
            app: self,
            principal: None,
            groups: None,
            scope: None,
            bearer: Some(token.to_owned()),
        }
    }

    /// A request authenticated with `token` (JWT mode, see `spawn_jwt`).
    pub fn bearer(&self, token: &str, method: Method, url_path: &str) -> reqwest::RequestBuilder {
        self.with_token(token).request(method, url_path)
    }
```

Replace `Actor::request` with:

```rust
    pub fn request(&self, method: Method, url_path: &str) -> reqwest::RequestBuilder {
        let builder = self.app.client.request(method, self.app.url(url_path));
        if let Some(token) = &self.bearer {
            return builder.bearer_auth(token);
        }
        let mut builder = builder.header(TENANT_HEADER, &self.app.tenant);
        if let Some(principal) = &self.principal {
            builder = builder.header(PRINCIPAL_HEADER, principal);
        }
        if let Some(groups) = &self.groups {
            builder = builder.header(GROUPS_HEADER, groups);
        }
        if let Some(scope) = &self.scope {
            builder = builder.header(SCOPE_HEADER, scope);
        }
        builder
    }
```

Add to `impl Actor<'_>` after `delete_file`:

```rust
    /// Writes `body` for a test's arrange step: a refused write fails the test here, with the
    /// server's answer, not later with a confusing status.
    pub async fn seed_text(&self, fs_path: &str, body: &str) -> EntryMeta {
        let response = self.put_text(fs_path, body).await;
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(status.is_success(), "seeding {fs_path}: {status} {text}");
        serde_json::from_str(&text)
            .unwrap_or_else(|error| panic!("seeding {fs_path}: {error}: {text}"))
    }

    pub async fn stat(&self, fs_path: &str) -> reqwest::Response {
        self.request(Method::GET, "/v1/stat")
            .query(&[("path", fs_path)])
            .send()
            .await
            .unwrap()
    }

    pub async fn move_path(&self, request: &MoveRequest) -> reqwest::Response {
        self.request(Method::POST, "/v1/move")
            .json(request)
            .send()
            .await
            .unwrap()
    }

    pub async fn edit(&self, request: &EditRequest) -> reqwest::Response {
        self.request(Method::POST, "/v1/edit")
            .json(request)
            .send()
            .await
            .unwrap()
    }
```

- [ ] **Step 2: acl.rs**

Replace `status_with_token` and `put_with_token` (lines 392-418) with:

```rust
/// `method` on `/v1/acl` for `path` as `actor`; a PUT grants bob read and write.
async fn acl_request(actor: &Actor<'_>, method: Method, path: &str) -> reqwest::Response {
    if method == Method::PUT {
        return set_acl_as(actor, path, vec![user("bob", true)]).await;
    }
    acl_query(actor, method, path).await
}
```

Lines 426-427 become:

```rust
    app.with_token(&unrestricted).seed_text("/a/in.md", "x").await;
    app.with_token(&unrestricted).seed_text("/secret/f.md", "x").await;
```

Line 442 `status_with_token(&app, &scoped, method.clone(), path).await,` becomes
`acl_request(&app.with_token(&scoped), method.clone(), path).await.status(),` and line 464
`status_with_token(&app, &scoped, method.clone(), "/a/in.md").await,` becomes
`acl_request(&app.with_token(&scoped), method.clone(), "/a/in.md").await.status(),`.

- [ ] **Step 3: anchors.rs**

Replace `anchor_status_with_token` (lines 215-228) with:

```rust
/// `method` on `/v1/anchors` for `path` as `actor`; a PUT turns snapshots off.
async fn anchor_request(actor: &Actor<'_>, method: Method, path: &str) -> reqwest::Response {
    let builder = actor.request(method.clone(), "/v1/anchors");
    let builder = if method == Method::PUT {
        builder.json(&anchor_body(path, Some(false)))
    } else {
        builder.query(&[("path", path)])
    };
    builder.send().await.unwrap()
}
```

Lines 237-246 (`let written = app.client.put(app.url("/v1/files/secret/f.md")) .. assert!(written.status().is_success());`) become:

```rust
    app.with_token(&unrestricted)
        .seed_text("/secret/f.md", "x")
        .await;
```

Calls: line 252 `anchor_status_with_token(&app, &scoped, method.clone(), path).await,` becomes
`anchor_request(&app.with_token(&scoped), method.clone(), path).await.status(),`; line 273
`anchor_status_with_token(&app, &scoped, Method::PUT, "/a/inside").await,` becomes
`anchor_request(&app.with_token(&scoped), Method::PUT, "/a/inside").await.status(),`; line 277
the same with `Method::DELETE`. Add `Actor` to the `use common::{..}` line.

- [ ] **Step 4: links.rs**

Delete the local `stat` (lines 38-45) and rewrite its calls to `Actor::stat`:

| Line | Before | After |
|---|---|---|
| 314 | `stat(&root, "/team-root/p-1")` | `root.stat("/team-root/p-1")` |
| 320 | `stat(&root, "/alias.md")` | `root.stat("/alias.md")` |
| 325 | `stat(&root, "/team-root/p-1/t.md")` | `root.stat("/team-root/p-1/t.md")` |
| 348 | `stat(&alice, "/hidden/l")` | `alice.stat("/hidden/l")` |
| 353 | `stat(&alice, "/to-vault")` | `alice.stat("/to-vault")` |
| 357 | `stat(&alice, "/visible")` | `alice.stat("/visible")` |
| 360 | `stat(&app.user("bob"), "/to-vault")` | `app.user("bob").stat("/to-vault")` |
| 456, 462, 471, 472 | `stat(&alice, P)` | `alice.stat(P)` |

Replace `status_with_token` (lines 228-243) with:

```rust
/// `method` on `/v1/links` as `actor`: a POST links `path` to `target`, a DELETE removes the
/// link at `path`.
async fn link_request(
    actor: &Actor<'_>,
    method: Method,
    path: &str,
    target: &str,
) -> reqwest::Response {
    let builder = actor.request(method.clone(), "/v1/links");
    let builder = if method == Method::POST {
        builder.json(&link_body(path, target, false))
    } else {
        builder.query(&[("path", path)])
    };
    builder.send().await.unwrap()
}
```

Calls 278, 285, 297, 301: `status_with_token(&app, &scoped, M, P, T).await` becomes
`link_request(&app.with_token(&scoped), M, P, T).await.status()`.

Lines 250-259 (the loop of `app.client.put(..).bearer_auth(&unrestricted)` with
`assert!(written.status().is_success(), "{file}")`) become:

```rust
    for file in ["/secret/f.md", "/a/t.md", "/b"] {
        app.with_token(&unrestricted).seed_text(file, "x").await;
    }
```

Lines 367-375 (the same loop over `["/secret/f.md", "/a/t.md"]`, whose response is discarded)
become:

```rust
    for file in ["/secret/f.md", "/a/t.md"] {
        app.with_token(&unrestricted).seed_text(file, "x").await;
    }
```

- [ ] **Step 5: concealment.rs**

Delete `request` and `status_with_token` (lines 39-59). In
`a_file_outside_the_token_paths_answers_like_nothing_there` and
`a_file_behind_a_readable_link_outside_the_token_paths_answers_like_nothing_there`, insert
`let actor = app.with_token(&token);` before the `for route in ALL_ROUTES` loop and replace each
`status_with_token(&app, &token, route, P).await` (lines 100, 101, 116, 117) with
`status_as(&actor, route, P).await.status()`. This binding, before the loop, is the only one: the
appendix's block C1 (Task S17) reuses it and does not bind `actor` again.

- [ ] **Step 6: moves.rs**

`move_as` (lines 18-25) body becomes `actor.move_path(&move_body(from, to, overwrite)).await`.
In `conditional_move`, lines 480-485 (`actor.request(Method::POST, "/v1/move").json(&body).send().await.unwrap()`)
become `actor.move_path(&body).await`. Delete `move_with_token` (lines 404-414); its calls:
line 451 `move_with_token(&app, &scoped, from, to).await,` becomes
`move_as(&app.with_token(&scoped), from, to, false).await.status(),` and line 461
`move_with_token(&app, &scoped, "/a/f.md", "/a/moved.md").await,` becomes
`move_as(&app.with_token(&scoped), "/a/f.md", "/a/moved.md", false).await.status(),`.
If `Method` is then unused in moves.rs, remove `use reqwest::Method;` (clippy names it).

- [ ] **Step 7: folders.rs, isolation.rs, browse.rs**

folders.rs: delete `delete_folder_with_token` (lines 21-30). Line 273
`delete_folder_with_token(&app, &scoped, path).await,` becomes
`delete_folder(app.with_token(&scoped), path).await.status(),`; line 282
`assert_eq!(delete_folder_with_token(&app, &scoped, "/a/in").await, 200);` becomes
`assert_eq!(delete_folder(app.with_token(&scoped), "/a/in").await.status(), 200);`.
Line 8 `use reqwest::{Method, StatusCode};` becomes `use reqwest::Method;`.

isolation.rs: delete `jwt_put` (lines 761-767). Line 779
`assert_eq!(jwt_put(&app, &a, "/x.md", "a").await, 201);` becomes
`assert_eq!(app.with_token(&a).put_text("/x.md", "a").await.status(), 201);`.

browse.rs: delete `browse_with_token` (lines 380-394). Line 403 becomes
`let hidden = browse(&app.with_token(&narrow), route, "/hid/l").await;` and line 408
`let visible = browse(&app.with_token(&wide), route, "/pub/l").await;`.

- [ ] **Step 8: search.rs, history.rs, tree.rs, batch.rs (admin setup tokens)**

search.rs: delete `put_with_token` (lines 303-314). In both tests (lines 353-356 and 679-682):

```rust
    let admin = issuer.token(&app.tenant, "setup", ADMIN_SCOPES, None);
    for file in ["/me/f.md", "/me/z/h.md", "/a/g.md"] {
        put_with_token(&app, &admin, file, "x").await;
    }
```

becomes (with `"needle"` instead of `"x"` in the second test):

```rust
    let admin = issuer.admin_token(&app.tenant);
    for file in ["/me/f.md", "/me/z/h.md", "/a/g.md"] {
        app.with_token(&admin).seed_text(file, "x").await;
    }
```

history.rs: in `jwt_app` (line 369) `let admin = jwt.token(&app.tenant, "setup", ADMIN_SCOPES, None);`
becomes `let admin = jwt.admin_token(&app.tenant);`. `put_as` (lines 347-356) body becomes
`app.with_token(token).seed_text(path, "x").await;`. `move_as_root` (lines 33-48) becomes:

```rust
async fn move_as_root(app: &TestApp, from: &str, to: &str) {
    let body = MoveRequest {
        from: p(from),
        to: p(to),
        overwrite: false,
        target_if_match: None,
    };
    assert_eq!(app.root().move_path(&body).await.status(), 200);
}
```

tree.rs, `links_to_targets_outside_the_token_paths_are_not_listed` (lines 224-246) setup becomes:

```rust
    let (app, jwt) = TestApp::spawn_jwt().await;
    let admin = app.with_token(&jwt.admin_token(&app.tenant));
    for f in ["/private/plan.md", "/work/notes.md"] {
        admin.seed_text(f, "x").await;
    }
    let body = CreateLinkRequest {
        path: p("/work/private"),
        target: p("/private"),
        traverse: true,
    };
    let created = admin
        .request(Method::POST, "/v1/links")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
```

(the rest of the test is unchanged; `Actor` may become unused in tree.rs's `use common::{..}` only
if no other test uses it: it is used by `tree_status`, so it stays).

batch.rs, `a_subtree_read_leaves_out_links_whose_target_is_outside_the_token_paths`, lines 1383-1397:

```rust
    let admin = issuer.token(&app.tenant, "admin", common::ADMIN_SCOPES, None);
    for path in ["/kb/own.md", "/other/far.md"] {
        app.bearer(&admin, Method::PUT, &Actor::file_url(path))
            .body("x")
            .send()
            .await
            .unwrap();
    }
```

becomes:

```rust
    let admin = app.with_token(&issuer.admin_token(&app.tenant));
    for path in ["/kb/own.md", "/other/far.md"] {
        admin.seed_text(path, "x").await;
    }
```

and line 1396-1397 `let created = app\n        .bearer(&admin, Method::POST, "/v1/links")` becomes
`let created = admin\n        .request(Method::POST, "/v1/links")`.

- [ ] **Step 9: concurrency.rs, edit.rs, batch.rs (builders)**

concurrency.rs `move_as_root` (lines 150-164), keep the `u16` return:

```rust
async fn move_as_root(app: &TestApp, from: &str, to: &str) -> u16 {
    let body = MoveRequest {
        from: p(from),
        to: p(to),
        overwrite: false,
        target_if_match: None,
    };
    app.root().move_path(&body).await.status().as_u16()
}
```

edit.rs: `send` (lines 26-33) body becomes `actor.edit(body).await`. edit.rs `stat` (lines 311-321)
and batch.rs `stat` (lines 49-59) both become:

```rust
async fn stat(app: &TestApp, path: &str) -> EntryMeta {
    app.root().stat(path).await.json().await.unwrap()
}
```

- [ ] **Step 10: Run**

```bash
cargo test -p mindmount-server --test it
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: same pass count as before this task. Clippy may name now-unused imports (`Method` in
moves.rs or search.rs, `ADMIN_SCOPES` in search.rs if both setup tokens were its only uses — it
is not: `narrow` uses it); remove exactly the items it names.

- [ ] **Step 11: Commit**

```bash
git add crates/mindmount-server/tests/common/mod.rs crates/mindmount-server/tests/it/acl.rs crates/mindmount-server/tests/it/anchors.rs crates/mindmount-server/tests/it/links.rs crates/mindmount-server/tests/it/concealment.rs crates/mindmount-server/tests/it/moves.rs crates/mindmount-server/tests/it/folders.rs crates/mindmount-server/tests/it/isolation.rs crates/mindmount-server/tests/it/browse.rs crates/mindmount-server/tests/it/search.rs crates/mindmount-server/tests/it/history.rs crates/mindmount-server/tests/it/tree.rs crates/mindmount-server/tests/it/batch.rs crates/mindmount-server/tests/it/concurrency.rs crates/mindmount-server/tests/it/edit.rs
git commit -m "test(server): a JWT actor and shared request builders replace per-module copies

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 7 (S7): "enable snapshots" uses the testkit anchor

**Files:** `crates/mindmount-server/tests/it/{jobs,history,edit,concurrency,batch,folders}.rs`

**Covers:** ST-D02 (call sites).

**Interfaces:**
- Consumes: `TestServer::anchor(&self, path, snapshots: Option<bool>)` (Task S1, reached through `TestApp`'s deref); `TestApp::with_token` (Task S6).

- [ ] **Step 1: Replace the copies**

| File | Lines | Before | After |
|---|---|---|---|
| jobs.rs | 57-70 | `async fn enable_snapshots(..) {..}` | delete |
| jobs.rs | 170, 200, 230 | `enable_snapshots(&app, "/kept").await;` | `app.anchor("/kept", Some(true)).await;` |
| jobs.rs | 7 | `use mindmount_proto::api::{PutAnchorRequest, TenantSettings};` | `use mindmount_proto::api::TenantSettings;` |
| jobs.rs | 21 | `use common::{Actor, TestApp, count, p};` | `use common::{Actor, TestApp, count};` |
| history.rs | 536-549 | `async fn kept_anchor(app: &TestApp) {..}` | delete |
| history.rs | 582, 614, 631, 682, 725, 759, 768, 1017, 1043, 1079 | `kept_anchor(&app).await;` | `app.anchor("/kept", Some(true)).await;` |
| history.rs | 798-808 | `let anchor = PutAnchorRequest {..}; let anchored = app.bearer(&full, ..)..; assert!(anchored.status().is_success());` | `kept_anchor_as(&app, &full).await;` |
| edit.rs | 115-125 | `let anchor = PutAnchorRequest {..}; app.root().request(Method::PUT, "/v1/anchors").json(&anchor).send().await.unwrap();` | `app.anchor("/kept", Some(true)).await;` |
| edit.rs | 3 | `use mindmount_proto::api::{EditRequest, PutAnchorRequest, SetMetadataRequest, TenantSettings};` | `use mindmount_proto::api::{EditRequest, SetMetadataRequest, TenantSettings};` |
| concurrency.rs | 488-498 | `let anchor = PutAnchorRequest {..}; let response = app.root()..; assert_eq!(response.status(), 200);` | `app.anchor("/kept", Some(true)).await;` |
| concurrency.rs | 15 | `PutAnchorRequest, ` in the `mindmount_proto::api` list | remove that name |
| batch.rs | 363-372 | `let anchor = PutAnchorRequest {..}; app.root().request(Method::PUT, "/v1/anchors")..;` | `app.anchor("/kept", Some(true)).await;` |
| batch.rs | 4 | `PutAnchorRequest, ` in the `mindmount_proto::api` list | remove that name |
| folders.rs | 77-87 | `let anchor = PutAnchorRequest { path: p("/d/kept"), snapshots: Some(true) }; let anchored = ..; assert!(anchored.status().is_success());` | `app.anchor("/d/kept", Some(true)).await;` |
| folders.rs | 4-5 | `PutAnchorRequest,` in the `mindmount_proto::api` list | remove that name |

`kept_anchor_as` (history.rs:895-907) stays, with its request built through the JWT actor:

```rust
/// A snapshots anchor at `/kept`, set up with `token`.
async fn kept_anchor_as(app: &TestApp, token: &str) {
    let anchor = PutAnchorRequest {
        path: p("/kept"),
        snapshots: Some(true),
    };
    let response = app
        .with_token(token)
        .request(Method::PUT, "/v1/anchors")
        .json(&anchor)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
}
```

The owner-SQL variants (`files_write.rs:239`, `resolver.rs:180`, `anchors.rs:235`) stay: they set
the flag on a row written directly, which is the point of those tests.

- [ ] **Step 2: Run**

```bash
cargo test -p mindmount-server --test it -- jobs:: history:: edit:: concurrency:: batch:: folders::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: same pass count. Clippy may name `FsPath` or `p` as unused in edit.rs, batch.rs or
folders.rs only if the anchor was its last use; remove exactly what it names.

- [ ] **Step 3: Commit**

```bash
git add crates/mindmount-server/tests/it/jobs.rs crates/mindmount-server/tests/it/history.rs crates/mindmount-server/tests/it/edit.rs crates/mindmount-server/tests/it/concurrency.rs crates/mindmount-server/tests/it/batch.rs crates/mindmount-server/tests/it/folders.rs
git commit -m "test(server): enable snapshots through the testkit anchor helper

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 8 (S8): one bounded poll helper and one "waits on a lock" probe

**Files:**
- Modify: `crates/mindmount-server/tests/common/mod.rs` (new `wait_until`, `wait_for_lock_waiter`, `wait_until_blocked_by`)
- Modify: `tests/it/concurrency.rs:29-30,100-125,578-600,634`; `locks.rs:5,85-86,149-161`;
  `jobs.rs:5,278-297`; `files_write.rs:4,9,333,342-362`; `batch.rs:304-308`

**Covers:** R-tests-04 (five hand-rolled loops), R-tests-03 (server part: `batch.rs:307` waits for
the blocked insert instead of a fixed 500 ms).

**Interfaces:**
- Produces:
  - `pub async fn wait_until<T>(what: &str, ready: impl AsyncFnMut() -> Option<T>) -> T`
  - `pub async fn wait_for_lock_waiter(app: &TestApp, statement_prefix: &str)`
  - `pub async fn wait_until_blocked_by(app: &TestApp, blocker_pid: i32)`

- [ ] **Step 1: Add the helpers**

In `tests/common/mod.rs` add `use std::time::{Duration, Instant};` and:

```rust
/// How often `wait_until` asks again, and how long it asks before failing the test.
const WAIT_POLL: Duration = Duration::from_millis(10);
const WAIT_LIMIT: Duration = Duration::from_secs(20);

/// Asks `ready` until it returns `Some`, and fails the test after `WAIT_LIMIT` naming `what`.
pub async fn wait_until<T>(what: &str, mut ready: impl AsyncFnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(value) = ready().await {
            return value;
        }
        assert!(started.elapsed() < WAIT_LIMIT, "waited {WAIT_LIMIT:?} for {what}");
        tokio::time::sleep(WAIT_POLL).await;
    }
}

/// Waits until a statement that starts with `statement_prefix` waits on a lock. The probe
/// connects as the app role, which sees the query text of the server's sessions.
pub async fn wait_for_lock_waiter(app: &TestApp, statement_prefix: &str) {
    let what = format!("a `{statement_prefix}` statement waiting on a lock");
    wait_until(&what, async || {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE wait_event_type = 'Lock' AND starts_with(ltrim(query), $1)",
        )
        .bind(statement_prefix)
        .fetch_one(app.state.db.pool())
        .await
        .unwrap();
        (waiting > 0).then_some(())
    })
    .await;
}

/// Waits until some backend waits on a lock held by `blocker_pid`, the test's own blocking
/// transaction. Unlike a statement-text probe, this cannot see a waiter of another test that
/// runs at the same time (`pg_stat_activity` lists every session of the role).
pub async fn wait_until_blocked_by(app: &TestApp, blocker_pid: i32) {
    let what = format!("a statement blocked by backend {blocker_pid}");
    wait_until(&what, async || {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
        )
        .bind(blocker_pid)
        .fetch_one(app.state.db.pool())
        .await
        .unwrap();
        (waiting > 0).then_some(())
    })
    .await;
}
```

`wait_for_lock_waiter` matches statement text only, so it serves the one test whose blocked
statement no other test issues (`UPDATE blobs SET last_used_at`, concurrency.rs:634). The two
`INSERT INTO nodes` races (files_write.rs, batch.rs) run beside other tests that insert nodes, so
they wait on their own blocker's pid with `wait_until_blocked_by`.

- [ ] **Step 2: concurrency.rs**

Delete `LOCK_WAIT_POLL` and `LOCK_WAIT_LIMIT` (lines 29-30). Replace the body of
`wait_for_lock_waiters` (lines 101-125) with:

```rust
async fn wait_for_lock_waiters(app: &TestApp, path: &str, expected: i64) {
    let key = lock_key(app.tenant_uuid().await, path);
    let what = format!("{expected} requests queued on {path}");
    common::wait_until(&what, async || {
        let waiting: i64 = sqlx::query_scalar(
            "WITH k AS (SELECT hashtextextended($1, 0) AS key)
             SELECT count(*) FROM pg_locks, k
             WHERE locktype = 'advisory' AND NOT granted AND objsubid = 1
               AND classid = ((k.key >> 32) & 4294967295)::oid
               AND objid = (k.key & 4294967295)::oid",
        )
        .bind(&key)
        .fetch_one(app.state.db.pool())
        .await
        .unwrap();
        (waiting == expected).then_some(())
    })
    .await;
}
```

Delete `wait_for_row_lock_waiter` (lines 578-600, with its doc comment). Line 634
`wait_for_row_lock_waiter(&app, "UPDATE blobs SET last_used_at").await;` becomes
`common::wait_for_lock_waiter(&app, "UPDATE blobs SET last_used_at").await;`.

- [ ] **Step 3: locks.rs**

Delete line 5 `use std::time::{Duration, Instant};` and lines 85-86 (`WAIT_FOR_BLOCK`, `POLL`).
Replace lines 149-161:

```rust
    let started = Instant::now();
    let held = loop {
        let held = advisory_locks_of(&db, writer_pid).await;
        if held.values().any(|granted| !granted) {
            break held;
        }
        assert!(
            started.elapsed() < WAIT_FOR_BLOCK,
            "the writer never blocked"
        );
        tokio::time::sleep(POLL).await;
    };
```

with:

```rust
    let held = common::wait_until("the writer to block", async || {
        let held = advisory_locks_of(&db, writer_pid).await;
        held.values().any(|granted| !granted).then_some(held)
    })
    .await;
```

- [ ] **Step 4: jobs.rs**

Delete `LEAD_WAIT_LIMIT` and `LEAD_POLL` (lines 278-279). Replace the body of `wait_to_lead`
(lines 285-297) with:

```rust
async fn wait_to_lead(other_instance: &Db) -> PoolConnection<Postgres> {
    common::wait_until("the leader lock to be released", async || {
        try_lead(other_instance).await.unwrap()
    })
    .await
}
```

Line 5 `use std::time::{Duration, Instant, SystemTime};` becomes `use std::time::{Duration, SystemTime};`.

- [ ] **Step 5: files_write.rs**

Delete `wait_for_blocked_node_insert` (lines 342-362). In
`a_concurrent_external_key_claim_is_a_conflict`, after the `holder` insert (line 323) add:

```rust
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
```

and line 333 `wait_for_blocked_node_insert().await;` becomes
`common::wait_until_blocked_by(&app, holder_pid).await;`. Delete line 4
`use std::time::Duration;` and remove `env` from line 9 (`use common::{Actor, TestApp, count};`).

The old probe opened its own owner pool (R-tests-12) and matched any `INSERT INTO nodes` with
`external_key` in the text, including the batch race test's; the new one waits for the backend
blocked by this test's `holder` only.

- [ ] **Step 6: batch.rs:304-308 (R-tests-03)**

```rust
    let commit_later = async move {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        racer.commit().await.unwrap();
    };
```

becomes:

```rust
    let racer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *racer)
        .await
        .unwrap();
    let app_ref = &app;
    let commit_later = async move {
        common::wait_until_blocked_by(app_ref, racer_pid).await;
        racer.commit().await.unwrap();
    };
```

Only the batch's insert, waiting on the unique index entry the racer holds, is blocked by the
racer's backend.

- [ ] **Step 7: Prove the batch wait can fail**

Temporarily pass `0` instead of `racer_pid` (no backend has pid 0) and run:

```bash
cargo test -p mindmount-server --test it batch::a_key_claimed_by_a_concurrent_write_is_an_external_key_conflict
```

Expected: FAIL after about 20 s with `waited 20s for a statement blocked by backend 0`.
Revert to `racer_pid`.

- [ ] **Step 8: Run**

```bash
cargo test -p mindmount-server --test it -- concurrency:: locks:: jobs:: files_write:: batch::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: same pass count as before.

- [ ] **Step 9: Commit**

```bash
git add crates/mindmount-server/tests/common/mod.rs crates/mindmount-server/tests/it/concurrency.rs crates/mindmount-server/tests/it/locks.rs crates/mindmount-server/tests/it/jobs.rs crates/mindmount-server/tests/it/files_write.rs crates/mindmount-server/tests/it/batch.rs
git commit -m "test(server): one bounded poll helper and one lock-waiter probe

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 9 (S9): `client.rs` starts its stubs one way and removes its token files on drop

**Files:** `crates/mindmount-server/tests/it/client.rs:221-248,312-320,332-340,356-358,376-420,494-505,632-676`

**Covers:** ST-D05, R-tests-11 (client.rs part).

**Interfaces:**
- Produces (module-private): `async fn serve(app: Router) -> String`; `struct TokenFile(PathBuf)` with `TokenFile::new()`.

- [ ] **Step 1: Add `serve` and use it at the five sites**

Add above `stub`:

```rust
/// Serves `app` on a local port and returns its URL.
async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}
```

At each of these sites the three lines

```rust
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
```

become `let url = serve(app).await;`: lines 244-246 (`stub`), 317-319
(`a_slow_metadata_call_times_out`), 337-339 (`a_search_outlives_the_metadata_deadline`), 502-504
(`an_upload_may_take_longer_than_the_stall_timeout_to_be_answered`), 672-674 (`lossy_proxy`). The
silent servers at 28 and 435 bind without `axum::serve` and stay.

- [ ] **Step 2: Token files removed on drop**

Replace `token_path` (lines 356-358) with:

```rust
/// A token file path in the temp dir. The file is removed on drop, also when the test fails.
struct TokenFile(std::path::PathBuf);

impl TokenFile {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("mindmount-token-{}", uuid::Uuid::new_v4())))
    }
}

impl Drop for TokenFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
```

In `a_changed_token_file_is_read_again` (line 379) and
`a_401_reads_the_token_file_again_and_retries_once` (line 403) replace `let file = token_path();`
with:

```rust
    let token_file = TokenFile::new();
    let file = token_file.0.clone();
```

and delete the last line of each test, `std::fs::remove_file(&file).unwrap();` (lines 390 and 418).

- [ ] **Step 3: Run**

```bash
cargo test -p mindmount-server --test it client::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: same pass count.

- [ ] **Step 4: Commit**

```bash
git add crates/mindmount-server/tests/it/client.rs
git commit -m "test(server): one stub server helper and self-removing token files in client tests

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---
### Task 10 (S10): delete scope refusals already in the scopes table

**Files:** `crates/mindmount-server/tests/it/{client_routes,acl,anchors,links,settings,files_write,files_delete,batch,history}.rs`

**Covers:** ST-T01.

**Interfaces:** none.

**Covering tests.** `scopes.rs::jwt_tokens_lacking_the_scope_are_forbidden` (scopes.rs:182) and
`scopes.rs::open_mode_identities_lacking_the_scope_are_forbidden` (scopes.rs:192) send every routed
operation with a token or identity that lacks its scope and assert `403` with `code == "forbidden"`
(`assert_forbidden`, scopes.rs:161-169); `every_routed_operation_has_a_scope_case` (scopes.rs:172)
fails if a route loses its row. Each deleted assert is one of these rows, checked there more
strongly (status and code, two auth modes):

| Deleted | What it asserts | Covering row |
|---|---|---|
| `client_routes.rs` `acl_needs_admin` (lines 95-102) | GET /v1/acl as a non-admin is `Forbidden` | scopes.rs:141 `GET /v1/acl`; client error decoding: `client.rs:201` `api_errors_carry_the_server_error_body` |
| `client_routes.rs` `admin_writes_need_admin` (lines 249-262) | PUT /v1/anchors as a non-admin is `Forbidden` | scopes.rs:145 `PUT /v1/anchors` |
| `acl.rs:240-256` | PUT, GET, DELETE /v1/acl as alice: 403 | scopes.rs:141-144 |
| `acl.rs:316-323` | readable-ids with `fs:write` only: 403 | scopes.rs:133 |
| `anchors.rs:149-156` | PUT /v1/anchors as alice: 403 | scopes.rs:145 |
| `links.rs:134-145` | POST /v1/links as alice: 403, and no link row after it | scopes.rs:147 (the extractor refuses before any store call, so the count adds nothing) |
| `links.rs:181` | DELETE /v1/links as alice: 403 | scopes.rs:149 |
| `settings.rs:55-69` | PUT and GET settings as alice: 403 | scopes.rs:139-140 |
| `settings.rs:154-162` | GET settings with `fs:read`: 403 | scopes.rs:139 |
| `files_write.rs:175-183` | PUT with `fs:read`: 403 | scopes.rs:98 |
| `files_delete.rs:47-54` | DELETE with `fs:read`: 403 | scopes.rs:99 |
| `batch.rs:398-399` | write-batch with `fs:read`: 403 | scopes.rs:111 |
| `history.rs:699-704` | restore with `fs:read`: 403 | scopes.rs:103 |

- [ ] **Step 1: Count the tests before**

```bash
cargo test -p mindmount-server --test it 2>&1 | grep "test result"
```

Note the passed count N.

- [ ] **Step 2: Delete**

- `client_routes.rs`: delete the whole tests `acl_needs_admin` (the `#[tokio::test]` line before
  `async fn acl_needs_admin()` through its closing `}`) and `admin_writes_need_admin` (likewise).
- `acl.rs:240-256`: delete from `let forbidden = set_acl_as(&app.user("alice"), "/x", vec![user("a", true)]).await;`
  through the third `403\n    );`. Rename the test `acl_changes_need_admin_and_validate_entries` to
  `acl_changes_validate_entries`.
- `acl.rs:316-323`: delete from `let no_read = app` through `assert_eq!(no_read.status(), 403);`
  (also the blank line before it).
- `anchors.rs:149-156`: delete from `let forbidden = app` through `assert_eq!(forbidden.status(), 403);`.
- `links.rs:134-145`: delete from `let forbidden = app` through the `count(..kind = 'link'..)` assert
  (`0\n    );`) and the blank line before `let forbidden`.
- `links.rs:181`: delete `assert_eq!(unlink(&app.user("alice"), "/real.md").await.status(), 403);`.
- `settings.rs:55-69`: delete from `let forbidden = app` through
  `assert_eq!(forbidden_read.status(), 403);`. Rename `settings_need_admin_and_valid_values` to
  `settings_need_valid_values`.
- `settings.rs:154-162`: delete from `let reader = issuer.token(&app.tenant, "reader", "fs:read", None);`
  through `assert_eq!(denied.status(), 403);` (and the blank line before).
- `files_write.rs:175-183`: delete the `assert_eq!(app.user("alice").scope("fs:read").put_text("/open.md", "x")..403);` statement.
- `files_delete.rs:47-54`: delete the `assert_eq!(app.user("alice").scope("fs:read").delete_file("/real.md")..403);`
  statement. Keep the root delete and the counts after it: they check that deleting a link's target
  removes the link and records one `unlink` change, which the scopes table does not cover. Rename
  the test `folders_links_and_permissions` to `deleting_folders_links_and_link_targets`.
- `batch.rs:398-399`: delete `let reader = batch_as(app.user("alice").scope("fs:read"), vec![item("/r.md", "x")]).await;`
  and `assert_eq!(reader.status(), 403);` and the blank line before them.
- `history.rs:699-704`: delete from `let reader = restore(` through `assert_eq!(reader.status(), 403);`.
  Rename `restore_checks_versions_write_access_and_snapshot_visibility` to
  `restore_checks_versions_and_snapshot_visibility`.

- [ ] **Step 3: Run**

```bash
cargo test -p mindmount-server --test it 2>&1 | grep "test result"
cargo test -p mindmount-server --test it scopes::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: passed count N - 2 (the two client_routes tests); the scopes tests pass. Clippy may name
an import that only a deleted line used (for example `ErrorCode` and `PutAnchorRequest` in client_routes.rs stay used at lines 81, 119,
208, 220; `user` there stays used at line 205):
remove exactly what it names.

- [ ] **Step 4: Commit**

```bash
git add crates/mindmount-server/tests/it/client_routes.rs crates/mindmount-server/tests/it/acl.rs crates/mindmount-server/tests/it/anchors.rs crates/mindmount-server/tests/it/links.rs crates/mindmount-server/tests/it/settings.rs crates/mindmount-server/tests/it/files_write.rs crates/mindmount-server/tests/it/files_delete.rs crates/mindmount-server/tests/it/batch.rs crates/mindmount-server/tests/it/history.rs
git commit -m "test(server): drop scope refusals that the scopes table already covers

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 11 (S11): `assert_refused`; delete the retried-move subset and the client copy of the subtree 413

**Files:**
- Modify: `crates/mindmount-server/tests/common/mod.rs` (new `assert_refused`)
- Modify: `crates/mindmount-server/tests/it/idempotency.rs:238-252`
- Modify: `crates/mindmount-server/tests/it/client.rs:814-822`
- Modify: `crates/mindmount-server/tests/it/batch.rs:1376`

**Covers:** ST-T05, ST-T06, R-tests-02 (the helper).

**Interfaces:**
- Produces: `pub async fn assert_refused(response: reqwest::Response, status: u16, code: ErrorCode) -> ApiError`.
  Tasks S15-S17, S22-S25 use it.

- [ ] **Step 1: Add the helper**

In `tests/common/mod.rs` add `use mindmount_proto::error::{ApiError, ErrorCode};` and:

```rust
/// Asserts a refusal by its status and the error body's `code`, and returns the body so the
/// caller can check its `path`, `message` or `item_index`. The body is in every failure
/// message. A `HEAD` answer has no body: check only its status.
pub async fn assert_refused(
    response: reqwest::Response,
    status: u16,
    code: ErrorCode,
) -> ApiError {
    let actual = response.status().as_u16();
    let text = response.text().await.unwrap();
    assert_eq!(actual, status, "{text}");
    let error: ApiError = serde_json::from_str(&text)
        .unwrap_or_else(|parse| panic!("not an error body ({parse}): {text}"));
    assert_eq!(error.code, code, "{text}");
    error
}
```

- [ ] **Step 2: Strengthen the server subtree 413 (ST-T06)**

`batch.rs:1376` `assert_eq!(error_of(response).await.0, 413);` becomes
`common::assert_refused(response, 413, ErrorCode::TooLarge).await;` (`ErrorCode` is already
imported in batch.rs).

- [ ] **Step 3: Prove it can fail**

Temporarily change `ErrorCode::TooLarge` to `ErrorCode::InvalidRequest` in that line and run:

```bash
cargo test -p mindmount-server --test it batch::a_subtree_read_too_small_for_one_entry_is_413
```

Expected: FAIL with `assertion `left == right` failed` showing `left: TooLarge`, `right: InvalidRequest`
and the body text. Revert to `ErrorCode::TooLarge`.

- [ ] **Step 4: Delete the two duplicates**

- `idempotency.rs:237-252`: delete the whole test `a_retried_move_replays_the_move`. Covering test:
  `idempotency.rs:98` `a_retried_overwriting_move_replays_the_move` records the same
  `KeyedOperation::Move { from, to }` (`overwrite` is not part of the key), replays through the same
  path and asserts the same `(replayed.to, replayed.moved) == (first.to, first.moved)`, plus the
  first status and the final content. A plain keyed move through the client is also covered by
  `client.rs:765` `a_keyed_move_whose_response_is_lost_is_answered_by_the_retry`. `move_keyed`
  stays: lines 302, 381, 388 use it.
- `client.rs:814-822`: delete the whole test `a_subtree_page_too_small_for_one_entry_is_413`.
  Covering tests: the rule itself is `batch.rs::a_subtree_read_too_small_for_one_entry_is_413`
  (now `(413, TooLarge)`); the client's `read_batch_page` wiring is
  `client.rs::subtree_pages_follow_the_cursor`, and its error decoding is
  `client.rs::api_errors_carry_the_server_error_body`.

- [ ] **Step 5: Run**

```bash
cargo test -p mindmount-server --test it 2>&1 | grep "test result"
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: passed count = the count before this task - 2. If `subtree_page_request` in client.rs
is still used by `subtree_pages_follow_the_cursor` (it is), it stays.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/tests/common/mod.rs crates/mindmount-server/tests/it/idempotency.rs crates/mindmount-server/tests/it/client.rs crates/mindmount-server/tests/it/batch.rs
git commit -m "test(server): assert_refused helper; drop two duplicate tests, check the subtree 413 code

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---
### Task 12 (S12): auth rejections assert their error code

**Files:**
- Modify: `crates/mindmount-server/src/auth/jwt.rs` tests (`mod tests` from line 426; sites 489-512, 525-534, 537-547, 550-581, 776-782, 793-812)
- Modify: `crates/mindmount-server/src/auth/open.rs` tests (sites 102-111, 114-126)

**Covers:** ST-T10, "Introduced by PR #3" item 2 (`rejects_a_token_that_is_not_valid_yet`).

**Interfaces:**
- Produces (test-only, jwt.rs): `async fn rejection(auth: &JwtAuthenticator, headers: &HeaderMap) -> String`, `const INVALID_TOKEN: &str`.

- [ ] **Step 1: Add the rejection helper to the jwt tests**

In `jwt.rs` `mod tests`, add `use mindmount_proto::error::ErrorCode;` to its imports and, after
`fn authenticator(..)`:

```rust
    /// The message of a token that fails verification; distinct from the missing-token and
    /// claim messages, so each assert names the check that refused.
    const INVALID_TOKEN: &str = "invalid or expired token";

    /// Every JWT rejection is `unauthenticated` (a 401), never a retryable or internal error.
    /// Returns its message.
    async fn rejection(auth: &JwtAuthenticator, headers: &HeaderMap) -> String {
        let error = auth
            .authenticate(headers)
            .await
            .expect_err("the request is rejected");
        assert_eq!(error.code, ErrorCode::Unauthenticated, "{error}");
        error.message
    }
```

- [ ] **Step 2: Rewrite the `is_err()` sites**

`rejects_expired_wrong_audience_and_missing_tokens` (lines 489-512), the three `assert!(..is_err())`:

```rust
        assert_eq!(
            rejection(&authenticator(&keys.public_pem, AUDIENCE), &bearer(&expired)).await,
            INVALID_TOKEN
        );

        let valid = mint_token(&keys.private_pem, &request(now() + 300)).unwrap();
        assert_eq!(
            rejection(&authenticator(&keys.public_pem, "other"), &bearer(&valid)).await,
            INVALID_TOKEN
        );
        assert_eq!(
            rejection(&authenticator(&keys.public_pem, AUDIENCE), &HeaderMap::new()).await,
            "missing bearer token"
        );
```

`rejects_a_token_that_is_not_valid_yet` (line 529) `assert!(auth.authenticate(&bearer(&future)).await.is_err());`:

```rust
        assert_eq!(rejection(&auth, &bearer(&future)).await, INVALID_TOKEN);
```

The two `is_ok()` controls after it stay: they show that only `nbf` differs.

`rejects_a_token_signed_by_another_key` (lines 541-546):

```rust
        assert_eq!(
            rejection(&authenticator(&other.public_pem, AUDIENCE), &bearer(&token)).await,
            INVALID_TOKEN
        );
```

`rejects_alg_none_and_unconfigured_hs256` (lines 561-566 and 575-580):

```rust
        assert_eq!(
            rejection(&authenticator(&keys.public_pem, AUDIENCE), &bearer(&none)).await,
            INVALID_TOKEN
        );
```

and the same with `&bearer(&hs)`.

`an_unknown_kid_refetches_the_jwks_at_most_once_per_interval` (lines 776-782):

```rust
        assert_eq!(
            rejection(&authenticator, &bearer(&later.token())).await,
            INVALID_TOKEN,
            "a second unknown kid within the interval does not refetch"
        );
```

`rejects_a_blank_padded_or_oversized_tenant_claim` (lines 805-810):

```rust
            assert_eq!(
                rejection(&authenticator(&keys.public_pem, AUDIENCE), &bearer(&token)).await,
                "token has an invalid tenant claim"
            );
```

`validate_hs256_secret` at lines 610-611 stays `is_err()` (it returns `anyhow`, no code).

- [ ] **Step 3: open.rs**

Add `use mindmount_proto::error::ErrorCode;` to `open.rs`'s `mod tests`. Lines 106-109:

```rust
            let error = OpenAuthenticator
                .authenticate(&headers)
                .await
                .expect_err("rejected");
            assert_eq!(
                error.code,
                ErrorCode::InvalidRequest,
                "{name} without principal"
            );
```

Line 124 `assert!(OpenAuthenticator.authenticate(&headers).await.is_err());`:

```rust
            let error = OpenAuthenticator
                .authenticate(&headers)
                .await
                .expect_err("rejected");
            assert_eq!(error.code, ErrorCode::InvalidRequest, "{tenant:?}");
```

- [ ] **Step 4: Prove the jwt asserts can fail**

Temporarily change `jwt.rs:395` `.ok_or_else(|| AppError::unauthenticated("invalid or expired token"))?;`
to `.ok_or_else(|| AppError::unavailable("invalid or expired token"))?;` and run:

```bash
cargo test -p mindmount-server --lib auth::jwt::
```

Expected: FAIL in `rejects_a_token_that_is_not_valid_yet` (and the other INVALID_TOKEN tests) with
`left: Unavailable` / `right: Unauthenticated`. Revert the line. Then temporarily change `open.rs:20`
`AppError::invalid_request("invalid tenant header")` to `AppError::forbidden(..)`, run
`cargo test -p mindmount-server --lib auth::open::`, expect FAIL in
`oversized_or_blank_tenant_is_rejected` with `left: Forbidden`, and revert.

- [ ] **Step 5: Run**

```bash
cargo test -p mindmount-server --lib auth::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/src/auth/jwt.rs crates/mindmount-server/src/auth/open.rs
git commit -m "test(server): auth rejections assert their error code and message

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 13 (S13): the obstruction test reads the body; the positive-limits test uses a literal list

**Files:**
- Modify: `crates/mindmount-server/src/error.rs:263-274` (test)
- Modify: `crates/mindmount-server/src/config.rs:189-206` (`positive_keys`, test-only), `:764-778` (test)

**Covers:** ST-T08, ST-T09.

**Interfaces:** removes the test-only `Limits::positive_keys`.

- [ ] **Step 1: ST-T08**

Replace the test at `error.rs:263-274` with:

```rust
    #[tokio::test]
    async fn obstruction_travels_as_a_response_extension_and_is_not_serialized() {
        let sent = obstruction_at("/a/b");
        let response = AppError::not_a_directory("/a/b/c")
            .obstructed_by(sent.clone())
            .into_response();

        let obstruction = response.extensions().get::<Obstruction>().unwrap();
        assert_eq!(obstruction.link_carriers, sent.link_carriers);
        assert_eq!(obstruction.node_carrier, sent.node_carrier);
        assert_eq!(obstruction.path, path("/a/b"));

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let fields: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(fields, ["code", "message", "path", "request_id"], "{body}");
    }
```

(The keys come out in this order with and without serde_json's `preserve_order`: it is both the
sorted order and the field order of `ApiError`.)

- [ ] **Step 2: Prove it can fail**

Temporarily change the expected list to `["code", "message", "request_id"]`, run
`cargo test -p mindmount-server --lib error::tests::obstruction_travels_as_a_response_extension_and_is_not_serialized`,
expect FAIL showing `left: ["code", "message", "path", "request_id"]`. Revert.

- [ ] **Step 3: ST-T09**

Delete `Limits::positive_keys` with its doc comment and `#[cfg(test)]` (config.rs lines 189-206).
Replace the test `limits_that_must_be_positive_are_validated` (lines 764-778) with:

```rust
    #[test]
    fn limits_that_must_be_positive_are_validated() {
        // A literal list, not the groups' own `positive_limits()`: a limit left out of its
        // group's list must fail here.
        const POSITIVE: [&str; 21] = [
            "max_file_bytes",
            "upload_part_bytes",
            "upload_parts_in_flight",
            "large_upload_concurrency",
            "presign_ttl_secs",
            "write_batch_max_items",
            "write_batch_max_bytes",
            "read_batch_max_bytes",
            "batch_max_paths",
            "list_max",
            "tree_max_depth",
            "tree_max_entries",
            "search_max_scopes",
            "glob_max",
            "grep_max",
            "regex_size_limit",
            "grep_max_scan_bytes",
            "metadata_max_bytes",
            "snapshot_keep_last",
            "max_inline_text_setting",
            "db_max_connections",
        ];
        for limit in POSITIVE {
            Jail::expect_with(|jail| {
                jail.create_file("mindmount.toml", MINIMAL)?;
                jail.set_env(format!("MINDMOUNT_LIMITS__{}", limit.to_uppercase()), "0");
                let error = Config::load(Some(Path::new("mindmount.toml")))
                    .expect_err("a zero limit is rejected");
                assert!(error.to_string().contains(limit), "{limit}: {error}");
                Ok(())
            });
        }
        assert!(Limits::default().validate().is_ok());
    }
```

The 21 keys are today's `positive_limits()` lists (config.rs:258-268, 297-304, 335-341, 386-395,
444-446, 476-483, 507-509; links has none). The other 13 of the 34 keys in
`every_limits_env_key_sets_its_field` may be 0.

- [ ] **Step 4: Prove it can fail**

Temporarily remove `("list_max", widen(self.list_max)),` from `ListingLimits::positive_limits`
(config.rs:335-341) and change its return type `[NamedLimit; 3]` to `[NamedLimit; 2]`. Run
`cargo test -p mindmount-server --lib config::tests::limits_that_must_be_positive_are_validated`.
Expected: FAIL with `a zero limit is rejected`. Revert both edits.

- [ ] **Step 5: Run**

```bash
cargo test -p mindmount-server --lib -- error:: config::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/src/error.rs crates/mindmount-server/src/config.rs
git commit -m "test(server): check the obstruction body and list the positive limits literally

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 14 (S14): the read-only transaction and the move context assert exact values

**Files:**
- Modify: `crates/mindmount-server/tests/it/schema.rs:6-7,116-119`
- Modify: `crates/mindmount-server/tests/it/history.rs:246-247`

**Covers:** R-tests-15 (server sites).

**Interfaces:** none.

- [ ] **Step 1: schema.rs**

After `const INSUFFICIENT_PRIVILEGE: &str = "42501";` (line 7) add:

```rust
/// SQLSTATE of a write in a read-only transaction.
const READ_ONLY_SQL_TRANSACTION: &str = "25006";
```

Replace lines 116-119:

```rust
    let rejected = sqlx::query("DELETE FROM nodes WHERE path = '/late.md'")
        .execute(&mut *read)
        .await;
    assert!(rejected.is_err(), "read transactions are READ ONLY");
```

with:

```rust
    let error = sqlx::query("DELETE FROM nodes WHERE path = '/late.md'")
        .execute(&mut *read)
        .await
        .expect_err("read transactions are READ ONLY");
    assert_eq!(
        error
            .as_database_error()
            .and_then(|db| db.code())
            .as_deref(),
        Some(READ_ONLY_SQL_TRANSACTION),
        "the transaction refuses the write, not some other error: {error}"
    );
```

- [ ] **Step 2: history.rs**

In `a_hidden_destination_does_not_select_the_move`, line 247
`assert!(root_log.changes[0].context.is_some());` becomes:

```rust
    assert_eq!(
        root_log.changes[0].context,
        Some(serde_json::json!({"note": "to /team/y.md"})),
        "root sees the writer's context"
    );
```

- [ ] **Step 3: Prove both can fail**

Temporarily set `READ_ONLY_SQL_TRANSACTION` to `"25P02"` and the expected note to `"elsewhere"`.
Run:

```bash
cargo test -p mindmount-server --test it schema::read_transactions_see_one_snapshot_and_cannot_write
cargo test -p mindmount-server --test it history::a_hidden_destination_does_not_select_the_move
```

Expected: both FAIL (`left: Some("25006")`, and the note mismatch). Revert both.

- [ ] **Step 4: Run**

```bash
cargo test -p mindmount-server --test it -- schema:: history::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-server/tests/it/schema.rs crates/mindmount-server/tests/it/history.rs
git commit -m "test(server): assert the read-only SQLSTATE and the recorded move context

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---
### Task 15 (S15): refusals assert their error code — history, isolation, idempotency, concurrency, health, settings

**Files:** `crates/mindmount-server/tests/it/{history,isolation,idempotency,concurrency,health,settings}.rs`

**Covers:** R-tests-02 (these modules), "Introduced by PR #3" item 1
(`settings.rs::tenant_settings_need_a_token_whose_paths_cover_the_root`).

**Interfaces:**
- Consumes: `common::assert_refused` (Task S11), `TestApp::with_token` (Task S6),
  `mindmount_server::store::access::OUTSIDE_PATHS` (production constant, `pub`, `src/store/access.rs:27`).
- Produces: history.rs `versions_by_node(actor, node_id) -> reqwest::Response` (replaces
  `versions_status_by_node`); concurrency.rs `restore_in_place(..) -> reqwest::Response`,
  `status_and_code(response) -> (u16, Option<String>)`; isolation.rs `sent(RequestBuilder) -> Response`.

The full site list with the code for each site and its producing server line is **Appendix S-A (in `docs/plans/2026-11-07-quality-pass-theme-1-tests-appendix.md`)**
(below). Apply every row and block of it, module by module, with these adjustments:

- Sites already gone: history.rs 699-704 (Task S10), 798-808 (Task S7), settings.rs 154-162 (Task
  S10), isolation.rs `jwt_put` (Task S6). The settings rewrite in S-A ends after the `unrestricted`
  PUT, which matches the test after Task S10.
- Where a row's replacement keeps a context string as a `// ..` comment, write the comment on the
  line above the `assert_refused` call.
- Imports: add `use mindmount_proto::error::ErrorCode;` to each of the six modules that lacks it,
  and `use mindmount_server::store::access::OUTSIDE_PATHS;` to history.rs and settings.rs.
- Exceptions that stay status-only, each for the reason given in S-A: history.rs 112 (axum `Query`
  rejection, no `ApiError` body), isolation.rs 203-207 (HEAD has no body), concurrency.rs 231, 271,
  737, 823, 855 (tallies of 412s among racing writers; 412 has one code).

- [ ] **Step 1: history.rs and idempotency.rs** — apply S-A "history.rs" and "idempotency.rs".
- [ ] **Step 2: isolation.rs and health.rs** — apply S-A "isolation.rs" (including the 471-481 message comparison) and "health.rs".
- [ ] **Step 3: concurrency.rs** — apply S-A "concurrency.rs" (the `restore_in_place` rewrite, the 423-427 site, and the race-outcome rewrite of `file_and_folder_creation_race_has_one_winner` with `status_and_code`). The race rewrite pins the loser's code; Task S19 later runs this test on a multi-thread runtime. If either run shows a code the `match` does not list, report it to the coordinator with the panic text; do not loosen it back to a status check.
- [ ] **Step 4: settings.rs** — apply S-A "settings.rs" (the 86 site, the optional 96-98 tidy, and the PR #3 test rewrite).

- [ ] **Step 5: Prove the codes can fail**

Temporarily change, in settings.rs, `assert_eq!(refused.message, OUTSIDE_PATHS);` (first one) to
`assert_eq!(refused.message, "token lacks fs:admin");`, and in idempotency.rs line 424's
replacement `ErrorCode::InvalidRequest` to `ErrorCode::InvalidPath`. Run:

```bash
cargo test -p mindmount-server --test it settings::tenant_settings_need_a_token_whose_paths_cover_the_root
cargo test -p mindmount-server --test it idempotency::
```

Expected: both FAIL with the mismatch and the body text. Revert both.

- [ ] **Step 6: Run**

```bash
cargo test -p mindmount-server --test it -- history:: isolation:: idempotency:: concurrency:: health:: settings::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
grep -nE "status\(\), 4[0-9][0-9]|, 4[0-9][0-9]\)" crates/mindmount-server/tests/it/{history,isolation,idempotency,health,settings}.rs
```

Expected: tests PASS; the grep prints only the listed exceptions (history.rs `changes_with_op_filter`
400, isolation.rs HEAD 404).

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-server/tests/it/history.rs crates/mindmount-server/tests/it/isolation.rs crates/mindmount-server/tests/it/idempotency.rs crates/mindmount-server/tests/it/concurrency.rs crates/mindmount-server/tests/it/health.rs crates/mindmount-server/tests/it/settings.rs
git commit -m "test(server): refusals in history, isolation, idempotency and settings check their code

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 16 (S16): refusals assert their error code — moves, links, acl, anchors, folders, files_delete, append

**Files:** `crates/mindmount-server/tests/it/{moves,links,acl,anchors,folders,files_delete,append}.rs`

**Covers:** R-tests-02 (these modules).

**Interfaces:**
- Consumes: `common::assert_refused` (S11); `Actor::stat`, `TestApp::with_token` (S6); the
  module helpers from S6: acl.rs `acl_request`, anchors.rs `anchor_request`, links.rs `link_request`.

The site list is **Appendix S-B (in `docs/plans/2026-11-07-quality-pass-theme-1-tests-appendix.md`)**. Apply it with these adjustments, which replace the S-B
blocks that assumed other helper names:

- Gone already: acl.rs 240-256 and 316-323, anchors.rs 149-156, links.rs 134-145 and 181 (Task
  S10). links.rs 431-479 is restructured by Task S23 and is not touched here.
- **acl.rs token test** (`admin_tokens_keep_their_paths_restriction`, the refusal loop at 439-447)
  becomes:

```rust
    let scoped_actor = app.with_token(&scoped);
    for path in outside {
        for method in [Method::PUT, Method::GET, Method::DELETE] {
            common::assert_refused(
                acl_request(&scoped_actor, method, path).await,
                403,
                ErrorCode::Forbidden,
            )
            .await;
        }
    }
```

  The success table after it stays `acl_request(&scoped_actor, method.clone(), "/a/in.md").await.status()`.
- **anchors.rs token test** (`admin_tokens_keep_their_paths_restriction_on_anchors`, loop at 249-257)
  becomes:

```rust
    let scoped_actor = app.with_token(&scoped);
    for path in ["/secret", "/secret/f.md/x", "/a/out", "/b"] {
        for method in [Method::PUT, Method::DELETE] {
            common::assert_refused(
                anchor_request(&scoped_actor, method, path).await,
                403,
                ErrorCode::Forbidden,
            )
            .await;
        }
    }
```

  and its two success checks use `anchor_request(&scoped_actor, Method::PUT, "/a/inside").await.status()`
  and the same with `Method::DELETE`. S-B rows 2-6 use `put_anchor(&app, ..)` and
  `delete_anchor(&app, ..)` unchanged (those helpers keep taking `&TestApp`).
- **links.rs token test** (`admin_tokens_keep_their_paths_restriction_on_links`, 276-303) becomes:

```rust
    let scoped_actor = app.with_token(&scoped);
    for (path, target, _case) in refused {
        common::assert_refused(
            link_request(&scoped_actor, Method::POST, path, target).await,
            403,
            ErrorCode::Forbidden,
        )
        .await;
    }
    for path in ["/secret/l", "/a/out/l"] {
        common::assert_refused(
            link_request(&scoped_actor, Method::DELETE, path, "/").await,
            403,
            ErrorCode::Forbidden,
        )
        .await;
    }
```

  and the success checks `link_request(&scoped_actor, Method::POST, "/a/in", "/a/t.md").await.status()`
  (201) and `link_request(&scoped_actor, Method::DELETE, "/a/in", "/").await.status()` (204). Rename
  the tuple field `case` to `_case` only if clippy reports it unused; better, delete the third tuple
  element from `refused` and from the pattern (the body's `message` names the refusal).
- **links.rs 380-389** (`stat_hides_links_whose_target_is_outside_the_token_paths`): delete the
  `stat_status` closure and use the S-B "Token test" block with `scoped_actor.stat(..)`, and the
  last line `let inside: EntryMeta = scoped_actor.stat("/a/in").await.json().await.unwrap();`.
- `move_as` already takes an actor, so S-B's moves token block (`move_as(&scoped_actor, ..)`)
  applies as written; folders' `delete_folder(app.with_token(&scoped), ..)` too.
- Imports: `use mindmount_proto::error::ErrorCode;` in moves.rs, acl.rs, anchors.rs, folders.rs,
  files_delete.rs, append.rs (links.rs has it). If links.rs 499-501 takes S-B's optional rewrite,
  drop `ApiError` from links.rs's import.

- [ ] **Step 1: moves.rs** — apply S-B "moves.rs" (28 sites). Task S25 later turns `rejects_bad_moves`
  into a table; here only its asserts change.
- [ ] **Step 2: links.rs and anchors.rs** — apply S-B with the overrides above.
- [ ] **Step 3: acl.rs and folders.rs** — apply S-B with the acl override above.
- [ ] **Step 4: files_delete.rs and append.rs** — apply S-B as written.

- [ ] **Step 5: Prove the codes can fail**

Temporarily change S-B moves.rs row 6 (`/b.md` onto `/c.md` without overwrite) to
`ErrorCode::IsADirectory`, run `cargo test -p mindmount-server --test it moves::rejects_bad_moves`,
expect FAIL with `left: AlreadyExists`, revert. Do the same with append.rs row 1
(`ErrorCode::InvalidPath`), run `cargo test -p mindmount-server --test it append::`, expect FAIL with
`left: InvalidRequest`, revert.

- [ ] **Step 6: Run**

```bash
cargo test -p mindmount-server --test it -- moves:: links:: acl:: anchors:: folders:: files_delete:: append::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
grep -nE "status\(\), 4[0-9][0-9]|, 4[0-9][0-9]\)|^\s+4[0-9][0-9],?$" crates/mindmount-server/tests/it/{moves,acl,anchors,folders,files_delete,append}.rs
```

Expected: tests PASS; the grep prints nothing.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-server/tests/it/moves.rs crates/mindmount-server/tests/it/links.rs crates/mindmount-server/tests/it/acl.rs crates/mindmount-server/tests/it/anchors.rs crates/mindmount-server/tests/it/folders.rs crates/mindmount-server/tests/it/files_delete.rs crates/mindmount-server/tests/it/append.rs
git commit -m "test(server): refusals in moves, links, acl, anchors, folders and appends check their code

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 17 (S17): refusals assert their error code — files_read, files_write, edit, batch, browse, concealment, search, tree

**Files:** `crates/mindmount-server/tests/it/{files_read,files_write,edit,batch,browse,concealment,search,tree}.rs`

**Covers:** R-tests-02 (these modules; for concealment, also the "same body as a genuinely missing
path" comparison the evidence asks for).

**Interfaces:**
- Consumes: `common::assert_refused` (S11), `TestApp::with_token` and `Actor::seed_text` (S6).
- Produces: concealment.rs `MISSING`, `REQUESTED`, `comparable`, `assert_refused_on(route, response, status, code)`,
  `assert_refused_like(..)`, `assert_hidden(actor, route, hidden_path)` (Tasks S22 uses
  `assert_refused_on` and `assert_hidden`); search.rs `glob_response`, `grep_response`; tree.rs
  `tree_response` (each returns `reqwest::Response`). batch.rs `error_of` is deleted.

The site list is **Appendix S-C (in `docs/plans/2026-11-07-quality-pass-theme-1-tests-appendix.md`)**. Apply it with these adjustments:

- Gone or owned elsewhere: batch.rs 398-399 (S10) and 1376 (S11 already uses `assert_refused`, so
  delete `error_of` (batch.rs:39-47) in this task); files_write.rs 175-183 (S10) and 427-449 (S22);
  browse.rs 293-322 (S24); tree.rs 162-208 (S23). In concealment.rs, apply the C1 block to
  `a_file_outside_the_token_paths_answers_like_nothing_there` and to
  `a_file_behind_a_readable_link_outside_the_token_paths_answers_like_nothing_there` (Task S22 then
  adds the unrestricted control to the second), and the `assert_hidden` row to
  `a_hidden_file_in_the_way_answers_not_found` (Task S22 then widens it to all routes).
- The concealment helpers' `actor` parameter is `&Actor<'_>`; S6 left `status_as(actor: &Actor<'_>, ..)`
  as it was, so the C1 block's `status_as(&actor, ..)` compiles as written.
- batch.rs:1439/1441 (`match` arms in the R-tests-01 sweep) are handled by Task S18, not here.
- Exceptions that stay status-only: files_read.rs 150 and 290 (HEAD), and the HEAD iterations inside
  the concealment helpers.

- [ ] **Step 1: files_read.rs, files_write.rs, edit.rs** — apply S-C for these three.
- [ ] **Step 2: batch.rs** — apply S-C "batch.rs" blocks B1-B13 and the other rows; delete `error_of`.
- [ ] **Step 3: browse.rs, search.rs, tree.rs** — apply S-C (including the `glob_response`,
  `grep_response`, `tree_response` rewrites).
- [ ] **Step 4: concealment.rs** — add the four helpers and apply the rows and C1 as adjusted above.

- [ ] **Step 5: Prove the comparison can fail**

In concealment.rs, temporarily change `assert_hidden`'s `404, ErrorCode::NotFound` to
`404, ErrorCode::Forbidden` and run

```bash
cargo test -p mindmount-server --test it concealment::
```

Expected: FAIL with `left: NotFound` / `right: Forbidden`. Revert. Then change batch.rs B1's
`assert_eq!(error.item_index, Some(1));` to `Some(0)`, run `cargo test -p mindmount-server --test it batch::`,
expect FAIL `left: Some(1)`, revert.

- [ ] **Step 6: Run**

```bash
cargo test -p mindmount-server --test it -- files_read:: files_write:: edit:: batch:: browse:: concealment:: search:: tree::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
grep -n "error_of" crates/mindmount-server/tests/it/batch.rs
```

Expected: tests PASS; the grep prints nothing.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-server/tests/it/files_read.rs crates/mindmount-server/tests/it/files_write.rs crates/mindmount-server/tests/it/edit.rs crates/mindmount-server/tests/it/batch.rs crates/mindmount-server/tests/it/browse.rs crates/mindmount-server/tests/it/concealment.rs crates/mindmount-server/tests/it/search.rs crates/mindmount-server/tests/it/tree.rs
git commit -m "test(server): refusals in reads, writes, batches, search and concealment check their code

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---
### Task 18 (S18): setup writes check their response

**Files:** every `crates/mindmount-server/tests/it/*.rs` with a discarded `put_text` (list below)

**Covers:** R-tests-01.

**Interfaces:**
- Consumes: `Actor::seed_text(&self, fs_path, body) -> EntryMeta` (Task S6).

Rule: a `put_text` whose response is discarded (a statement `<actor>.put_text(a, b).await;`) is an
arrange-step write and becomes `<actor>.seed_text(a, b).await;`. `put_text` stays wherever the test
uses the response. The three group reviews (Appendices S-A, S-B, S-C, sections "R-tests-01")
checked every discarded call: none may legitimately fail.

Single-line sites at `ec1aacb` (file: lines), 265 in all; some were already converted or removed by
Tasks S6, S22-S24 and the command below skips those:

| File | Lines |
|---|---|
| acl.rs | 59 77 78 150 158 329 350 |
| anchors.rs | 48 49 50 58 144 174 210 |
| append.rs | 145 164 |
| batch.rs | 64 107 172 184 201 221 239 292 349 406 507 620 621 664 775 776 802 803 814 838 856 859 1002 1003 1170 1194 1195 1223 1224 1241 1243 1246 1273 1288 1306 1337 1350 1366 1433 |
| browse.rs | 51 67 68 80 82 102 103 150 151 202 221 236 249 275 296 297 327 |
| concealment.rs | 127 128 167 243 300 |
| concurrency.rs | 258 281 302 345 391 673 801 |
| edit.rs | 39 53 93 174 175 193 213 226 326 345 370 380 381 401 |
| files_delete.rs | 9 25 43 73 93 103 |
| files_read.rs | 35 79 106 126 137 138 172 279 300 |
| files_write.rs | 51 75 83 94 113 184 241 242 365 |
| folders.rs | 36 75 76 122 123 152 180 181 197 199 201 203 |
| history.rs | 53 54 98 99 118 144 170 183 211 253 268 308 331 512 583 584 615 618 683 684 726 727 760 769 |
| idempotency.rs | 101 102 210 211 241 325 357 |
| jobs.rs | 183 213 |
| links.rs | 62 110 119 126 151 174 195 309 337 338 432 433 |
| moves.rs | 38 64 112 113 114 139 140 154 190 191 218 232 233 249 250 252 254 258 315 349 350 377 378 379 491 501 503 513 522 |
| search.rs | 56 79 80 81 94 95 106 108 122 123 143 144 145 160 161 162 177 179 185 202 204 209 254 255 274 465 487 585 598 613 636 645 646 647 661 662 663 706 |
| settings.rs | 41 |
| tree.rs | 53 78 79 80 97 98 111 126 127 128 150 151 152 167 168 216 |

Multi-line sites (the `.put_text(` line of a statement that ends in `.await;` with no binding):
batch.rs 661 (`for i in 0..5` loop), edit.rs 126, history.rs 1081 and 1084, search.rs 463, 485,
529, 532, 564.

Not converted: batch.rs 1439 and 1441 are arms of a `match` whose other arm is a `delete_file`
(both arms must have one type); they keep `put_text` and the `match` result is already discarded
on purpose there (Appendix S-C (in `docs/plans/2026-11-07-quality-pass-theme-1-tests-appendix.md`), batch.rs R-tests-01 note gives an optional unit-arm rewrite).

- [ ] **Step 1: Convert the single-line sites**

```bash
perl -pi -e 's/\.put_text\(/.seed_text(/ if /^\s+[^=]*\.put_text\(.*\)\.await;\s*$/ && !/\blet\b|assert/' crates/mindmount-server/tests/it/*.rs
```

The pattern takes only statements that end in `.await;`, contain no `=` (no binding, no `=>` match
arm) and no `let` or `assert`.

- [ ] **Step 2: Convert the multi-line sites**

In each listed multi-line statement change `.put_text(` to `.seed_text(` (for example edit.rs:125-127
becomes `app.root()\n        .seed_text("/kept/long.md", "a fairly long line of text")\n        .await;`).

- [ ] **Step 3: Check none is left**

```bash
grep -nE "^\s+[^=]*\.put_text\(.*\)\.await;\s*$" crates/mindmount-server/tests/it/*.rs | grep -v "let \|assert"
grep -nA2 "^\s*\.put_text(" crates/mindmount-server/tests/it/*.rs
```

Expected: the first grep prints nothing. The second lists the remaining multi-line `put_text`
calls: each must be bound (`let x = ..`) or asserted on; none may end its statement with a bare
`.await;`.

- [ ] **Step 4: Prove a refused seed fails at the seed**

Temporarily change the first seed of `moves.rs::rejects_bad_moves` to
`app.root().seed_text("/", "x").await;` and run
`cargo test -p mindmount-server --test it moves::rejects_bad_moves`. Expected: FAIL with
`seeding /: 4` followed by the server's error body. Revert.

- [ ] **Step 5: Run**

```bash
cargo test -p mindmount-server --test it
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: same pass count as before this task.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/tests/it
git commit -m "test(server): arrange-step writes fail at the write when the server refuses them

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

(Check `git status` first: only `tests/it/*.rs` files may be staged.)

---

### Task 19 (S19): in-process concurrency tests run on a multi-thread runtime

**Files:** `crates/mindmount-server/tests/it/concurrency.rs` (7 tests), `crates/mindmount-server/tests/it/tenancy.rs:36`

**Covers:** R-tests-10 (server sites; the mount sites belong to the mount section).

**Interfaces:** none.

The testkit spawns the server onto the test's runtime (`mindmount-testkit/src/lib.rs:230`), so on a
current-thread runtime the racing requests never run in parallel in-process. Only the tests whose
point is an unordered race move; the tests that order their contenders through a held lock
(`queued_in_order`, `hold_path_lock`, `wait_for_lock_waiters`, the row-lock probe) stay, since the
lock decides their order on any runtime.

- [ ] **Step 1: Change the attribute**

Replace `#[tokio::test]` with `#[tokio::test(flavor = "multi_thread", worker_threads = 4)]` above:

| File | Test |
|---|---|
| concurrency.rs | `file_and_folder_creation_race_has_one_winner` (182) |
| concurrency.rs | `concurrent_if_match_writes_have_exactly_one_winner` (203) |
| concurrency.rs | `concurrent_edits_with_a_version_have_exactly_one_winner` (256) |
| concurrency.rs | `concurrent_edits_lose_no_update` (278) |
| concurrency.rs | `concurrent_batches_claiming_one_external_key_have_one_winner` (438) |
| concurrency.rs | `if_match_reads_racing_a_write_never_mix_versions` (704) |
| concurrency.rs | `concurrent_appends_with_one_version_have_exactly_one_winner` (828) |
| tenancy.rs | `resolve_is_stable_and_safe_under_concurrency` (37) |

Staying on the default runtime (lock-ordered): `writes_during_a_folder_move_land_at_the_old_or_the_new_location`,
`writes_through_a_link_follow_its_target_when_it_moves`, `acl_changes_during_writes_keep_invariant_six`,
`restore_racing_the_sweep_keeps_the_blob_it_touched`, `restore_behind_the_sweep_fails_without_referencing_the_swept_blob`,
`restore_in_place_never_overwrites_a_file_that_took_the_path`, `a_retry_racing_its_first_attempt_answers_the_same_result`,
`a_conditional_replace_and_a_write_to_its_target_have_one_winner_in_either_order`.

- [ ] **Step 2: Run three times**

```bash
for i in 1 2 3; do cargo test -p mindmount-server --test it -- concurrency:: tenancy:: || break; done
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: PASS all three times. A failure here is a real race the old runtime hid: stop and report
it (it is a behaviour bug, out of scope for this theme), do not loosen the test. This includes
`file_and_folder_creation_race_has_one_winner`, whose loser's code Task S15 pins
(`not_a_directory` for the folder write, `is_a_directory` for the file write): if the multi-thread
run shows another code or a `(status, code)` pair the `match` does not list, report it to the
coordinator with the panic text; do not turn the check back into a status-only assert.

- [ ] **Step 3: Commit**

```bash
git add crates/mindmount-server/tests/it/concurrency.rs crates/mindmount-server/tests/it/tenancy.rs
git commit -m "test(server): run the in-process race tests on a multi-thread runtime

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 20 (S20): the grep prefilter's soundness as a table test

**Files:** `crates/mindmount-server/src/store/search.rs` (`mod tests`, after `refuses_unsafe_prefilters`, line ~996)

**Covers:** R-tests-08 (server part; table test instead of proptest, binding rule 8).

**Interfaces:** none.

`required_literals` is sound only if every text the regex matches contains one of the literals
(the SQL prefilter then never drops a matching file). The existing tests check the literals' shape,
not this property.

- [ ] **Step 1: Write the test**

```rust
    /// `(pattern, case_insensitive, texts the regex matches)`. The prefilter is sound only if
    /// each such text contains one of the required literals.
    const PREFILTER_CASES: [(&str, bool, &[&str]); 5] = [
        ("error: [0-9]+", false, &["error: 0", "x error: 42 y", "error: 9999"]),
        ("foo.*bar", false, &["foobar", "foo and bar", "xxfoo-bar!"]),
        ("(alpha|beta)x", false, &["alphax", "betax", "-betax-"]),
        ("Hello", true, &["hello", "HELLO world", "say HeLlO"]),
        ("needle", false, &["needle", "a needle in"]),
    ];

    #[test]
    fn every_text_the_regex_matches_contains_a_required_literal() {
        for (pattern, case_insensitive, texts) in PREFILTER_CASES {
            let literals = required_literals(pattern, case_insensitive)
                .unwrap_or_else(|| panic!("{pattern} has a prefilter"));
            let regex = RegexBuilder::new(pattern)
                .case_insensitive(case_insensitive)
                .build()
                .unwrap();
            for text in texts {
                assert!(regex.is_match(text), "{pattern} matches {text:?}");
                let haystack = if case_insensitive {
                    text.to_ascii_lowercase()
                } else {
                    (*text).to_owned()
                };
                assert!(
                    literals.iter().any(|literal| haystack.contains(literal.as_str())),
                    "{pattern}: {text:?} contains none of {literals:?}"
                );
            }
        }
    }
```

(`RegexBuilder` is imported by the parent module, `search.rs:11`; `use super::*;` brings it in.)

- [ ] **Step 2: Prove it can fail**

Temporarily, in `PREFILTER_CASES`, change the `"Hello"` row's
`case_insensitive` to `false` while keeping `"HELLO world"` in its texts. Run
`cargo test -p mindmount-server --lib store::search::tests::every_text_the_regex_matches_contains_a_required_literal`.
Expected: FAIL with `Hello matches "hello"` (the case-sensitive regex does not match). Revert.

- [ ] **Step 3: Run**

```bash
cargo test -p mindmount-server --lib store::search::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

- [ ] **Step 4: Commit**

```bash
git add crates/mindmount-server/src/store/search.rs
git commit -m "test(server): table test for the grep prefilter's soundness

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---
### Task 21 (S21): unit tests for the store's pure helpers

**Files:** add a `#[cfg(test)] mod tests` at the end of each of
`crates/mindmount-server/src/store/{edit,listing,moves,acl,resolver,history}.rs` and
`crates/mindmount-server/src/store/batch/{read,write}.rs`

**Covers:** R-server-store-22.

**Interfaces:** none (test modules only). The helpers stay private; a child `tests` module sees them
through `use super::*;`.

These run in milliseconds without Docker, like the existing modules in `preconditions.rs`,
`locking.rs` and `search.rs`.

- [ ] **Step 1: edit.rs (`edited_len`, `apply_edit`)**

```rust
#[cfg(test)]
mod tests {
    use mindmount_proto::error::ErrorCode;
    use mindmount_proto::path::FsPath;

    use super::*;

    fn edit(old: &str, new: &str, replace_all: bool) -> EditRequest {
        EditRequest {
            path: FsPath::parse("/a.md").unwrap(),
            old: old.into(),
            new: new.into(),
            replace_all,
            if_version: None,
        }
    }

    #[test]
    fn edited_len_counts_every_replacement_and_refuses_overflow() {
        assert_eq!(edited_len(10, 2, 3, 5), Some(14));
        assert_eq!(edited_len(10, 2, 3, 0), Some(4));
        assert_eq!(edited_len(usize::MAX, 1, 1, 2), None);
        assert_eq!(edited_len(4, usize::MAX, 2, 1), None);
    }

    #[test]
    fn apply_edit_replaces_one_occurrence_or_all_when_asked() {
        assert_eq!(apply_edit("a b c", &edit("b", "B", false), 100).unwrap(), "a B c");
        assert_eq!(apply_edit("x x", &edit("x", "y", true), 100).unwrap(), "y y");
        assert_eq!(
            apply_edit("aaaa", &edit("a", "bb", true), 8).unwrap(),
            "bbbbbbbb",
            "exactly at the cap"
        );
    }

    #[test]
    fn apply_edit_refusals() {
        let cases = [
            ("old text missing", "abc", edit("z", "y", false), 100, ErrorCode::InvalidRequest),
            ("ambiguous without replace_all", "x x", edit("x", "y", false), 100, ErrorCode::InvalidRequest),
            ("output over the cap", "aaaa", edit("a", "bb", true), 7, ErrorCode::TooLarge),
        ];
        for (case, text, request, max_output_bytes, code) in cases {
            let error = apply_edit(text, &request, max_output_bytes).expect_err(case);
            assert_eq!(error.code, code, "{case}");
        }
    }
}
```

- [ ] **Step 2: listing.rs (`displaced_folder_candidates`)**

```rust
#[cfg(test)]
mod tests {
    use super::*;

    fn walked(names: &[&str]) -> Vec<ListedChild> {
        names
            .iter()
            .map(|name| ListedChild {
                name: (*name).to_owned(),
                explicit_kind: Some(NodeKind::File),
            })
            .collect()
    }

    #[test]
    fn candidates_are_prefixes_followed_by_a_byte_below_slash() {
        let names = walked(&["notes-old.md", "notes.md", "a b.md", "zeta"]);
        assert_eq!(
            displaced_folder_candidates(&names, None),
            ["a", "a b", "notes", "notes-old"]
        );
    }

    #[test]
    fn walked_names_and_names_up_to_the_cursor_are_not_candidates() {
        assert!(displaced_folder_candidates(&walked(&["notes", "notes.md"]), None).is_empty());
        let names = walked(&["notes-old.md", "notes.md", "a b.md"]);
        assert_eq!(
            displaced_folder_candidates(&names, Some("notes")),
            ["notes-old"]
        );
    }
}
```

- [ ] **Step 3: batch/read.rs (`walk_start`) and batch/write.rs (`first_nesting_ancestor`)**

batch/read.rs:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    #[test]
    fn walk_start_moves_the_cursor_onto_the_physical_prefix() {
        let (prefix, physical) = (p("/link"), p("/target"));
        assert_eq!(
            walk_start(None, &prefix, &physical).unwrap(),
            physical.descendant_bounds().0
        );
        assert_eq!(
            walk_start(Some("/link/b/c.md"), &prefix, &physical).unwrap(),
            "/target/b/c.md"
        );
    }

    #[test]
    fn walk_start_refuses_a_cursor_that_is_not_below_the_prefix() {
        let (prefix, physical) = (p("/link"), p("/target"));
        for (cursor, code) in [
            ("/link", ErrorCode::InvalidRequest),
            ("/other/x", ErrorCode::InvalidRequest),
            ("/linked/x", ErrorCode::InvalidRequest),
            ("no-leading-slash", ErrorCode::InvalidPath),
        ] {
            let error = walk_start(Some(cursor), &prefix, &physical).unwrap_err();
            assert_eq!(error.code, code, "{cursor}");
        }
    }
}
```

batch/write.rs:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_nesting_ancestor_is_the_lowest_index_above_another_path() {
        let cases: [(&[&str], Option<usize>); 4] = [
            (&["/a.md", "/b.md"], None),
            (&["/a/b.md", "/a"], Some(1)),
            (&["/x", "/a", "/a/b/c.md"], Some(1)),
            (&["/ab.md", "/a"], None),
        ];
        for (raw, expected) in cases {
            let paths: Vec<FsPath> = raw.iter().map(|path| FsPath::parse(path).unwrap()).collect();
            assert_eq!(first_nesting_ancestor(paths.iter()), expected, "{raw:?}");
        }
    }
}
```

- [ ] **Step 4: moves.rs (`check_rebased_lengths`) and acl.rs (`validate_entries`)**

moves.rs:

```rust
#[cfg(test)]
mod tests {
    use mindmount_proto::error::ErrorCode;

    use super::*;

    fn row(path: String) -> SubtreeRow {
        SubtreeRow {
            id: Uuid::nil(),
            path,
            kind: NodeKind::File,
            acl_node_id: Uuid::nil(),
            content_sha256: None,
            size_bytes: None,
        }
    }

    #[test]
    fn a_rebase_may_reach_the_path_limit_but_not_pass_it() {
        // "/s" -> "/dd" adds one byte to every moved path.
        let (source, destination) = (FsPath::parse("/s").unwrap(), FsPath::parse("/dd").unwrap());
        let at_limit = row(format!("/s/{}", "x".repeat(MAX_PATH_BYTES - 4)));
        let over = row(format!("/s/{}", "x".repeat(MAX_PATH_BYTES - 3)));
        assert!(check_rebased_lengths(&[], &source, &destination).is_ok());
        assert!(check_rebased_lengths(&[at_limit], &source, &destination).is_ok());
        let error = check_rebased_lengths(&[over], &source, &destination).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidPath);
    }
}
```

acl.rs:

```rust
#[cfg(test)]
mod tests {
    use mindmount_proto::error::ErrorCode;

    use super::*;

    fn entry(principal_type: PrincipalType, id: &str, can_read: bool, can_write: bool) -> AclEntry {
        AclEntry {
            principal_type,
            principal_id: id.to_owned(),
            can_read,
            can_write,
        }
    }

    fn reader(id: &str) -> AclEntry {
        entry(PrincipalType::User, id, true, false)
    }

    #[test]
    fn validate_entries_refusals() {
        let cases = [
            ("empty id", vec![reader("")], ErrorCode::InvalidRequest),
            (
                "id over the limit",
                vec![reader(&"p".repeat(MAX_PRINCIPAL_ID_BYTES + 1))],
                ErrorCode::InvalidRequest,
            ),
            ("NUL in the id", vec![reader("a\0b")], ErrorCode::InvalidRequest),
            (
                "write without read",
                vec![entry(PrincipalType::User, "a", false, true)],
                ErrorCode::InvalidRequest,
            ),
            (
                "a tenant entry other than *",
                vec![entry(PrincipalType::Tenant, "a", true, false)],
                ErrorCode::InvalidRequest,
            ),
            ("a duplicate", vec![reader("a"), reader("a")], ErrorCode::InvalidRequest),
            (
                "too many",
                (0..=MAX_ACL_ENTRIES).map(|i| reader(&i.to_string())).collect(),
                ErrorCode::TooLarge,
            ),
        ];
        for (case, entries, code) in cases {
            assert_eq!(validate_entries(&entries).unwrap_err().code, code, "{case}");
        }
    }

    #[test]
    fn validate_entries_accepts_the_limits() {
        let at_limit: Vec<AclEntry> = (0..MAX_ACL_ENTRIES).map(|i| reader(&i.to_string())).collect();
        assert!(validate_entries(&at_limit).is_ok());
        let longest_id = reader(&"p".repeat(MAX_PRINCIPAL_ID_BYTES));
        let everyone = entry(PrincipalType::Tenant, TENANT_PRINCIPAL_ID, true, true);
        assert!(validate_entries(&[longest_id, everyone]).is_ok());
    }
}
```

- [ ] **Step 5: resolver.rs (`evaluate_chain`)**

```rust
#[cfg(test)]
mod tests {
    use mindmount_proto::error::ErrorCode;
    use chrono::Utc;

    use super::*;
    use crate::store::node::LinkTarget;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn node(path: &str, kind: NodeKind, carrier: Uuid, snapshots: SnapshotPolicy) -> NodeRow {
        NodeRow {
            id: Uuid::new_v4(),
            path: path.to_owned(),
            kind,
            target_id: None,
            target: None,
            traverse: None,
            acl_node_id: carrier,
            external_key: None,
            blob_sha256: None,
            content_sha256: None,
            size_bytes: None,
            media_type: None,
            version: 1,
            snapshots,
            metadata: serde_json::Value::Null,
            created_by: "t".into(),
            modified_by: "t".into(),
            created_at: Utc::now(),
            modified_at: Utc::now(),
        }
    }

    fn rows(nodes: Vec<NodeRow>) -> HashMap<String, NodeRow> {
        nodes.into_iter().map(|node| (node.path.clone(), node)).collect()
    }

    fn evaluate(path: &str, rows: &HashMap<String, NodeRow>, follow_final: FollowFinal) -> AppResult<ChainOutcome> {
        evaluate_chain(&p(path), &p(path), &[], rows, follow_final)
    }

    #[test]
    fn a_file_on_the_way_is_not_a_directory_obstructed_by_that_file() {
        let root = Uuid::new_v4();
        let rows = rows(vec![
            node("/", NodeKind::Dir, root, SnapshotPolicy::Inherit),
            node("/f.md", NodeKind::File, root, SnapshotPolicy::Inherit),
        ]);
        let Err(error) = evaluate("/f.md/x", &rows, FollowFinal::Yes) else {
            panic!("a file ancestor is refused");
        };
        assert_eq!(error.code, ErrorCode::NotADirectory);
        assert_eq!(error.obstruction.unwrap().path, p("/f.md"));
    }

    #[test]
    fn links_are_followed_on_the_way_and_at_the_end_only_when_asked() {
        let root = Uuid::new_v4();
        let mut link = node("/l", NodeKind::Link, root, SnapshotPolicy::Inherit);
        link.target = Some(LinkTarget {
            path: p("/t"),
            carrier: root,
            kind: NodeKind::Dir,
        });
        let rows = rows(vec![node("/", NodeKind::Dir, root, SnapshotPolicy::Inherit), link]);

        let Ok(ChainOutcome::Follow { link, target }) = evaluate("/l/x", &rows, FollowFinal::No) else {
            panic!("a link on the way is followed");
        };
        assert_eq!((link.link_path, target), (p("/l"), p("/t")));
        assert!(matches!(evaluate("/l", &rows, FollowFinal::Yes), Ok(ChainOutcome::Follow { .. })));
        assert!(matches!(evaluate("/l", &rows, FollowFinal::No), Ok(ChainOutcome::Done { .. })));
    }

    #[test]
    fn the_nearest_carrier_and_the_nearest_set_snapshot_policy_win() {
        let (root, team) = (Uuid::new_v4(), Uuid::new_v4());
        let rows = rows(vec![
            node("/", NodeKind::Dir, root, SnapshotPolicy::Inherit),
            node("/team", NodeKind::Dir, team, SnapshotPolicy::On),
            node("/team/raw", NodeKind::Dir, team, SnapshotPolicy::Off),
        ]);
        let Ok(ChainOutcome::Done { carrier_id, snapshots }) = evaluate("/team/a/b.md", &rows, FollowFinal::Yes) else {
            panic!("no link, no file: done");
        };
        assert_eq!((carrier_id, snapshots), (team, true));
        let Ok(ChainOutcome::Done { snapshots, .. }) = evaluate("/team/raw/c.md", &rows, FollowFinal::Yes) else {
            panic!("no link, no file: done");
        };
        assert!(!snapshots, "the nearest set policy is Off");
    }
}
```

- [ ] **Step 6: history.rs (`visible_entry`)**

```rust
#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::auth::Scopes;

    fn alice() -> Caller {
        Caller {
            tenant: "t".into(),
            principal: "alice".into(),
            groups: Vec::new(),
            scopes: Scopes::parse("fs:read"),
            paths: None,
            root: false,
        }
    }

    /// A move from `/team/x.md` (carrier `team`) to `/pub/x.md` (carrier `public`).
    fn move_row(public: Uuid, team: Uuid) -> ChangeRow {
        ChangeRow {
            id: 1,
            operation_id: Uuid::nil(),
            node_id: Uuid::nil(),
            op: ChangeOp::Move,
            path: "/pub/x.md".into(),
            old_path: Some("/team/x.md".into()),
            acl_node_id: public,
            old_acl_node_id: Some(team),
            current_acl: None,
            content_sha256: None,
            size_bytes: None,
            actor: "w".into(),
            context: Some(json!({"note": "from /team"})),
            created_at: Utc::now(),
            has_snapshot: false,
        }
    }

    #[test]
    fn a_hidden_side_is_redacted_with_the_context() {
        let (public, team) = (Uuid::new_v4(), Uuid::new_v4());
        let pub_path = FsPath::parse("/pub").unwrap();
        let scope = Scope { path: &pub_path, recursive: true };
        let entry = visible_entry(&alice(), Some(&[public][..]), &scope, move_row(public, team))
            .unwrap()
            .expect("the shown side is in scope");
        assert!(entry.redacted);
        assert_eq!(entry.path, Some(FsPath::parse("/pub/x.md").unwrap()));
        assert_eq!(entry.old_path, None);
        assert_eq!(entry.context, None);
    }

    #[test]
    fn a_row_matched_only_by_its_hidden_side_is_not_returned() {
        let (public, team) = (Uuid::new_v4(), Uuid::new_v4());
        let team_path = FsPath::parse("/team").unwrap();
        let scope = Scope { path: &team_path, recursive: true };
        let entry =
            visible_entry(&alice(), Some(&[public][..]), &scope, move_row(public, team)).unwrap();
        assert!(entry.is_none());
    }

    #[test]
    fn a_caller_who_reads_both_sides_sees_the_whole_row() {
        let (public, team) = (Uuid::new_v4(), Uuid::new_v4());
        let team_path = FsPath::parse("/team").unwrap();
        let scope = Scope { path: &team_path, recursive: true };
        let entry = visible_entry(&Caller::root("t".into()), None, &scope, move_row(public, team))
            .unwrap()
            .expect("the old side is in scope");
        assert!(!entry.redacted);
        assert_eq!(entry.old_path, Some(FsPath::parse("/team/x.md").unwrap()));
        assert_eq!(entry.context, Some(json!({"note": "from /team"})));
    }
}
```

- [ ] **Step 7: Prove one test per file can fail**

For each file, temporarily flip one expected value and run its module, expect FAIL, revert:
edit.rs `Some(14)` to `Some(13)`; listing.rs drop `"a b"` from the expected list; batch/read.rs
`"/target/b/c.md"` to `"/link/b/c.md"`; batch/write.rs `Some(1)` (second case) to `Some(0)`;
moves.rs `MAX_PATH_BYTES - 4` to `MAX_PATH_BYTES - 3` in `at_limit`; acl.rs `ErrorCode::TooLarge` to
`ErrorCode::InvalidRequest`; resolver.rs `(team, true)` to `(root, true)`; history.rs
`assert!(entry.redacted)` to `assert!(!entry.redacted)`.

```bash
cargo test -p mindmount-server --lib store::
```

Expected each time: exactly the flipped test FAILs.

- [ ] **Step 8: Run**

```bash
cargo test -p mindmount-server --lib store::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: PASS.

- [ ] **Step 9: Commit**

```bash
git add crates/mindmount-server/src/store/edit.rs crates/mindmount-server/src/store/listing.rs crates/mindmount-server/src/store/moves.rs crates/mindmount-server/src/store/acl.rs crates/mindmount-server/src/store/resolver.rs crates/mindmount-server/src/store/history.rs crates/mindmount-server/src/store/batch/read.rs crates/mindmount-server/src/store/batch/write.rs
git commit -m "test(server): unit tests for the store's pure helpers

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---
### Task 22 (S22): the PUT concealment case lives in `concealment.rs` only, over every route

**Files:**
- Modify: `crates/mindmount-server/tests/it/files_write.rs` (delete `structural_errors_outside_the_token_paths_are_not_revealed`, lines 433-455 at `ec1aacb`, and `structural_errors_do_not_reveal_unreadable_files`, lines 90-106)
- Modify: `crates/mindmount-server/tests/it/concealment.rs` (`a_file_behind_a_readable_link_outside_the_token_paths_answers_like_nothing_there`, `a_hidden_file_in_the_way_answers_not_found`)

**Covers:** ST-T03 (widened: the evidence's "narrowed" action deleted only the restricted half of
`files_write.rs:427-449`; this task moves both halves into `concealment.rs` and also deletes
`files_write.rs:90-106`, which the evidence kept "unless the second fixture replaces it" — the
`/secret.md` fixture of Step 3 does).

Covering tests for the two deleted files_write.rs tests:

| Deleted | Covered by |
|---|---|
| `structural_errors_outside_the_token_paths_are_not_revealed`, restricted half (PUT with paths `["/me"]` is `forbidden`) | `concealment.rs::a_file_behind_a_readable_link_outside_the_token_paths_answers_like_nothing_there` (same fixture; every route incl. PUT; body equal to a missing path's) |
| the same test, unrestricted half (PUT without paths is `not_a_directory`) | the control added in Step 2 to that concealment test (every route) |
| `structural_errors_do_not_reveal_unreadable_files` (carrier on the file; PUT `/secret.md/x.md` is `not_found` for alice, `not_a_directory` for bob) | `concealment.rs::a_hidden_file_in_the_way_answers_not_found`, `/secret.md` fixture of Step 3 (every route incl. PUT) |

**Interfaces:**
- Consumes: concealment.rs `assert_refused_on`, `assert_hidden`, `assert_refused_like` (Task S17), `READ_WRITE_SCOPES` (S3), `TestApp::with_token` (S6), `Actor::seed_text` (S6).

- [ ] **Step 1: Count the tests before**

`cargo test -p mindmount-server --test it 2>&1 | grep "test result"` — note N.

- [ ] **Step 2: Move the unrestricted control into concealment.rs**

At the end of `a_file_behind_a_readable_link_outside_the_token_paths_answers_like_nothing_there`
(after its C1 loop from Task S17), add:

```rust
    // Control: the path really is obstructed. Without the paths restriction the readable file
    // in the way is reported.
    let unrestricted = issuer.token(&app.tenant, "alice", READ_WRITE_SCOPES, None);
    let unrestricted = app.with_token(&unrestricted);
    for route in ALL_ROUTES {
        let visible = status_as(&unrestricted, route, "/me/l/f.md/x").await;
        assert_refused_on(route, visible, 409, ErrorCode::NotADirectory).await;
    }
```

- [ ] **Step 3: Run the hidden-file test over every route, with the file's own carrier as a second fixture**

Replace `a_hidden_file_in_the_way_answers_not_found` with:

```rust
/// A file alice cannot read obstructs the path below it, hidden by its folder's carrier
/// (`/vault`) or by its own (`/secret.md`). The resolver reports `not_a_directory` with an
/// obstruction; the concealment middleware turns it into the answer for a missing path, while
/// bob, who can read the file, gets the structural error.
#[tokio::test]
async fn a_hidden_file_in_the_way_answers_not_found() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/vault/s.md", "x").await;
    app.db_make_carrier("/vault", &[("user", "bob", true, true)])
        .await;
    app.root().seed_text("/secret.md", "x").await;
    app.db_make_carrier("/secret.md", &[("user", "bob", true, true)])
        .await;

    for blocked in ["/vault/s.md/x", "/secret.md/x"] {
        for route in ALL_ROUTES {
            assert_hidden(&app.user("alice"), route, blocked).await;
            let visible = status_as(&app.user("bob"), route, blocked).await;
            assert_refused_on(route, visible, 409, ErrorCode::NotADirectory).await;
        }
    }
}
```

- [ ] **Step 4: Delete the two files_write.rs copies**

- `structural_errors_outside_the_token_paths_are_not_revealed`: the restricted half is
  `a_file_behind_a_readable_link_outside_the_token_paths_answers_like_nothing_there` (same fixture:
  `/shared/f.md`, link `/me/l`, token paths `["/me"]`; that test runs every route including PUT and
  compares the body with a missing path's); the unrestricted half is the control added in Step 2.
- `structural_errors_do_not_reveal_unreadable_files` (carrier on the file, PUT `/secret.md/x.md`):
  covered by the `/secret.md` fixture of Step 3 on every route, PUT included, with `not_found` for
  alice and `not_a_directory` for bob.

`link_to_shared_file` in files_write.rs stays (used by
`structural_errors_through_an_unreadable_link_are_not_revealed`).

- [ ] **Step 5: Prove the new cases can fail**

Temporarily change Step 3's `ErrorCode::NotADirectory` to `ErrorCode::IsADirectory`, run
`cargo test -p mindmount-server --test it concealment::a_hidden_file_in_the_way_answers_not_found`,
expect FAIL with `left: NotADirectory`. Revert. Temporarily drop the `db_make_carrier("/secret.md", ..)`
line, run the same test, expect FAIL in `assert_hidden` for `/secret.md/x` (alice now gets 409).
Restore it.

- [ ] **Step 6: Run**

```bash
cargo test -p mindmount-server --test it 2>&1 | grep "test result"
cargo test -p mindmount-server --test it -- concealment:: files_write::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: passed count N - 2; the two modules PASS.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-server/tests/it/concealment.rs crates/mindmount-server/tests/it/files_write.rs
git commit -m "test(server): PUT concealment cases live in the concealment table, over every route

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 23 (S23): one test for links to unreadable anchors

**Files:**
- Modify: `crates/mindmount-server/tests/it/links.rs:3,450-479` (two tests become one)
- Modify: `crates/mindmount-server/tests/it/tree.rs:4,162-208` (delete the copy)

**Covers:** ST-T04.

**Interfaces:**
- Consumes: links.rs `links_to_unreadable_anchors`, `list_paths`, `lookup_paths`; `Actor::stat` (S6); `common::assert_refused` (S11).

- [ ] **Step 1: Count the tests before** — `cargo test -p mindmount-server --test it 2>&1 | grep "test result"`, note N.

- [ ] **Step 2: Write the combined test**

In links.rs, replace `stat_shows_a_link_to_a_folder_visible_only_through_its_content` and
`stat_list_and_lookup_agree_on_links_to_unreadable_anchors` with:

```rust
/// `/team` is readable to alice only through `/team/shared`, `/vault` not at all. Stat, list,
/// tree and lookup all show the link to the first and hide the link to the second.
#[tokio::test]
async fn stat_list_tree_and_lookup_agree_on_links_to_unreadable_anchors() {
    let app = TestApp::spawn().await;
    let ids = links_to_unreadable_anchors(&app).await;
    let alice = app.user("alice");

    let shown: EntryMeta = alice.stat("/pub/team").await.json().await.unwrap();
    assert_eq!(shown.kind, NodeKind::Link);
    assert!(
        !shown.can_write,
        "nothing about the target's own node is shown"
    );
    common::assert_refused(alice.stat("/pub/vault").await, 404, ErrorCode::NotFound).await;
    assert_eq!(list_paths(&alice, "/pub").await, ["/pub/team"]);

    let walked: TreeResponse = alice
        .request(Method::GET, "/v1/tree")
        .query(&[("path", "/pub"), ("depth", "3")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let walked_paths: Vec<&str> = walked.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(
        walked_paths,
        ["/pub/team", "/pub/team/shared", "/pub/team/shared/f.md"]
    );
    assert_eq!(walked.entries[0].kind, NodeKind::Link);

    assert_eq!(lookup_paths(&alice, ids.clone()).await, ["/pub/team"]);
    assert_eq!(
        lookup_paths(&app.root(), ids).await,
        ["/pub/team", "/pub/vault"]
    );
}
```

links.rs line 3 becomes
`use mindmount_proto::api::{CreateLinkRequest, LookupRequest, LookupResponse, TreeResponse};`.

- [ ] **Step 3: Delete the tree.rs copy**

Delete `stat_list_and_tree_agree_on_a_link_to_an_unreadable_anchor` (tree.rs:162-208, with its doc
comment). Covering test: the new links.rs test above (same fixture line for line: carriers on
`/team`, `/team/shared`, `/vault`, `/pub`, links `/pub/team` and `/pub/vault`; same stat, list and
tree-walk asserts). tree.rs line 4 becomes `use mindmount_proto::types::NodeKind;`.

- [ ] **Step 4: Prove the walk check can fail**

Temporarily remove `"/pub/team/shared/f.md"` from the expected walk, run
`cargo test -p mindmount-server --test it links::stat_list_tree_and_lookup_agree_on_links_to_unreadable_anchors`,
expect FAIL showing the three walked paths. Revert.

- [ ] **Step 5: Run**

```bash
cargo test -p mindmount-server --test it 2>&1 | grep "test result"
cargo test -p mindmount-server --test it -- links:: tree::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: passed count N - 2.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/tests/it/links.rs crates/mindmount-server/tests/it/tree.rs
git commit -m "test(server): one test for stat, list, tree and lookup of links to unreadable anchors

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 24 (S24): the browse token-paths test goes over HTTP

**Files:** `crates/mindmount-server/tests/it/browse.rs:5-10` (imports), `:293-322` (test)

**Covers:** ST-T11.

**Interfaces:**
- Consumes: `TestApp::spawn_jwt`, `JwtIssuer::admin_token` (S1/S2), `TestApp::with_token`, `Actor::seed_text` (S6); browse.rs `list`, `names`, `link_folder` (S5).

- [ ] **Step 1: Rewrite the test**

Replace `links_to_targets_outside_the_token_paths_are_not_listed` with:

```rust
#[tokio::test]
async fn links_to_targets_outside_the_token_paths_are_not_listed() {
    let (app, issuer) = TestApp::spawn_jwt().await;
    let admin = app.with_token(&issuer.admin_token(&app.tenant));
    admin.seed_text("/me/target/a.md", "x").await;
    admin.seed_text("/projects/p1/t.md", "x").await;
    link_folder(&app, "/me/in", "/me/target").await;
    link_folder(&app, "/me/out", "/projects/p1").await;

    let reader = issuer.token(&app.tenant, "alice", "fs:read", Some(&["/me"]));
    let listing = list(&app.with_token(&reader), "/me", None, 100).await;
    assert_eq!(names(&listing), vec!["in", "target"]);
}
```

The data is set up with a JWT admin token: the open-mode `root()` does not authenticate in JWT mode.

- [ ] **Step 2: Drop the handler-level imports**

Delete browse.rs lines 5-10:

```rust
use mindmount_proto::wire::ListQuery;
use mindmount_server::api::browse;
use mindmount_server::api::extract::{ReadScope, Tenant};
use mindmount_server::auth::{Caller, Scopes};
use axum::Json;
use axum::extract::{Query, State};
```

(`FsPath` stays: line 131 uses it.)

- [ ] **Step 3: Prove it can fail**

Temporarily change the token's paths to `None`, run
`cargo test -p mindmount-server --test it browse::links_to_targets_outside_the_token_paths_are_not_listed`,
expect FAIL with `left: ["in", "out", "target"]`. Restore `Some(&["/me"])`.

- [ ] **Step 4: Run**

```bash
cargo test -p mindmount-server --test it browse::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-server/tests/it/browse.rs
git commit -m "test(server): the browse token-paths test goes through HTTP and the auth layer

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 25 (S25): split two grab-bag tests

**Files:**
- Modify: `crates/mindmount-server/tests/it/moves.rs:108-133` (`rejects_bad_moves`)
- Modify: `crates/mindmount-server/tests/it/history.rs:793-893` (`snapshots_outside_the_token_paths_are_unreachable_even_for_admin`)

**Covers:** R-tests-07 (server sites `moves.rs:110` and `history.rs:795`).

**Interfaces:**
- Consumes: `common::assert_refused` (S11); history.rs `jwt_app`, `kept_anchor_as`, `versions`, `versions_at`, `restore`, `snapshot_url`; `TestApp::with_token`, `Actor::seed_text` (S6); `OUTSIDE_PATHS` import (S15).
- Produces: history.rs `struct FencedSnapshots`, `async fn fenced_snapshots() -> FencedSnapshots`.

- [ ] **Step 1: Count the tests before** — note N.

- [ ] **Step 2: moves.rs — a case table and a separate overwrite test**

Replace `rejects_bad_moves` (after Tasks S16 and S18) with:

```rust
#[tokio::test]
async fn rejects_bad_moves() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a/x.md", "x").await;
    app.root().seed_text("/b.md", "x").await;
    app.root().seed_text("/c.md", "y").await;
    let cases = [
        ("into itself", "/a", "/a/inside", false, 400, ErrorCode::InvalidRequest),
        ("onto itself", "/b.md", "/b.md", true, 400, ErrorCode::InvalidRequest),
        ("the root", "/", "/z", false, 400, ErrorCode::InvalidRequest),
        ("onto a file without overwrite", "/b.md", "/c.md", false, 409, ErrorCode::AlreadyExists),
        ("overwrite is file onto file only", "/a", "/c.md", true, 409, ErrorCode::AlreadyExists),
        ("a folder is never overwritten", "/c.md", "/a", true, 409, ErrorCode::AlreadyExists),
        ("a missing source", "/missing", "/z", false, 404, ErrorCode::NotFound),
    ];
    for (case, from, to, overwrite, status, code) in cases {
        let response = mv(&app, from, to, overwrite).await;
        let actual = response.status().as_u16();
        let error: ApiError = response.json().await.unwrap();
        assert_eq!((actual, error.code), (status, code), "{case}: {}", error.message);
    }
    assert_eq!(text(&app.root(), "/b.md").await, "x", "nothing moved");
    assert_eq!(text(&app.root(), "/c.md").await, "y", "nothing moved");
}

#[tokio::test]
async fn an_overwriting_move_replaces_the_file() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/b.md", "x").await;
    app.root().seed_text("/c.md", "y").await;
    assert_eq!(mv(&app, "/b.md", "/c.md", true).await.status(), 200);
    assert_eq!(text(&app.root(), "/c.md").await, "x");
    common::assert_refused(app.root().get_file("/b.md").await, 404, ErrorCode::NotFound).await;
    assert_carrier_invariant(&app).await;
}
```

moves.rs imports: `use mindmount_proto::error::{ApiError, ErrorCode};` (S16 added `ErrorCode`).
The case table keeps the description as the assert message, as `scopes.rs` and `concealment.rs` do;
this is why it reads the body itself rather than calling `assert_refused`, which takes no message.

- [ ] **Step 3: history.rs — a shared fixture and two tests**

Replace `snapshots_outside_the_token_paths_are_unreachable_even_for_admin` (lines 793-893 at
`ec1aacb`, as changed by Tasks S7 and S15) with:

```rust
/// A snapshots anchor at `/kept` with `/kept/outside/live.md` and the deleted
/// `/kept/outside/gone.md`, both written by an unrestricted admin, and `/kept/allowed/own.md`
/// written with `fenced`, an admin token restricted to `/kept/allowed`.
struct FencedSnapshots {
    app: TestApp,
    fenced: String,
    /// `(node id, first change id)` of the live and of the gone file.
    outside: [(uuid::Uuid, i64); 2],
}

async fn fenced_snapshots() -> FencedSnapshots {
    let (app, jwt, full) = jwt_app().await;
    let fenced = jwt.token(&app.tenant, "agent", ADMIN_SCOPES, Some(&["/kept/allowed"]));
    kept_anchor_as(&app, &full).await;
    let admin = app.with_token(&full);
    let live = admin.seed_text("/kept/outside/live.md", "live secret").await;
    let gone = admin.seed_text("/kept/outside/gone.md", "gone secret").await;
    app.with_token(&fenced)
        .seed_text("/kept/allowed/own.md", "mine")
        .await;
    let mut outside = [(uuid::Uuid::nil(), 0); 2];
    for (slot, entry) in outside.iter_mut().zip([&live, &gone]) {
        let node_id = entry.node_id.unwrap();
        let first: VersionsResponse = versions(app.with_token(&full), &[("node_id", node_id.to_string())])
            .await
            .json()
            .await
            .unwrap();
        *slot = (node_id, first.versions[0].change_id);
    }
    assert_eq!(
        admin.delete_file("/kept/outside/gone.md").await.status(),
        204
    );
    FencedSnapshots { app, fenced, outside }
}

#[tokio::test]
async fn snapshots_outside_the_token_paths_are_unreachable_even_for_admin() {
    let FencedSnapshots { app, fenced, outside } = fenced_snapshots().await;
    let agent = || app.with_token(&fenced);
    for (node_id, change_id) in outside {
        let listed = versions(agent(), &[("node_id", node_id.to_string())]).await;
        common::assert_refused(listed, 404, ErrorCode::NotFound).await;
        let body = RestoreRequest {
            change_id,
            path: Some(p("/kept/allowed/copy.md")),
            if_version: None,
        };
        common::assert_refused(restore(agent(), &body).await, 404, ErrorCode::NotFound).await;
    }
    let (_, live_change) = outside[0];
    let read = agent()
        .request(
            Method::GET,
            &snapshot_url("/kept/outside/live.md", live_change),
        )
        .send()
        .await
        .unwrap();
    let refused = common::assert_refused(read, 403, ErrorCode::Forbidden).await;
    assert_eq!(refused.message, OUTSIDE_PATHS);
}

#[tokio::test]
async fn a_fenced_admin_restores_its_own_snapshots() {
    let FencedSnapshots { app, fenced, .. } = fenced_snapshots().await;
    let agent = || app.with_token(&fenced);
    let own = versions_at(agent(), "/kept/allowed/own.md").await;
    let body = RestoreRequest {
        change_id: own.versions[0].change_id,
        path: Some(p("/kept/allowed/copy.md")),
        if_version: None,
    };
    assert_eq!(restore(agent(), &body).await.status(), 200);
}
```

`versions(actor: Actor<'_>, query: &[(&str, String)])`, `versions_at(actor: Actor<'_>, path)` and
`restore(actor: Actor<'_>, body)` take the actor by value (history.rs:551-573), hence the `agent()`
closure.

- [ ] **Step 4: Prove the split tests can fail**

Temporarily change the expected restore status in `a_fenced_admin_restores_its_own_snapshots` to
`404`, run `cargo test -p mindmount-server --test it history::a_fenced_admin_restores_its_own_snapshots`,
expect FAIL `left: 200`. Revert. Temporarily change the `"onto itself"` row's code to
`ErrorCode::AlreadyExists`, run `cargo test -p mindmount-server --test it moves::rejects_bad_moves`,
expect FAIL naming `onto itself`. Revert.

- [ ] **Step 5: Run**

```bash
cargo test -p mindmount-server --test it 2>&1 | grep "test result"
cargo test -p mindmount-server --test it -- moves:: history::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

Expected: passed count N + 2 (one new test in each module).

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/tests/it/moves.rs crates/mindmount-server/tests/it/history.rs
git commit -m "test(server): split two grab-bag tests into one behaviour each

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 26 (M1): Gate `RecordingNotifier` behind `test-seams`

**Files:**
- Modify: `crates/mindmount-mount/src/notify.rs:1-35`

**Covers:** R-mount-rest-09

**Interfaces:**
- Consumes: the existing `test-seams` feature (`crates/mindmount-mount/Cargo.toml`, enabled for the crate's own tests through the self dev-dependency).
- Produces: `mindmount_mount::notify::RecordingNotifier` exists only under `#[cfg(any(test, feature = "test-seams"))]`. Production code change: a cfg gate only, no behaviour change. It mirrors the gates in `src/remote.rs:217-305`.

Users of `RecordingNotifier` today (all test code): `tests/common/mod.rs:12,50,100,264`, `src/core/mod.rs:496`, `src/core/prefetcher.rs:314`, `src/core/dir.rs:260`. The CLI does not use it.

- [ ] **Step 1: Replace the whole file `crates/mindmount-mount/src/notify.rs` with:**

```rust
#[cfg(any(test, feature = "test-seams"))]
use std::sync::Mutex;

use crate::attr::Ino;

/// Tells the kernel to drop what it cached. The adapter implements it over `fuser::Notifier`.
/// `inval_inode` drops *attributes only* (FUSE offset -1), which is safe to call while a
/// request for the same inode is in flight; cached pages are dropped by opening the file
/// without `FOPEN_KEEP_CACHE` (the kernel invalidates them on open).
pub trait KernelNotifier: Send + Sync {
    fn inval_inode(&self, ino: Ino);
}

pub struct NoopNotifier;

impl KernelNotifier for NoopNotifier {
    fn inval_inode(&self, _ino: Ino) {}
}

/// Test notifier: remembers every call.
#[cfg(any(test, feature = "test-seams"))]
#[derive(Default)]
pub struct RecordingNotifier {
    inodes: Mutex<Vec<Ino>>,
}

#[cfg(any(test, feature = "test-seams"))]
impl RecordingNotifier {
    pub fn invalidated_inodes(&self) -> Vec<Ino> {
        self.inodes.lock().unwrap().clone()
    }
}

#[cfg(any(test, feature = "test-seams"))]
impl KernelNotifier for RecordingNotifier {
    fn inval_inode(&self, ino: Ino) {
        self.inodes.lock().unwrap().push(ino);
    }
}
```

- [ ] **Step 2: The production build has no unused import.** Run `cargo clippy -p mindmount-mount --lib -- -D warnings`. A `--lib` build without tests does not enable `test-seams`, so this checks the gated `Mutex` import. Expected: no warnings.

- [ ] **Step 3: The tests still build and pass.** Run `cargo test -p mindmount-mount --lib` (expect all pass), then `cargo test -p mindmount-mount --test it read_small::` (it uses `h.notifier.invalidated_inodes()`; expect all pass).

- [ ] **Step 4: Run the checks:** `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `docker/dev/linux-check.sh` (it also clippies the workspace with `--features mindmount-cli/mount`). Expected: all clean.

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-mount/src/notify.rs
git commit -m "test(mount): gate RecordingNotifier behind test-seams

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 27 (M2): Move the `core/dir.rs` container tests into `tests/it/dirs.rs`

**Files:**
- Modify: `crates/mindmount-mount/src/core/dir.rs:252-416` (delete the `#[cfg(test)] mod tests`)
- Modify: `crates/mindmount-mount/tests/it/dirs.rs` (imports at `:1-6`, rename at `:9`, five tests appended)

**Covers:** M-D01, plus the one mount case of R-tests-07 (the name of `dirs.rs:9`)

**Interfaces:**
- Consumes: `Harness::{new, put, ino, names_in, counts}`, `common::write_mode` (`tests/common/mod.rs`); public `MountCore::{opendir, readdir, readdir_each, releasedir, mkdir, create, request_counts}`.
- Produces: no new helpers. After this task no `src` test starts a `TestServer`, so `cargo test -p mindmount-mount --lib` needs no Docker.

Decisions for the six tests:

| `src/core/dir.rs` test | Decision |
|---|---|
| `local_names_sort_in_among_server_names` (`:310`) | Rewritten: `add_local(.., PendingCreate)` becomes `core.create(..)` with no flush. |
| `a_server_name_wins_over_a_local_entry_of_the_same_name` (`:325`) | Rewritten with a **local folder** (`core.mkdir`) as the local entry, not a pending create. Reason: `core.create` installs a live write state, and `attr_of` → `show_unsaved_write` (`src/core/mod.rs:396-404`) then reports the buffer's size (0) for that inode even when the server's record wins. So the original's "size 3, not the empty local one" cannot be observed through a create. The raw `add_local` in the original had no write state, and neither does a `mkdir` folder. The rule under test (`merge_local_children` skips a name the server listed, `dir.rs:225-238`) is the same. |
| `a_local_folder_lists_only_local_children_without_asking_the_server` (`:344`) | Rewritten: `add_local(.., LocalFolder)` becomes `core.mkdir`, `add_local(.., PendingCreate)` becomes `core.create`. |
| `the_hidden_status_folder_gets_no_inode` (`:368`) | **Dropped**, no seam. The only way a listing gives `/.mindmount` an inode is `record_meta` → `attr_of` → `ino_for`, and both listing paths call it only after the `is_status_folder` skip (`dir.rs:137`, `:158`). `links_are_symlinks_and_the_status_folder_is_hidden` (`tests/it/dirs.rs:57`) proves the skip runs on the listing path the dropped test used, and `the_status_folder_hides_a_server_entry_with_its_name` (`tests/it/lookup.rs:130`) proves a lookup of `.mindmount` resolves to `STATUS_DIR_INO`. An extra inode-table entry has no effect the public API can see. A `test-seams` accessor would add production surface only to test an internal detail. |
| `readdir_each_stops_when_the_reply_is_full` (`:383`) | Rewritten: `folder_ino` becomes `Harness::ino`. |
| `opendir_on_a_file_is_not_a_directory` (`:408`) | Rewritten: `folder_ino` becomes `Harness::ino`. |

- [ ] **Step 1: Record the counts before.**

```bash
cargo test -p mindmount-mount --lib -- --list 2>/dev/null | grep -c ': test$'      # note as LIB_BEFORE
cargo test -p mindmount-mount --test it -- --list 2>/dev/null | grep -c ': test$' # note as IT_BEFORE
cargo test -p mindmount-mount --test it dirs::                                     # expect 6 passed
```

- [ ] **Step 2: Delete the test module from `src/core/dir.rs`.** Delete from the blank line after the closing `}` of `impl MountCore` (line 252) through the end of the file (line 416), so the file ends with:

```rust
    fn parent_ino(&self, ino: Ino) -> Ino {
        if ino == ROOT_INO || VirtualNode::from_ino(ino) == Some(VirtualNode::StatusDir) {
            return ROOT_INO;
        }
        let inodes = self.inner.inodes.lock().unwrap();
        inodes
            .get(ino)
            .and_then(|inode| inode.path.parent())
            .and_then(|parent| inodes.find(&parent))
            .unwrap_or(ROOT_INO)
    }
}
```

The top-of-file imports (`Origin`, `Kind`, `FsPath`, ...) are all used by production code and stay.

- [ ] **Step 3: Update the imports of `tests/it/dirs.rs`.** Replace:

```rust
use mindmount_mount::attr::{Kind, ROOT_INO, STATUS_DIR_INO};
use mindmount_mount::remote::RequestKind;
use mindmount_proto::api::WriteBatchItem;
use common::{Harness, p};
```

with:

```rust
use mindmount_mount::attr::{Kind, ROOT_INO, STATUS_DIR_INO};
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;
use mindmount_proto::api::WriteBatchItem;
use common::{Harness, p, write_mode};
```

- [ ] **Step 4: Rename the grab-bag test (R-tests-07).** `lists_every_entry_in_name_order_across_pages` (`dirs.rs:9`) also asserts that the listing filled the children's records (`:35-38`). It is renamed, not split: a separate test would seed 2,500 files a second time, and only a child on a later page (`f01234.txt`) proves that every page's records are stored. Replace:

```rust
async fn lists_every_entry_in_name_order_across_pages() {
```

with:

```rust
async fn lists_every_entry_in_name_order_across_pages_and_fills_their_records() {
```

- [ ] **Step 5: Append the five rewritten tests at the end of `tests/it/dirs.rs`:**

```rust
#[tokio::test]
async fn local_names_sort_in_among_server_names() {
    let h = Harness::new().await;
    h.put("/d/a", "x").await;
    h.put("/d/c", "x").await;
    let d = h.ino("/d").await;
    h.core.create(d, "b", write_mode()).await.unwrap(); // not flushed: only in this mount
    assert_eq!(h.names_in(d).await, [".", "..", "a", "b", "c"]);
}

#[tokio::test]
async fn a_server_name_wins_over_a_local_entry_of_the_same_name() {
    let h = Harness::new().await;
    h.put("/d/other", "x").await;
    let d = h.ino("/d").await;
    h.core.mkdir(d, "a").await.unwrap(); // a folder only this mount has
    h.put("/d/a", "xyz").await; // another client saves a file under the same name
    let fh = h.core.opendir(d).await.unwrap();
    let items = h.core.readdir(fh, 0).unwrap();
    h.core.releasedir(fh);
    let listed_a: Vec<(Kind, u64)> = items
        .iter()
        .filter(|item| item.name == "a")
        .map(|item| (item.attr.kind, item.attr.size))
        .collect();
    assert_eq!(
        listed_a,
        [(Kind::File, 3)],
        "one entry: the server's record, not the local folder"
    );
}

#[tokio::test]
async fn a_local_folder_lists_only_local_children_without_asking_the_server() {
    let h = Harness::new().await;
    let folder = h.core.mkdir(ROOT_INO, "new").await.unwrap().attr.ino;
    h.core.create(folder, "file", write_mode()).await.unwrap();
    h.core.mkdir(folder, "sub").await.unwrap();
    let before = h.counts();
    let fh = h.core.opendir(folder).await.unwrap();
    let items = h.core.readdir(fh, 0).unwrap();
    h.core.releasedir(fh);
    let seen: Vec<(&str, Kind)> = items
        .iter()
        .map(|item| (item.name.as_str(), item.attr.kind))
        .collect();
    assert_eq!(
        seen,
        [
            (".", Kind::Dir),
            ("..", Kind::Dir),
            ("file", Kind::File),
            ("sub", Kind::Dir)
        ]
    );
    assert_eq!(h.counts().since(&before).total(), 0);
}

#[tokio::test]
async fn readdir_each_stops_when_the_reply_is_full() {
    let h = Harness::new().await;
    for name in ["a", "b", "c"] {
        h.put(&format!("/d/{name}"), "x").await;
    }
    let fh = h.core.opendir(h.ino("/d").await).await.unwrap();
    let mut seen = Vec::new();
    h.core
        .readdir_each(fh, 1, |item| {
            seen.push(item.name.clone());
            seen.len() == 2
        })
        .unwrap();
    assert_eq!(seen, ["..", "a"]);
    assert_eq!(
        h.core.readdir_each(fh + 1, 0, |_| false).unwrap_err(),
        Errno::EBADF
    );
}

#[tokio::test]
async fn opendir_on_a_file_is_not_a_directory() {
    let h = Harness::new().await;
    h.put("/f", "x").await;
    let file = h.ino("/f").await;
    let before = h.counts();
    assert_eq!(h.core.opendir(file).await.unwrap_err(), Errno::ENOTDIR);
    assert_eq!(h.counts().since(&before).total(), 0);
}
```

- [ ] **Step 6: Run and compare the counts.**

```bash
cargo test -p mindmount-mount --test it dirs::    # expect 11 passed
cargo test -p mindmount-mount --lib               # expect all pass
cargo test -p mindmount-mount --lib -- --list 2>/dev/null | grep -c ': test$'      # expect LIB_BEFORE - 6
cargo test -p mindmount-mount --test it -- --list 2>/dev/null | grep -c ': test$' # expect IT_BEFORE + 5
grep -rn "TestServer" crates/mindmount-mount/src                                   # expect no output
```

If `a_server_name_wins_over_a_local_entry_of_the_same_name` fails, do not change production code. Report the failure: it would mean a server file does not replace a local folder of the same name in a listing.

- [ ] **Step 7: Run the checks:** `cargo fmt --all`, `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `docker/dev/linux-check.sh`.

- [ ] **Step 8: Commit**

```bash
git add crates/mindmount-mount/src/core/dir.rs crates/mindmount-mount/tests/it/dirs.rs
git commit -m "test(mount): move the dir.rs container tests into the it binary

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 28 (M3): Shared fixtures for unit and integration tests

**Files:**
- Create: `crates/mindmount-mount/src/test_support.rs`
- Modify: `crates/mindmount-mount/src/lib.rs:22` (declare the module)
- Modify: `p()` re-declarations in `src/attr.rs:239`, `src/meta.rs:129`, `src/names.rs:116`, `src/inodes.rs:291`, `src/own_change_log.rs:143`, `src/prefetch.rs:186`, `src/core/binding.rs:63` (`src/core/dir.rs:287` is gone after M2)
- Modify: `src/core/mod.rs:494-507` and `:527` (offline core), `src/core/prefetcher.rs:306-337` and `:342-382` (offline core, `file_item`, `FsPath::parse`), `src/prefetch.rs:190-201` and `:234-236` (`file`)
- Modify: `crates/mindmount-mount/tests/common/mod.rs:37-43` (add `exclusive_mode`)
- Modify: `tests/it/write.rs:227-231`, `:242-246`, `:256-260`; `tests/it/prefetch.rs:11`, `:150-157`, `:233-238`, `:310-322`; `tests/it/namespace.rs:10`, `:70-78`, `:238-246`, `:289-297`; `tests/write_memory.rs:10`, `:47-57`

**Covers:** M-D04

**Interfaces:**
- Consumes: `mindmount_testkit::p(raw: &str) -> FsPath` (`crates/mindmount-testkit/src/lib.rs:215`, already a dev-dependency); `RecordingNotifier` (gated in M1, visible under `cfg(test)`).
- Produces:
  - `crate::test_support::offline_core(cache: &tempfile::TempDir) -> MountCore` (`#[cfg(test)]`)
  - `crate::test_support::file_item(path: &str) -> Fresh<ReadBatchItem>` (`#[cfg(test)]`)
  - `tests/common`: `pub fn exclusive_mode() -> OpenMode`

Corrections to the evidence line numbers: the offline core is at `src/core/mod.rs:503-507` and `src/core/prefetcher.rs:320-324`; `file_item` is at `prefetcher.rs:326-337`.

- [ ] **Step 1: Record the counts.** `cargo test -p mindmount-mount --lib -- --list 2>/dev/null | grep -c ': test$'` (note it). `cargo test -p mindmount-mount --lib` (expect all pass).

- [ ] **Step 2: Create `crates/mindmount-mount/src/test_support.rs`:**

```rust
//! Fixtures shared by the unit tests.

use std::sync::Arc;

use mindmount_client::{Auth, Client};
use mindmount_proto::api::ReadBatchItem;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};
use mindmount_testkit::p;

use crate::config::MountConfig;
use crate::core::MountCore;
use crate::notify::RecordingNotifier;
use crate::remote::Fresh;

/// Nothing listens here: an offline core's tests send no request.
const UNUSED_SERVER: &str = "http://127.0.0.1:9";

/// A core over `cache` whose client is never used, for tests that only map, record and
/// install without a server.
pub(crate) fn offline_core(cache: &tempfile::TempDir) -> MountCore {
    let config = MountConfig::new(FsPath::root(), cache.path().join("mount"), 1000, 1000);
    let client = Client::new(UNUSED_SERVER, Auth::Bearer("unused".to_owned()));
    MountCore::new(config, client, Arc::new(RecordingNotifier::default())).unwrap()
}

/// A subtree-read item for a plain file at `path`, without inline content.
pub(crate) fn file_item(path: &str) -> Fresh<ReadBatchItem> {
    let path = p(path);
    let mut meta = EntryMeta::implicit_dir(path.clone(), true);
    meta.kind = NodeKind::File;
    meta.implicit = false;
    Fresh::assumed(ReadBatchItem {
        path,
        meta: Some(meta),
        content: None,
        error: None,
    })
}
```

- [ ] **Step 3: Declare it in `src/lib.rs`.** Replace:

```rust
pub(crate) mod status;
pub mod workdir;
```

with:

```rust
pub(crate) mod status;
#[cfg(test)]
mod test_support;
pub mod workdir;
```

- [ ] **Step 4: Use `mindmount_testkit::p` in the seven unit-test modules.** In each file below, delete the local function (and the blank line after it):

```rust
    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

```

and add the import as shown.

`src/attr.rs`, `src/meta.rs`, `src/names.rs`, `src/inodes.rs`, `src/own_change_log.rs`: replace

```rust
mod tests {
    use super::*;
```

with

```rust
mod tests {
    use mindmount_testkit::p;

    use super::*;
```

(In `src/inodes.rs` the match is the `mod tests {` at line 288, not the `#[cfg(test)] fn is_noted_emptied` at line 141.)

`src/core/binding.rs`: replace

```rust
mod tests {
    use crate::attr::{Kind, ROOT_INO, STATUS_FILE_INO};
```

with

```rust
mod tests {
    use mindmount_testkit::p;

    use crate::attr::{Kind, ROOT_INO, STATUS_FILE_INO};
```

`src/prefetch.rs`: replace the module head and its two local fixtures

```rust
mod tests {
    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn file(path: &str) -> Fresh<ReadBatchItem> {
        let path = p(path);
        let mut meta = EntryMeta::implicit_dir(path.clone(), true);
        meta.kind = NodeKind::File;
        meta.implicit = false;
        Fresh::assumed(ReadBatchItem {
            path,
            meta: Some(meta),
            content: None,
            error: None,
        })
    }
```

with

```rust
mod tests {
    use mindmount_testkit::p;

    use super::*;
    use crate::test_support::file_item;
```

and in `the_snapshot_derives_implicit_folders_in_name_order` replace

```rust
                file("/tree/b/x.txt"),
                file("/tree/a/y/z.txt"),
                file("/tree/top.txt"),
```

with

```rust
                file_item("/tree/b/x.txt"),
                file_item("/tree/a/y/z.txt"),
                file_item("/tree/top.txt"),
```

Then check that no other call to the old name is left: `grep -n '\bfile(' crates/mindmount-mount/src/prefetch.rs` should print nothing.

- [ ] **Step 5: Use `offline_core` in `src/core/mod.rs`.** Replace:

```rust
mod tests {
    use mindmount_client::Auth;

    use crate::notify::RecordingNotifier;

    use super::*;

    /// No request is sent: `remote_failure` only maps, invalidates and logs.
    const UNUSED_SERVER: &str = "http://127.0.0.1:9";

    fn core(cache: &tempfile::TempDir) -> MountCore {
        let config = MountConfig::new(FsPath::root(), cache.path().join("mount"), 1000, 1000);
        let client = Client::new(UNUSED_SERVER, Auth::Bearer("unused".to_owned()));
        MountCore::new(config, client, Arc::new(RecordingNotifier::default())).unwrap()
    }
```

with:

```rust
mod tests {
    use mindmount_testkit::p;

    use crate::test_support::offline_core;

    use super::*;
```

Then replace both `let core = core(&cache);` (in `record_survives` and in `an_unknown_inode_is_enoent_not_the_status_file`) with `let core = offline_core(&cache);`, and in `record_survives` replace `let path = FsPath::parse("/f").unwrap();` with `let path = p("/f");`.

- [ ] **Step 6: Use the shared fixtures in `src/core/prefetcher.rs`.** Replace the module head and both local fixtures (lines 306-337):

```rust
mod tests {
    use mindmount_client::{Auth, Client};
    use mindmount_proto::types::EntryMeta;

    use super::*;
    use crate::config::MountConfig;
    use crate::core::OwnChange;
    use crate::notify::RecordingNotifier;
    use crate::remote::Fresh;

    /// No request is sent: these tests only install and read subtree reads.
    const UNUSED_SERVER: &str = "http://127.0.0.1:9";

    fn core(cache: &tempfile::TempDir) -> MountCore {
        let config = MountConfig::new(FsPath::root(), cache.path().join("mount"), 1000, 1000);
        let client = Client::new(UNUSED_SERVER, Auth::Bearer("unused".to_owned()));
        MountCore::new(config, client, Arc::new(RecordingNotifier::default())).unwrap()
    }

    fn file_item(path: &str) -> Fresh<ReadBatchItem> {
        let path = FsPath::parse(path).unwrap();
        let mut meta = EntryMeta::implicit_dir(path.clone(), true);
        meta.kind = mindmount_proto::types::NodeKind::File;
        meta.implicit = false;
        Fresh::assumed(ReadBatchItem {
            path,
            meta: Some(meta),
            content: None,
            error: None,
        })
    }
```

with:

```rust
mod tests {
    use mindmount_testkit::p;

    use super::*;
    use crate::core::OwnChange;
    use crate::test_support::{file_item, offline_core};
```

Then in the same module:
- replace both `let core = core(&cache);` with `let core = offline_core(&cache);`;
- replace every `FsPath::parse("<lit>").unwrap()` with `p("<lit>")`. The sites are: `"/tree"` in `tree_read`; `"/tree/a/x"`, `"/tree"`, `"/tree/a"`, `"/tree/b"` in `a_change_logged_before_a_read_is_installed_is_applied_to_it`; `"/moved"`, `"/tree"`, `"/tree"` in `a_read_older_than_a_change_above_its_root_is_not_published`. Check: `grep -n 'FsPath::parse' crates/mindmount-mount/src/core/prefetcher.rs` prints nothing.

- [ ] **Step 7: Run the unit tests.** `cargo test -p mindmount-mount --lib` (expect all pass). The `--list` count must equal Step 1's count.

- [ ] **Step 8: Add `exclusive_mode` to `tests/common/mod.rs`.** After `truncate_mode` (ends at line 43) insert:

```rust

/// `O_CREAT|O_EXCL`: the create claims the name on the server at once.
pub fn exclusive_mode() -> OpenMode {
    OpenMode {
        write: true,
        exclusive: true,
        ..OpenMode::default()
    }
}
```

- [ ] **Step 9: Replace the four exclusive-create literals.**
  - `tests/it/write.rs`, in `an_exclusive_create_of_a_taken_name_is_eexist`, `an_exclusive_create_exists_on_the_server_at_once` and `an_exclusive_create_answers_with_the_times_getattr_reports`: delete the block

    ```rust
        let mode = OpenMode {
            write: true,
            exclusive: true,
            ..OpenMode::default()
        };
    ```

    and change the `h.core.create(root, "lock", mode)`, `h.core.create(root, "tmpfile", mode)` and `h.core.create(root, "made", mode)` calls to pass `exclusive_mode()`. Imports: `use common::{Harness, append_mode, exclusive_mode, p, truncate_mode, write_mode};` (`OpenMode` stays imported: `:381`, `:405` use it).
  - `tests/it/prefetch.rs`, in `an_exclusive_create_inside_a_walk_shows_in_the_next_listing`: replace

    ```rust
        let exclusive = OpenMode {
            write: true,
            exclusive: true,
            ..OpenMode::default()
        };
        let (_, created) = h.core.create(folder, "tmp1234", exclusive).await.unwrap();
    ```

    with

    ```rust
        let (_, created) = h
            .core
            .create(folder, "tmp1234", exclusive_mode())
            .await
            .unwrap();
    ```

- [ ] **Step 10: Replace the literals that copy `truncate_mode()` / `write_mode()`** (same finding, the helpers already exist):
  - `tests/it/prefetch.rs` `a_file_this_mount_is_writing_is_read_from_its_buffer_not_the_snapshot` (`:148-158`): replace

    ```rust
        let writer = h
            .core
            .open(
                file,
                OpenMode {
                    write: true,
                    truncate: true,
                    ..OpenMode::default()
                },
            )
            .await
            .unwrap();
    ```

    with `let writer = h.core.open(file, truncate_mode()).await.unwrap();`
  - `tests/it/prefetch.rs` `a_flush_inside_a_walk_shows_in_the_next_listing` (`:310-322`): delete the `let truncate = OpenMode { write: true, truncate: true, ..OpenMode::default() };` block and the `let write_only = OpenMode { write: true, ..OpenMode::default() };` block; change `h.core.open(existing, truncate)` to `h.core.open(existing, truncate_mode())` and `h.core.create(folder, "new.txt", write_only)` to `h.core.create(folder, "new.txt", write_mode())`.
  - `tests/it/prefetch.rs` imports: `use common::{Harness, exclusive_mode, p, truncate_mode, write_mode};` (`OpenMode` stays: `:49`, `:162`).
  - `tests/it/namespace.rs`, in `a_folder_rename_moves_the_subtree_and_open_files_follow` (`:70-78`), `a_rename_waits_for_an_upload_in_flight_and_the_file_ends_up_at_the_new_name` (`:238-246`) and `a_folder_rename_waits_for_an_upload_inside_it` (`:289-297`): replace

    ```rust
        let opened = h
            .core
            .open(
                ino,
                OpenMode {
                    write: true,
                    truncate: true,
                    ..OpenMode::default()
                },
            )
            .await
            .unwrap();
    ```

    with `let opened = h.core.open(ino, truncate_mode()).await.unwrap();`. Imports: `use common::{Harness, p, truncate_mode, write_mode};` (`OpenMode` stays: `OpenMode::read_only()` in `getattr_of_a_replaced_open_file_keeps_its_own_inode`).
  - `tests/write_memory.rs` (`:47-57`): replace

    ```rust
        let opened = h
            .core
            .open(
                ino,
                OpenMode {
                    write: true,
                    ..OpenMode::default()
                },
            )
            .await
            .unwrap();
    ```

    with `let opened = h.core.open(ino, write_mode()).await.unwrap();`, change `use common::Harness;` to `use common::{Harness, write_mode};`, and delete `use mindmount_mount::OpenMode;` (no other use in that file).

- [ ] **Step 11: Run the changed modules and the memory test.**

```bash
cargo test -p mindmount-mount --test it write::       # all pass
cargo test -p mindmount-mount --test it prefetch::    # all pass
cargo test -p mindmount-mount --test it namespace::   # all pass
cargo test -p mindmount-mount --test write_memory     # 1 passed
```

- [ ] **Step 12: Run the checks:** `cargo fmt --all`, `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `docker/dev/linux-check.sh`.

- [ ] **Step 13: Commit**

```bash
git add crates/mindmount-mount/src/test_support.rs crates/mindmount-mount/src/lib.rs \
  crates/mindmount-mount/src/attr.rs crates/mindmount-mount/src/meta.rs \
  crates/mindmount-mount/src/names.rs crates/mindmount-mount/src/inodes.rs \
  crates/mindmount-mount/src/own_change_log.rs crates/mindmount-mount/src/prefetch.rs \
  crates/mindmount-mount/src/core/binding.rs crates/mindmount-mount/src/core/mod.rs \
  crates/mindmount-mount/src/core/prefetcher.rs crates/mindmount-mount/tests/common/mod.rs \
  crates/mindmount-mount/tests/it/write.rs crates/mindmount-mount/tests/it/prefetch.rs \
  crates/mindmount-mount/tests/it/namespace.rs crates/mindmount-mount/tests/write_memory.rs
git commit -m "test(mount): share the test fixtures instead of re-declaring them

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 29 (M4): All append tests in `append.rs`

**Files:**
- Modify: `crates/mindmount-mount/tests/it/write.rs:640-760` (delete the append section)
- Modify: `crates/mindmount-mount/tests/it/append.rs:10` (imports) and its end (four tests appended)

**Covers:** M-T01

**Interfaces:**
- Consumes: `Harness::{new, behind_proxy, put, ino, counts, server_bytes, api}`, `append_mode`, `p`, `proxy::Mode`.
- Produces: nothing new.

Deleted: `an_append_handle_sends_one_append_with_only_the_new_bytes` (`write.rs:643`). Covering test: `appending_to_a_large_file_sends_only_the_new_bytes_in_one_request` (`append.rs:35`). It has the same arrange (open with `append_mode()`, write at the current size, flush, release) and asserts `(Append, Get, Range, Put) == (1, 0, 0, 0)` plus the server bytes. The file size does not choose a branch: `src/core/write.rs:340-344` starts an append for any size when `mode.append && !mode.read`.

Moved unchanged (except for one added doc comment): `a_lost_append_response_is_replayed_not_applied_twice` (`:670`), `an_append_handle_that_seeks_saves_the_whole_file` (`:691`), `reading_a_file_being_appended_to_loads_it_first` (`:713`), `an_append_larger_than_an_in_memory_body_is_saved_as_a_whole_file` (`:734`).

- [ ] **Step 1: Counts before.**

```bash
cargo test -p mindmount-mount --test it -- --list append:: write:: 2>/dev/null | grep -c ': test$'   # note as BEFORE
cargo test -p mindmount-mount --test it append::     # all pass (8 tests)
cargo test -p mindmount-mount --test it write::      # all pass
```

- [ ] **Step 2: Delete the append section from `tests/it/write.rs`.** Delete everything from the line `// Appends (\`>>\`): only the new bytes, by the server's append operation.` (line 640) through the blank line just before `// Local limits and handle kinds.` (line 760). After the edit, the closing `}` of `seeking_while_an_appends_outcome_is_unknown_is_eio_until_fsync` is followed by one blank line and `// Local limits and handle kinds.`. `write.rs` still uses `append_mode` (`:584`, `:619`) and `p`, so its imports stay.

- [ ] **Step 3: Update the imports of `tests/it/append.rs`.** Replace `use common::{Harness, append_mode, write_mode};` with `use common::{Harness, append_mode, p, write_mode};`.

- [ ] **Step 4: Append to the end of `tests/it/append.rs`:**

```rust

/// No new bytes are written before the fsync, so only the replay itself can send the one
/// append. `a_lost_append_response_is_replayed_once_and_later_bytes_follow` writes more first,
/// which makes the handle dirty anyway, so it cannot tell a skipped replay apart.
#[tokio::test]
async fn a_lost_append_response_is_replayed_not_applied_twice() {
    let (h, proxy) = Harness::behind_proxy().await;
    h.put("/log.txt", "a\n").await;
    let ino = h.ino("/log.txt").await;
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    h.core
        .write(opened.fh, 2, Bytes::from_static(b"b\n"))
        .await
        .unwrap();
    proxy.set(Mode::DropResponse);
    assert_eq!(h.core.flush(opened.fh).await, Err(Errno::EIO));
    proxy.set(Mode::Pass);
    let before = h.counts();
    h.core.fsync(opened.fh).await.unwrap();
    assert_eq!(h.counts().since(&before)[RequestKind::Append], 1);
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/log.txt").await, b"a\nb\n");
    assert!(!h.core.error_log_text().contains("ESTALE"));
}

#[tokio::test]
async fn an_append_handle_that_seeks_saves_the_whole_file() {
    let h = Harness::new().await;
    h.put("/f.txt", "hello\n").await;
    let ino = h.ino("/f.txt").await;
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    h.core
        .write(opened.fh, 6, Bytes::from_static(b"world\n"))
        .await
        .unwrap();
    h.core
        .write(opened.fh, 0, Bytes::from_static(b"J"))
        .await
        .unwrap();
    let before = h.counts();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    let used = h.counts().since(&before);
    assert_eq!((used[RequestKind::Put], used[RequestKind::Append]), (1, 0));
    assert_eq!(h.server_bytes("/f.txt").await, b"Jello\nworld\n");
}

#[tokio::test]
async fn reading_a_file_being_appended_to_loads_it_first() {
    let h = Harness::new().await;
    h.put("/f.txt", "hello\n").await;
    let ino = h.ino("/f.txt").await;
    let appender = h.core.open(ino, append_mode()).await.unwrap();
    h.core
        .write(appender.fh, 6, Bytes::from_static(b"world\n"))
        .await
        .unwrap();
    let reader = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    assert_eq!(
        &h.core.read(reader.fh, 0, 100).await.unwrap()[..],
        b"hello\nworld\n"
    );
    h.core.release(reader.fh).await;
    h.core.flush(appender.fh).await.unwrap();
    h.core.release(appender.fh).await;
    assert_eq!(h.server_bytes("/f.txt").await, b"hello\nworld\n");
}

#[tokio::test]
async fn an_append_larger_than_an_in_memory_body_is_saved_as_a_whole_file() {
    const MIB: usize = 1024 * 1024;
    const APPENDED_MIB: usize = 65; // above IN_MEMORY_UPLOAD_MAX_BYTES (64 MiB)
    let h = Harness::new().await;
    h.put("/big.log", "head\n").await;
    let ino = h.ino("/big.log").await;
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    let chunk = Bytes::from(vec![b'x'; MIB]);
    for i in 0..APPENDED_MIB {
        h.core
            .write(opened.fh, (5 + i * MIB) as u64, chunk.clone())
            .await
            .unwrap();
    }
    let before = h.counts();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    let used = h.counts().since(&before);
    assert_eq!(
        (used[RequestKind::Append], used[RequestKind::Put]),
        (0, 1),
        "one streamed whole-file upload"
    );
    let meta = h.api().stat(&p("/big.log")).await.unwrap();
    assert_eq!(meta.size_bytes, Some((5 + APPENDED_MIB * MIB) as i64));
}
```

- [ ] **Step 5: Run both modules and compare the count.**

```bash
cargo test -p mindmount-mount --test it append::    # expect 12 passed (8 + 4)
cargo test -p mindmount-mount --test it write::     # all pass
cargo test -p mindmount-mount --test it -- --list append:: write:: 2>/dev/null | grep -c ': test$'   # expect BEFORE - 1
```

- [ ] **Step 6: Run the checks:** `cargo fmt --all`, `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-mount/tests/it/write.rs crates/mindmount-mount/tests/it/append.rs
git commit -m "test(mount): keep all append tests in append.rs and drop a duplicate

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 30 (M5): Exact outcomes in `failures.rs` and `remote.rs`

**Files:**
- Modify: `crates/mindmount-mount/tests/it/failures.rs:64`, `:82-85`
- Modify: `crates/mindmount-mount/tests/it/remote.rs:6`, `:19`, `:43-45`, `:68-70`

**Covers:** M-T02, M-T03, M-T07, R-tests-15 (mount site `remote.rs:19`)

**Interfaces:**
- Consumes: `mindmount_mount::Lookup` (already imported in `failures.rs:9`), `mindmount_client::ClientError`, `Health::is_known_down` (`src/remote.rs:211-213`).
- Produces: nothing new.

- [ ] **Step 1: M-T02, recovered lookups are `Found`.** In `tests/it/failures.rs`, `a_stopped_server_fails_fast_and_the_mount_recovers`, replace

```rust
    assert!(h.core.lookup(ROOT_INO, "a").await.is_ok());
```

with

```rust
    assert!(matches!(
        h.core.lookup(ROOT_INO, "a").await,
        Ok(Lookup::Found(_))
    ));
```

and in `a_hung_server_times_out_without_blocking_other_requests` replace

```rust
    assert!(
        h.core.lookup(ROOT_INO, "b").await.is_ok(),
        "a new connection is not hung"
    );
```

with

```rust
    assert!(
        matches!(h.core.lookup(ROOT_INO, "b").await, Ok(Lookup::Found(_))),
        "a new connection is not hung"
    );
```

- [ ] **Step 2: Prove the new assertion can fail.** Temporarily change `Ok(Lookup::Found(_))` in `a_stopped_server_fails_fast_and_the_mount_recovers` to `Ok(Lookup::NotFound { .. })`. Run `cargo test -p mindmount-mount --test it failures::a_stopped_server_fails_fast_and_the_mount_recovers`. Expected: FAIL with `assertion failed: matches!(h.core.lookup(ROOT_INO, "a").await, Ok(Lookup::NotFound { .. }))`. (The old `is_ok()` would have passed for either value.) Revert the change.

- [ ] **Step 3: M-T03 and R-tests-15 in `tests/it/remote.rs`.** Change the import `use mindmount_client::{Auth, Client};` to `use mindmount_client::{Auth, Client, ClientError};`.

In `counts_requests_and_records_health` replace

```rust
    assert!(remote.stat(&p("/missing")).await.is_err());
```

with

```rust
    assert!(matches!(
        remote.stat(&p("/missing")).await,
        Err(ClientError::Api { status: 404, .. })
    ));
```

In `an_unreachable_server_is_reported_and_fails_fast` replace

```rust
    assert!(remote.stat(&p("/a")).await.is_err());
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!remote.health().reachable());
```

with

```rust
    let refused = remote.stat(&p("/a")).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(
        matches!(refused, Err(ClientError::Http(_))),
        "a refused connection: {refused:?}"
    );
    assert!(remote.health().is_known_down());
```

- [ ] **Step 4: Prove the new assertions can fail.** Temporarily change `assert!(remote.health().is_known_down());` to `assert!(!remote.health().is_known_down());` and run `cargo test -p mindmount-mount --test it remote::an_unreachable_server_is_reported_and_fails_fast`. Expected: FAIL with `assertion failed: !remote.health().is_known_down()`. Revert. Then temporarily change `Err(ClientError::Http(_))` to `Err(ClientError::Timeout)` and run the same test. Expected: FAIL with `a refused connection: Err(Http(...))`. Revert.

- [ ] **Step 5: M-T07, a leaked permit fails instead of hanging.** In `releases_its_permit_after_every_request` replace

```rust
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(remote.counts()[RequestKind::Stat], 10);
```

with

```rust
    let all_finish = async {
        for task in tasks {
            task.await.unwrap();
        }
    };
    tokio::time::timeout(ALL_REQUESTS_FINISH, all_finish)
        .await
        .expect("a request kept its permit");
    assert_eq!(remote.counts()[RequestKind::Stat], 10);
```

and add, as the first line of the test body (before the existing comment):

```rust
    /// Ten local stats finish well within this; a request that kept its permit blocks the
    /// others past it.
    const ALL_REQUESTS_FINISH: Duration = Duration::from_secs(5);
```

- [ ] **Step 6: Prove the timeout catches a leak.** Temporarily edit `crates/mindmount-mount/src/remote.rs:322-326` from

```rust
        let _permit = self
            .permits
            .acquire()
            .await
            .expect("the semaphore is never closed");
```

to

```rust
        let _permit = self
            .permits
            .acquire()
            .await
            .expect("the semaphore is never closed")
            .forget();
```

Run `cargo test -p mindmount-mount --test it remote::releases_its_permit_after_every_request`. Expected: after about 5 s, FAIL with `a request kept its permit: Elapsed(())`. Revert `src/remote.rs` (`git checkout crates/mindmount-mount/src/remote.rs`).

- [ ] **Step 7: Run both modules.** `cargo test -p mindmount-mount --test it failures::` and `cargo test -p mindmount-mount --test it remote::`. Expected: all pass.

- [ ] **Step 8: Run the checks:** `cargo fmt --all`, `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`. Check `git status` shows no change in `src/`.

- [ ] **Step 9: Commit**

```bash
git add crates/mindmount-mount/tests/it/failures.rs crates/mindmount-mount/tests/it/remote.rs
git commit -m "test(mount): assert exact lookup, health and error outcomes, bound the permit wait

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 31 (M6): `server_lacks` for the "not on the server" checks

**Files:**
- Modify: `crates/mindmount-mount/tests/common/mod.rs:8` (import) and `impl Harness` (new method after `server_bytes`, `:119-121`)
- Modify: `tests/it/failures.rs:166`; `tests/it/namespace.rs:35, 93, 114, 279, 326, 359, 523, 695`; `tests/it/write.rs:30, 169, 293, 572`

**Covers:** M-T04

**Interfaces:**
- Consumes: `mindmount_client::ClientError`.
- Produces: `Harness::server_lacks(&self, path: &str) -> bool` (true only for a 404).

- [ ] **Step 1: Add the helper.** In `tests/common/mod.rs` change `use mindmount_client::{Auth, Client, ClientConfig, RetryPolicy, reqwest};` to `use mindmount_client::{Auth, Client, ClientConfig, ClientError, RetryPolicy, reqwest};` and add after `server_bytes`:

```rust

    /// Whether the server has nothing at `path`: a 404, not any other failure.
    pub async fn server_lacks(&self, path: &str) -> bool {
        matches!(
            self.api().stat(&p(path)).await,
            Err(ClientError::Api { status: 404, .. })
        )
    }
```

- [ ] **Step 2: Replace the 13 sites.** Each site has the form `h.api().stat(&p("<path>")).await.is_err()` (in `failures.rs:166`, `&common::p(..)`). Replace each with `h.server_lacks("<path>").await`:

| File:line | Test | Path |
|---|---|---|
| `failures.rs:166` | `shutdown_does_not_count_an_unlinked_files_buffer_as_saved` | `/gone.txt` |
| `namespace.rs:35` | `an_editor_save_is_one_upload_and_one_move` | `/doc.md.tmp` |
| `namespace.rs:93` | `a_folder_rename_moves_the_subtree_and_open_files_follow` | `/d/a.txt` |
| `namespace.rs:114` | `unlinking_an_open_file_never_recreates_it` | `/f.txt` |
| `namespace.rs:279` | `a_rename_waits_for_an_upload_in_flight_and_the_file_ends_up_at_the_new_name` | `/draft.txt` |
| `namespace.rs:326` | `a_folder_rename_waits_for_an_upload_inside_it` | `/d/a.txt` |
| `namespace.rs:359` | `an_unlink_during_a_new_files_first_upload_leaves_nothing_on_the_server` | `/temp.txt` |
| `namespace.rs:523` | `renaming_a_new_file_still_open_uploads_it_then_moves_it` | `/new.tmp` |
| `namespace.rs:695` | `truncating_an_unlinked_open_file_cuts_its_buffer` | `/f.txt` |
| `write.rs:30` | `shell_redirection_into_a_new_file_uploads_once` | `/out.txt` |
| `write.rs:169` | `touch_creates_an_empty_file_at_release` | `/empty` |
| `write.rs:293` | `release_never_uploads_and_reports_discarded_changes` | `/never.txt` |
| `write.rs:572` | `an_unlink_after_a_lost_save_response_settles_it_first` | `/notes.txt` |

The same edit as one command (macOS `sed`), then format:

```bash
sed -i '' -E 's/h\.api\(\)\.stat\(&(common::)?p\(("[^"]*")\)\)\.await\.is_err\(\)/h.server_lacks(\2).await/' \
  crates/mindmount-mount/tests/it/failures.rs \
  crates/mindmount-mount/tests/it/namespace.rs \
  crates/mindmount-mount/tests/it/write.rs
cargo fmt --all
grep -rn 'stat(&.*is_err' crates/mindmount-mount/tests/it/            # expect no output
grep -rn 'server_lacks' crates/mindmount-mount/tests/it/ | wc -l       # expect 13
```

Assert messages stay as they are (for example `"nothing written yet, so nothing saved yet"` at `write.rs:31`).

- [ ] **Step 3: Prove the helper can fail.** Temporarily change `assert!(h.server_lacks("/d/a.txt").await);` in `a_folder_rename_moves_the_subtree_and_open_files_follow` to `assert!(h.server_lacks("/e/a.txt").await);` (a path that exists). Run `cargo test -p mindmount-mount --test it namespace::a_folder_rename_moves_the_subtree_and_open_files_follow`. Expected: FAIL with `assertion failed: h.server_lacks("/e/a.txt").await`. Revert.

- [ ] **Step 4: Run the three modules.** `cargo test -p mindmount-mount --test it failures::`, `... namespace::`, `... write::`. Expected: all pass.

- [ ] **Step 5: Run the checks:** `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-mount/tests/common/mod.rs crates/mindmount-mount/tests/it/failures.rs \
  crates/mindmount-mount/tests/it/namespace.rs crates/mindmount-mount/tests/it/write.rs
git commit -m "test(mount): check absence on the server as a 404 through one helper

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 32 (M7): Adapter flag tests (Linux only)

**Files:**
- Modify: `crates/mindmount-mount/src/adapter.rs:632-647` (test module)

**Covers:** M-T05, M-T06

**Interfaces:**
- Consumes: `fopen_flags(&Opened) -> FopenFlags` (`src/adapter.rs:122-131`), `Opened` (`src/attr.rs:186-207`).
- Produces: nothing new.

These tests compile and run only in Linux. Use `docker/dev/linux-check.sh`; it runs `cargo test --locked -p mindmount-mount --lib -- adapter:: runner::` after clippy.

- [ ] **Step 1: Baseline.** Run `docker/dev/linux-check.sh`. Expected: passes; the `adapter::tests` list includes `errors_keep_their_number`.

- [ ] **Step 2: M-T05, delete the library tautology.** `errors_keep_their_number` only round-trips an integer through `fuser::Errno::from_i32` (`fuse_errno`, `adapter.rs:74-76`; constants are `Errno(libc::$name)`, `src/errno.rs:11`). No test is needed in its place: the mapping of failures to errnos is tested in `src/errno.rs`. Delete from `adapter.rs`:

```rust

    #[test]
    fn errors_keep_their_number() {
        assert_eq!(fuse_errno(Errno::ESTALE).code(), libc::ESTALE);
        assert_eq!(fuse_errno(Errno::EPERM).code(), libc::EPERM);
    }
```

- [ ] **Step 3: M-T06, add the `direct_io` case.** After `a_directory_handle_opens_without_flags` (which keeps its name: `opendir` replies through `Opened::fresh`, `adapter.rs:529-534`) add:

```rust

    #[test]
    fn a_direct_io_handle_opens_with_direct_io() {
        let opened = Opened {
            direct_io: true,
            ..Opened::fresh(3)
        };
        assert_eq!(fopen_flags(&opened), FopenFlags::FOPEN_DIRECT_IO);
    }
```

- [ ] **Step 4: Prove it can fail.** Temporarily change `adapter.rs:128` from `flags |= FopenFlags::FOPEN_DIRECT_IO;` to `flags |= FopenFlags::FOPEN_KEEP_CACHE;` (this keeps clippy clean, which the script runs first). Run `docker/dev/linux-check.sh`. Expected: FAIL in `adapter::tests::a_direct_io_handle_opens_with_direct_io` with `assertion \`left == right\` failed` (left `FOPEN_KEEP_CACHE`, right `FOPEN_DIRECT_IO`). Revert.

- [ ] **Step 5: Run** `docker/dev/linux-check.sh`. Expected: passes, with one test fewer named `errors_keep_their_number` and one more named `a_direct_io_handle_opens_with_direct_io`.

- [ ] **Step 6: Run the checks:** `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings` (on macOS this skips `adapter.rs`; the Linux check above covers it).

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-mount/src/adapter.rs
git commit -m "test(mount): test the direct_io open flag, drop a libc round-trip test

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 33 (M8): Poll for read-ahead and other positive conditions instead of sleeping

**Files:**
- Modify: `crates/mindmount-mount/tests/common/mod.rs:5-14` (imports), new free function and `Harness` method
- Modify: `tests/it/read_large.rs:10-11` (constant), `:64`, `:90-93`, `:105`, `:136-146`, `:253-255`
- Modify: `tests/it/write.rs:3`, `:79`
- Modify: `tests/it/failures.rs:177-187`

**Covers:** R-tests-03 (mount sites `read_large.rs:64,90,105,139,146,253`, `write.rs:79`), R-tests-04 (the one mount poll loop, `failures.rs:177-184`)

**Interfaces:**
- Consumes: `MountCore::chunk_fetches_in_flight()` (test seam, `src/core/mod.rs:190-194`); `RequestCounts::since`.
- Produces (in `tests/common/mod.rs`):
  - `pub async fn wait_until(what: &str, ready: impl FnMut() -> bool)`
  - `Harness::wait_for_read_ahead(&self, before: &RequestCounts, ranges: u64)`

Why `wait_for_read_ahead` checks two things: a Range request is counted when it is sent (`src/remote.rs:327`), and a chunk's fetch leaves `chunk_fetches` only once its chunk is cached or it failed (`src/core/read.rs:443-449`, `:499-520`). "At least `ranges` sent and none in flight" means every read-ahead started so far has finished.

`prefetch.rs:264`, listed under R-tests-03 in the review, waits out a configured freshness window. It is handled with the freshness sites in M9.

- [ ] **Step 1: Add the helpers to `tests/common/mod.rs`.** Change the imports

```rust
use std::sync::Arc;
use std::time::Duration;
```

to

```rust
use std::sync::Arc;
use std::time::{Duration, Instant};
```

and `use mindmount_mount::remote::RequestCounts;` to `use mindmount_mount::remote::{RequestCounts, RequestKind};`. Add, after the `truncate_mode` / `exclusive_mode` functions and before `pub struct Harness`:

```rust

/// How long `wait_until` waits before it fails the test.
const WAIT_LIMIT: Duration = Duration::from_secs(5);
/// How often `wait_until` checks again.
const WAIT_POLL: Duration = Duration::from_millis(10);

/// Waits until `ready` holds. Fails the test, naming `what`, if it does not hold within
/// `WAIT_LIMIT`.
pub async fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT_LIMIT;
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(WAIT_POLL).await;
    }
}
```

and inside `impl Harness`, after `counts`:

```rust

    /// Waits until at least `ranges` ranged GETs were sent since `before` and no chunk fetch
    /// is in flight: the read-ahead those reads started has finished.
    pub async fn wait_for_read_ahead(&self, before: &RequestCounts, ranges: u64) {
        wait_until("the read-ahead", || {
            self.counts().since(before)[RequestKind::Range] >= ranges
                && self.core.chunk_fetches_in_flight() == 0
        })
        .await;
    }
```

- [ ] **Step 2: Add a named count to `tests/it/read_large.rs`.** After `const CHUNK: u64 = 256 * 1024;` add:

```rust
/// The two chunks a sequential test reads, then the default read-ahead window of four.
const READ_AND_WINDOW: u64 = 2 + 4;
```

- [ ] **Step 3: `sequential_reads_fetch_the_next_chunk_ahead`.** Replace

```rust
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    h.core.read(opened.fh, 0, CHUNK as u32).await.unwrap();
    h.core.read(opened.fh, CHUNK, CHUNK as u32).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = h.counts();
```

with

```rust
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let opened_at = h.counts();
    h.core.read(opened.fh, 0, CHUNK as u32).await.unwrap();
    h.core.read(opened.fh, CHUNK, CHUNK as u32).await.unwrap();
    h.wait_for_read_ahead(&opened_at, READ_AND_WINDOW).await;
    let before = h.counts();
```

- [ ] **Step 4: `sequential_reads_keep_a_window_of_chunks_ahead`.** Replace

```rust
    h.core.read(opened.fh, CHUNK, CHUNK as u32).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        h.counts().since(&before)[RequestKind::Range],
        2 + 4,
```

with

```rust
    h.core.read(opened.fh, CHUNK, CHUNK as u32).await.unwrap();
    h.wait_for_read_ahead(&before, READ_AND_WINDOW).await;
    assert_eq!(
        h.counts().since(&before)[RequestKind::Range],
        READ_AND_WINDOW,
```

and in the same test replace

```rust
        offset += CHUNK;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
```

with

```rust
        offset += CHUNK;
    }
    h.wait_for_read_ahead(&before, data.len() as u64 / CHUNK).await;
```

The `assert_eq!`s after each wait stay: the wait accepts "at least", the asserts pin the exact count.

- [ ] **Step 5: `a_failed_read_ahead_nobody_reads_is_not_an_error`.** Replace

```rust
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    h.core.read(opened.fh, 0, CHUNK as u32).await.unwrap();
    h.core.read(opened.fh, CHUNK, CHUNK as u32).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await; // chunks 2..=5 are read ahead
```

with

```rust
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let before = h.counts();
    h.core.read(opened.fh, 0, CHUNK as u32).await.unwrap();
    h.core.read(opened.fh, CHUNK, CHUNK as u32).await.unwrap();
    h.wait_for_read_ahead(&before, READ_AND_WINDOW).await; // chunks 2..=5 are read ahead
```

and replace

```rust
        .read(opened.fh, 2 * CHUNK, CHUNK as u32)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let log = h.core.error_log_text();
```

with

```rust
        .read(opened.fh, 2 * CHUNK, CHUNK as u32)
        .await
        .unwrap();
    // On this current-thread runtime the read-ahead task runs to its end in the poll that
    // settles its fetch, so anything it would log is logged by the time the wait returns.
    h.wait_for_read_ahead(&before, READ_AND_WINDOW + 1).await;
    let log = h.core.error_log_text();
```

(This test must stay on the default current-thread runtime; M10 does not change it.)

- [ ] **Step 6: `a_sequential_read_with_reads_in_flight_fetches_each_chunk_once`.** Replace

```rust
        offset += in_flight * piece;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(out, data);
    let chunks = data.len() as u64 / CHUNK;
```

with

```rust
        offset += in_flight * piece;
    }
    let chunks = data.len() as u64 / CHUNK;
    h.wait_for_read_ahead(&before, chunks).await;
    assert_eq!(out, data);
```

`read_large.rs` still imports `Duration` (used by `concurrent_reads_of_one_chunk_send_one_request`, `:215`, and by `:166` until M9).

- [ ] **Step 7: Prove the read-ahead wait fails instead of hanging.** Temporarily comment out `self.start_read_ahead(ino, file, last + 1);` at `crates/mindmount-mount/src/core/read.rs:353`. Run `cargo test -p mindmount-mount --test it read_large::sequential_reads_fetch_the_next_chunk_ahead`. Expected: FAIL after about 5 s with `timed out waiting for the read-ahead`. Revert `src/core/read.rs`.

- [ ] **Step 8: `write.rs:79`, wait for the clock instead of 20 ms.** The test needs the local clock past the server's modification time (the server's clock is the database's, which can be slightly ahead). In `tests/it/write.rs` change `use std::time::Duration;` to `use std::time::{Duration, SystemTime};`. In `a_truncate_waiting_for_release_reports_the_time_of_the_change` replace

```rust
    tokio::time::sleep(Duration::from_millis(20)).await;
```

with

```rust
    common::wait_until("the clock to pass the server's mtime", || {
        SystemTime::now() > server_mtime
    })
    .await;
```

(`write.rs` still uses `Duration`: `:433`.)

- [ ] **Step 9: `failures.rs:177`, the hand-rolled poll.** In `shutdown_saves_every_dirty_buffer_at_once` replace

```rust
    let both_sent = async {
        while h.counts()[RequestKind::Put] < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let concurrent = tokio::time::timeout(Duration::from_secs(2), both_sent)
        .await
        .is_ok();
    hold.release();
    let report = shutdown.await.unwrap();
    assert!(concurrent, "one slow save must not hold up the others");
    assert_eq!((report.saved, report.failed.len()), (2, 0));
```

with

```rust
    common::wait_until(
        "both saves in flight at once (one slow save must not hold up the others)",
        || h.counts()[RequestKind::Put] >= 2,
    )
    .await;
    hold.release();
    let report = shutdown.await.unwrap();
    assert_eq!((report.saved, report.failed.len()), (2, 0));
```

Prove it can fail: temporarily change `>= 2` to `>= 3`, run `cargo test -p mindmount-mount --test it failures::shutdown_saves_every_dirty_buffer_at_once`, expect FAIL with `timed out waiting for both saves in flight at once (one slow save must not hold up the others)`. Revert.

- [ ] **Step 10: Run the modules.** `cargo test -p mindmount-mount --test it read_large::`, `... write::`, `... failures::`. Expected: all pass.

- [ ] **Step 11: Run the checks:** `cargo fmt --all`, `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`. Check `git status` shows no change in `src/`.

- [ ] **Step 12: Commit**

```bash
git add crates/mindmount-mount/tests/common/mod.rs crates/mindmount-mount/tests/it/read_large.rs \
  crates/mindmount-mount/tests/it/write.rs crates/mindmount-mount/tests/it/failures.rs
git commit -m "test(mount): poll for read-ahead and clock conditions instead of sleeping

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 34 (M9): A short metadata freshness window for the expiry tests

**Files:**
- Modify: `crates/mindmount-mount/tests/common/mod.rs` (constants, `short_freshness`, `Harness::with_short_freshness`, `Harness::behind_proxy_with`)
- Modify: `tests/it/append.rs`, `tests/it/emptied_folders.rs`, `tests/it/read_small.rs`, `tests/it/namespace.rs`, `tests/it/read_large.rs`, `tests/it/prefetch.rs`, `tests/it/write.rs`, `tests/it/failures.rs` (sites listed in Step 3)

**Covers:** R-tests-05 (and `prefetch.rs:264`, listed under R-tests-03)

**Interfaces:**
- Consumes: `MountConfig::metadata_freshness` (pub field, `src/config.rs:44`; default 1 s).
- Produces (in `tests/common/mod.rs`):
  - `pub const SHORT_FRESHNESS: Duration` (250 ms)
  - `pub const PAST_FRESHNESS: Duration` (500 ms)
  - `pub fn short_freshness(config: &mut MountConfig)`
  - `Harness::with_short_freshness() -> Harness`
  - `Harness::behind_proxy_with(customize: impl FnOnce(&mut MountConfig)) -> (Harness, proxy::Proxy)`

Choice of values (a default, stated): a 250 ms window and a 500 ms wait. The margin past the window grows from 100 ms to 250 ms, so a loaded box is less likely to flake. There are 23 sites: the 22 sleeps of 1100 ms and `prefetch.rs:264`. The 22 each wait 600 ms less than today (about 13 s of sleep in all); `prefetch.rs:264` waits 200 ms longer, because it now uses the shared constants. 250 ms is still far longer than the few local requests a test makes inside the window: some tests (for example `after_freshness_a_lookup_refreshes_the_record_so_open_sends_no_request`) need the record to stay fresh between a lookup and the next call.

Kept on the 1 s default, with the reason:
- `lookup.rs:55` `metadata_records_are_fresh_for_one_second`: it asserts the default.
- `prefetch.rs:96` `a_repeat_walk_reads_metadata_only_and_fetches_only_changed_files`: `metadata_freshness` is also the subtree snapshot's lifetime (`src/core/mod.rs:147`). A 128-file walk that outlived a 250 ms window would read the subtree again and break the test's exact `ReadBatch`/`Get` counts.
- `failures.rs:260` `LONG_AFTER_FAILURE` (5.5 s): it guards against an old five-second window after a failure, not the freshness window.

- [ ] **Step 1: Add the helpers to `tests/common/mod.rs`.** After the `write_mode` / `append_mode` / `truncate_mode` / `exclusive_mode` functions add:

```rust

/// A metadata freshness window short enough to wait past cheaply (the default is 1 s).
pub const SHORT_FRESHNESS: Duration = Duration::from_millis(250);
/// Past `SHORT_FRESHNESS` with room for a loaded box: the next lookup or getattr asks again.
pub const PAST_FRESHNESS: Duration = Duration::from_millis(500);

/// Gives the mount `SHORT_FRESHNESS`, for tests that wait for a record to expire.
pub fn short_freshness(config: &mut MountConfig) {
    config.metadata_freshness = SHORT_FRESHNESS;
}
```

In `impl Harness`, after `with_config` add:

```rust

    pub async fn with_short_freshness() -> Self {
        Self::with_config(short_freshness).await
    }
```

and replace `behind_proxy`:

```rust
    /// A mount whose requests go through a breakable proxy, with 1 s timeouts and no client
    /// retries (so the mount's own retry rules are what the test sees).
    pub async fn behind_proxy() -> (Harness, proxy::Proxy) {
        let server = TestServer::spawn().await;
        let proxy = proxy::Proxy::start(&server.base_url).await;
        let client = Client::with_config(
            proxy.url.clone(),
            server.open_auth(None, &[]),
            no_retry_config(),
        );
        (Self::over(server, client, |_| {}), proxy)
    }
```

with:

```rust
    /// A mount whose requests go through a breakable proxy, with 1 s timeouts and no client
    /// retries (so the mount's own retry rules are what the test sees).
    pub async fn behind_proxy() -> (Harness, proxy::Proxy) {
        Self::behind_proxy_with(|_| {}).await
    }

    /// `behind_proxy` with the mount's config adjusted by `customize`.
    pub async fn behind_proxy_with(
        customize: impl FnOnce(&mut MountConfig),
    ) -> (Harness, proxy::Proxy) {
        let server = TestServer::spawn().await;
        let proxy = proxy::Proxy::start(&server.base_url).await;
        let client = Client::with_config(
            proxy.url.clone(),
            server.open_auth(None, &[]),
            no_retry_config(),
        );
        (Self::over(server, client, customize), proxy)
    }
```

- [ ] **Step 2: Prove the short window is what makes an expiry test pass.** After Step 3's edit to `emptied_folders.rs`, temporarily change `a_folder_emptied_by_another_client_vanishes` back to `let h = Harness::new().await;` (keeping the 500 ms `PAST_FRESHNESS` wait). Run `cargo test -p mindmount-mount --test it emptied_folders::a_folder_emptied_by_another_client_vanishes`. Expected: FAIL with `assertion failed: is_missing(h.core.lookup(ROOT_INO, "d").await.unwrap())` (the record is still fresh under the 1 s default). Revert to `Harness::with_short_freshness()`.

- [ ] **Step 3: Change the 23 sites.** In each test below: change the harness constructor as shown, and change its freshness sleep (`tokio::time::sleep(Duration::from_millis(1100)).await;`, or `sleep(PAST_FRESHNESS)` with the local constant) to `tokio::time::sleep(PAST_FRESHNESS).await;`.

| File | Test (sleep line at `ec1aacb`) | Constructor change |
|---|---|---|
| `append.rs` | `an_append_to_a_file_changed_elsewhere_is_rejected` (`:103`) | `Harness::new()` → `Harness::with_short_freshness()` |
| `emptied_folders.rs` | `a_folder_emptied_by_another_client_vanishes` (`:120`) | `new()` → `with_short_freshness()` |
| `emptied_folders.rs` | `a_folder_refilled_elsewhere_is_listed_from_the_server_and_can_vanish_again` (`:132`) | same |
| `emptied_folders.rs` | `a_folder_listed_with_other_entries_vanishes_once_another_client_empties_it` (`:227`) | same |
| `emptied_folders.rs` | `a_kept_folder_another_client_writes_in_is_listed_from_the_server_again` (`:238`) | same |
| `emptied_folders.rs` | `a_listing_that_shows_a_folder_on_the_server_drops_the_notes_above_it_too` (`:271`) | same |
| `read_small.rs` | `after_freshness_a_lookup_refreshes_the_record_so_open_sends_no_request` (`:36`) | same |
| `read_small.rs` | `a_stale_record_at_open_costs_one_stat_and_reuses_the_cached_copy` (`:56`) | same |
| `read_small.rs` | `a_cached_file_grown_past_the_whole_file_limit_downloads_no_body_at_open` (`:91`) | see Step 4 |
| `read_small.rs` | `a_remote_change_drops_the_kernel_copy_and_reads_whole_new_content` (`:151`) | `new()` → `with_short_freshness()` |
| `namespace.rs` | `replacing_a_target_changed_elsewhere_is_rejected` (`:44`) | same |
| `namespace.rs` | `unlinking_a_file_changed_elsewhere_is_rejected` (`:141`) | same |
| `namespace.rs` | `getattr_of_an_unlinked_open_file_answers_from_its_buffer` (`:657`) | same |
| `read_large.rs` | `a_remote_save_between_chunks_fails_the_read_instead_of_mixing_versions` (`:166`) | see Step 5 |
| `prefetch.rs` | `a_walk_longer_than_the_freshness_window_reads_the_subtree_again` (`:264`) | see Step 6 |
| `write.rs` | `another_writers_version_shows_its_own_time_after_our_save` (`:129`; keep its `// the cached record expires` comment) | `new()` → `with_short_freshness()` |
| `write.rs` | `saving_over_a_version_this_mount_did_not_see_is_rejected_and_logged` (`:198`) | same |
| `write.rs` | helper `lose_a_save` (`:882`); change the constructor in its three callers `a_read_only_open_after_a_rejected_save_reads_the_server`, `reads_on_a_rejected_saves_handles_are_estale`, `a_write_open_after_a_rejected_save_starts_a_fresh_buffer` | `new()` → `with_short_freshness()` in each caller |
| `write.rs` | `a_read_write_open_saves_over_the_version_it_loaded` (`:938`) | same |
| `write.rs` | `a_write_only_partial_overwrite_after_an_unseen_change_is_rejected` (`:962`) | same |
| `failures.rs` | `the_root_and_the_status_file_stay_reachable_while_the_server_is_down` (`:216`) | `Harness::behind_proxy()` → `Harness::behind_proxy_with(short_freshness)` |
| `failures.rs` | `the_root_answers_at_once_while_the_server_is_known_to_be_down` (`:246`) | same |
| `failures.rs` | `the_root_keeps_answering_at_once_long_after_the_failure` (`:268`; its `LONG_AFTER_FAILURE` sleep at `:270` stays) | same |

For `lose_a_save`, extend its doc comment: replace

```rust
/// Reads v1 through the mount, lets another writer save v2, then saves an edit of v1
/// through a read-write handle that is left open. Returns that handle.
```

with

```rust
/// Reads v1 through the mount, lets another writer save v2, then saves an edit of v1
/// through a read-write handle that is left open. Returns that handle. `h` must use
/// `short_freshness`: the helper waits `PAST_FRESHNESS` for the v1 record to expire.
```

- [ ] **Step 4: `read_small.rs` combined config.** In `a_cached_file_grown_past_the_whole_file_limit_downloads_no_body_at_open` replace

```rust
    let h = Harness::with_config(|config| config.whole_file_max_bytes = WHOLE_FILE_MAX_BYTES).await;
```

with

```rust
    let h = Harness::with_config(|config| {
        config.whole_file_max_bytes = WHOLE_FILE_MAX_BYTES;
        short_freshness(config);
    })
    .await;
```

- [ ] **Step 5: `read_large.rs` combined config.** Add `use mindmount_mount::MountConfig;` to the imports and replace

```rust
async fn large_harness() -> Harness {
    Harness::with_config(|c| {
        c.whole_file_max_bytes = MIB as u64;
        c.range_chunk_bytes = CHUNK;
    })
    .await
}
```

with

```rust
fn large_config(c: &mut MountConfig) {
    c.whole_file_max_bytes = MIB as u64;
    c.range_chunk_bytes = CHUNK;
}

async fn large_harness() -> Harness {
    Harness::with_config(large_config).await
}
```

In `a_remote_save_between_chunks_fails_the_read_instead_of_mixing_versions` replace `let h = large_harness().await;` with

```rust
    let h = Harness::with_config(|c| {
        large_config(c);
        short_freshness(c);
    })
    .await;
```

- [ ] **Step 6: `prefetch.rs`.** In `a_walk_longer_than_the_freshness_window_reads_the_subtree_again` replace

```rust
    let h = Harness::with_config(|config| {
        config.metadata_freshness = std::time::Duration::from_millis(200);
    })
    .await;
    seed_tree(&h).await;
    start_walk(&h).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
```

with

```rust
    let h = Harness::with_short_freshness().await;
    seed_tree(&h).await;
    start_walk(&h).await;
    tokio::time::sleep(PAST_FRESHNESS).await;
```

- [ ] **Step 7: Imports and local constants.**
  - `emptied_folders.rs`: delete the local `/// Longer than the default metadata freshness (1 s): ...` doc line and `const PAST_FRESHNESS: Duration = Duration::from_millis(1100);` (`:14-15`), delete `use std::time::Duration;` (no other use), and change `use common::{Harness, p};` to `use common::{Harness, PAST_FRESHNESS, p};`.
  - `failures.rs`: delete `/// Past the metadata freshness window (1 s by default), so the next \`getattr\` asks again.` and `const PAST_FRESHNESS: Duration = Duration::from_millis(1100);` (`:206-207`); change `use common::{Harness, write_mode};` to `use common::{Harness, PAST_FRESHNESS, short_freshness, write_mode};`.
  - `read_small.rs`: delete `use std::time::Duration;` (no other use after the edits); change `use common::{Harness, p};` to `use common::{Harness, PAST_FRESHNESS, p, short_freshness};`.
  - `append.rs`, `namespace.rs`, `write.rs`, `prefetch.rs`: add `PAST_FRESHNESS` to the `use common::{..}` list.
  - `read_large.rs`: add `PAST_FRESHNESS, short_freshness` to the `use common::{..}` list (it becomes `use common::{Harness, PAST_FRESHNESS, short_freshness};`).
  - Then `cargo fmt --all` (it orders the lists).
  - Check: `grep -rn 'from_millis(1100)' crates/mindmount-mount/tests/it/` prints only `lookup.rs:55` and `prefetch.rs:96`.

- [ ] **Step 8: Run every changed module.**

```bash
for m in append emptied_folders read_small namespace read_large prefetch write failures; do
  cargo test -p mindmount-mount --test it "$m::" || break
done
```

Expected: all pass. Test count unchanged.

- [ ] **Step 9: Run the checks:** `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`.

- [ ] **Step 10: Commit**

```bash
git add crates/mindmount-mount/tests/common/mod.rs crates/mindmount-mount/tests/it/append.rs \
  crates/mindmount-mount/tests/it/emptied_folders.rs crates/mindmount-mount/tests/it/read_small.rs \
  crates/mindmount-mount/tests/it/namespace.rs crates/mindmount-mount/tests/it/read_large.rs \
  crates/mindmount-mount/tests/it/prefetch.rs crates/mindmount-mount/tests/it/write.rs \
  crates/mindmount-mount/tests/it/failures.rs
git commit -m "test(mount): wait past a short freshness window, not the 1 s default

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 35 (M10): Run the in-process race tests on a multi-thread runtime

**Files:**
- Modify the `#[tokio::test]` line above each of 11 tests in `tests/it/write.rs`, `tests/it/namespace.rs`, `tests/it/append.rs`, `tests/it/read_large.rs`, `tests/it/remote.rs`, `tests/it/failures.rs`

**Covers:** R-tests-10 (mount part)

**Interfaces:**
- Consumes: tokio's `rt-multi-thread` (the dev-dependency has `features = ["full", ...]`).
- Produces: nothing new.

On the default current-thread runtime, the `InodeLock`s, the file table's std mutexes and the request semaphore are never contended from two threads at once. These tests exist to check exactly that contention, so they move to four worker threads. All other tests stay on the default runtime. That includes `a_failed_read_ahead_nobody_reads_is_not_an_error`, whose wait relies on the current-thread runtime (see M8 Step 5).

- [ ] **Step 1: Change the attribute** from `#[tokio::test]` to `#[tokio::test(flavor = "multi_thread", worker_threads = 4)]` on:

| File | Test | Contended state |
|---|---|---|
| `write.rs` | `concurrent_opens_for_write_share_one_buffer` | InodeLock, one write state per file |
| `write.rs` | `getattr_during_an_upload_reports_the_size_being_written` | write state while an upload holds it |
| `namespace.rs` | `a_rename_waits_for_an_upload_in_flight_and_the_file_ends_up_at_the_new_name` | InodeLock (rename vs upload) |
| `namespace.rs` | `a_folder_rename_waits_for_an_upload_inside_it` | InodeLocks of a subtree |
| `namespace.rs` | `an_unlink_during_a_new_files_first_upload_leaves_nothing_on_the_server` | InodeLock (unlink vs upload) |
| `append.rs` | `an_open_waiting_on_a_state_that_becomes_lost_starts_afresh` | write state lock, lost state |
| `read_large.rs` | `concurrent_reads_of_one_chunk_send_one_request` | `chunk_fetches` joining |
| `read_large.rs` | `a_sequential_read_with_reads_in_flight_fetches_each_chunk_once` | `chunk_fetches`, read-ahead |
| `remote.rs` | `releases_its_permit_after_every_request` | request semaphore |
| `remote.rs` | `the_mount_never_has_more_than_max_in_flight_requests_outstanding` | request semaphore |
| `failures.rs` | `shutdown_saves_every_dirty_buffer_at_once` | concurrent saves at shutdown |

(11 tests: two in `write.rs`, three in `namespace.rs`, one in `append.rs`, two in `read_large.rs`, two in `remote.rs`, one in `failures.rs`.)

- [ ] **Step 2: Run each changed module five times in a row** to catch flakes:

```bash
for run in 1 2 3 4 5; do
  for m in write namespace append read_large remote failures; do
    cargo test -p mindmount-mount --test it "$m::" || exit 1
  done
done
```

Expected: all pass every run. If a test fails only on the multi-thread runtime, stop. Do not change production code in this theme: report the failing test and its output to the coordinator as a candidate bug (it goes to a GitHub issue), and leave that one test on the default runtime with a `// TODO(#issue)` only if the user agrees.

- [ ] **Step 3: Run the checks:** `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`.

- [ ] **Step 4: Commit**

```bash
git add crates/mindmount-mount/tests/it/write.rs crates/mindmount-mount/tests/it/namespace.rs \
  crates/mindmount-mount/tests/it/append.rs crates/mindmount-mount/tests/it/read_large.rs \
  crates/mindmount-mount/tests/it/remote.rs crates/mindmount-mount/tests/it/failures.rs
git commit -m "test(mount): run the in-process race tests on four worker threads

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 36 (M12): `WriteBuffer` checked against a byte-vector model

**Files:**
- Modify: `crates/mindmount-mount/src/buffer.rs`, `#[cfg(test)] mod tests` (insert before `fn buffer_holding`, `:508`)

**Covers:** R-tests-08 (mount part: `src/buffer.rs`)

**Interfaces:**
- Consumes: `WriteBuffer::{new, len, write_at, read_at, set_len, read_all, drop_front, append_from}` and `COPY_CHUNK_BYTES` (1 MiB, `buffer.rs:19`), all visible through `use super::*`.
- Produces: nothing new outside the test module. No new dependency: the review's `proptest` becomes a table of step sequences (binding rule 8).

The test applies each step to the buffer and to a plain `Vec<u8>` with the same meaning, then compares length and content after every step. The sequences cross the 1 MiB chunk size that `chunks_from`, `append_from` and `drop_front` copy by. The three hand-written tests above (`writes_past_the_end_...`, `append_from_turns_...`, `drop_front_keeps_...`) stay as readable examples, as the review asks.

- [ ] **Step 1: Count before.** `cargo test -p mindmount-mount --lib -- --list 2>/dev/null | grep -c ': test$'` (note it). `cargo test -p mindmount-mount --lib buffer::` (expect all pass).

- [ ] **Step 2: Insert the model test** in `src/buffer.rs`, directly before the line `    fn buffer_holding(dir: &tempfile::TempDir, len: usize) -> (WriteBuffer, Vec<u8>) {`:

```rust
    /// One step of `the_buffer_matches_a_byte_vector_model`. `WriteAt` and `AppendFrom` carry
    /// a length; their bytes come from `pattern`.
    #[derive(Debug, Clone, Copy)]
    enum Step {
        WriteAt(u64, usize),
        SetLen(u64),
        DropFront(u64),
        AppendFrom(usize),
        ReadAt(u64, u32),
    }

    fn pattern(len: usize, seed: usize) -> Vec<u8> {
        (0..len).map(|i| ((i + seed) % 251) as u8).collect()
    }

    #[test]
    fn the_buffer_matches_a_byte_vector_model() {
        const MIB: usize = COPY_CHUNK_BYTES;
        let cases: [(&str, &[Step]); 12] = [
            ("a write into an empty buffer", &[Step::WriteAt(0, 10)]),
            (
                "a write past the end leaves a zero gap",
                &[Step::WriteAt(0, 4), Step::WriteAt(10, 3)],
            ),
            (
                "an overwrite inside keeps the rest",
                &[Step::WriteAt(0, 8), Step::WriteAt(2, 3)],
            ),
            (
                "set_len shrinks, then grows with zeros",
                &[Step::WriteAt(0, 10), Step::SetLen(4), Step::SetLen(12)],
            ),
            (
                "drop_front inside the first chunk",
                &[Step::WriteAt(0, 100), Step::DropFront(30)],
            ),
            (
                "drop_front across chunk boundaries",
                &[Step::WriteAt(0, 3 * MIB + 17), Step::DropFront(MIB as u64 + 5)],
            ),
            (
                "drop_front of more than the length empties it",
                &[Step::WriteAt(0, 10), Step::DropFront(20)],
            ),
            (
                "a write after drop_front lands at the shifted offset",
                &[Step::WriteAt(0, 10), Step::DropFront(4), Step::WriteAt(6, 3)],
            ),
            (
                "append_from a buffer longer than two chunks",
                &[Step::WriteAt(0, 5), Step::AppendFrom(2 * MIB + 3)],
            ),
            (
                "append_from an empty buffer changes nothing",
                &[Step::WriteAt(0, 5), Step::AppendFrom(0)],
            ),
            (
                "read_at is clamped at the end and empty past it",
                &[
                    Step::WriteAt(0, 10),
                    Step::ReadAt(8, 10),
                    Step::ReadAt(10, 4),
                    Step::ReadAt(20, 4),
                ],
            ),
            (
                "read_at across a chunk boundary",
                &[Step::WriteAt(0, MIB + 10), Step::ReadAt(MIB as u64 - 5, 20)],
            ),
        ];
        for (description, steps) in cases {
            let dir = tempfile::tempdir().unwrap();
            let mut buffer = WriteBuffer::new(dir.path()).unwrap();
            let mut model: Vec<u8> = Vec::new();
            for (index, &step) in steps.iter().enumerate() {
                let at = format!("{description}, step {index}: {step:?}");
                match step {
                    Step::WriteAt(offset, len) => {
                        let data = pattern(len, index);
                        buffer.write_at(offset, &data).unwrap();
                        let (start, end) = (offset as usize, offset as usize + len);
                        if model.len() < end {
                            model.resize(end, 0);
                        }
                        model[start..end].copy_from_slice(&data);
                    }
                    Step::SetLen(len) => {
                        buffer.set_len(len).unwrap();
                        model.resize(len as usize, 0);
                    }
                    Step::DropFront(count) => {
                        buffer.drop_front(count).unwrap();
                        let cut = (count as usize).min(model.len());
                        model = model.split_off(cut);
                    }
                    Step::AppendFrom(len) => {
                        let data = pattern(len, index);
                        let mut other = WriteBuffer::new(dir.path()).unwrap();
                        other.write_at(0, &data).unwrap();
                        buffer.append_from(&other).unwrap();
                        model.extend_from_slice(&data);
                    }
                    Step::ReadAt(offset, size) => {
                        let start = (offset as usize).min(model.len());
                        let end = (offset as usize + size as usize).min(model.len());
                        assert_eq!(
                            &buffer.read_at(offset, size).unwrap()[..],
                            &model[start..end],
                            "{at}"
                        );
                    }
                }
                assert_eq!(buffer.len(), model.len() as u64, "length after {at}");
                // Compared with `==`, not `assert_eq!`: a failure would print megabytes.
                assert!(
                    buffer.read_all().unwrap()[..] == model[..],
                    "content after {at}"
                );
            }
        }
    }

```

- [ ] **Step 3: Run it.** `cargo test -p mindmount-mount --lib buffer::tests::the_buffer_matches_a_byte_vector_model`. Expected: PASS.

- [ ] **Step 4: Prove it can fail.** In `WriteBuffer::drop_front` (`src/buffer.rs:126-136`), temporarily change the last line `self.set_len(self.len - count)` to `self.set_len(self.len - count + 1)`. Run the same test. Expected: FAIL with `length after drop_front inside the first chunk, step 1: DropFront(30)` (left `71`, right `70`). Revert `src/buffer.rs` to Step 2's state. Then temporarily change `self.len = self.len.max(offset + data.len() as u64);` in `WriteBuffer::write_at` (`:50`) to `self.len = offset + data.len() as u64;`. Expected: FAIL with `length after an overwrite inside keeps the rest, step 1: WriteAt(2, 3)` (left `5`, right `8`). Revert.

- [ ] **Step 5: Run the module and compare the count.** `cargo test -p mindmount-mount --lib buffer::` (expect all pass); the `--list` count is Step 1's count + 1.

- [ ] **Step 6: Run the checks:** `cargo fmt --all`, `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `docker/dev/linux-check.sh`.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-mount/src/buffer.rs
git commit -m "test(mount): check WriteBuffer against a byte-vector model in a table test

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 37 (M11): `unreachable_core` cleans up its folder; narrow `dead_code`

**Files:**
- Modify: `crates/mindmount-mount/tests/common/mod.rs:1` (allow), `:257-267` (`unreachable_core`)
- Modify: `crates/mindmount-mount/tests/it/lookup.rs:85-89`, `crates/mindmount-mount/tests/it/failures.rs:282-284`
- Modify: `crates/mindmount-mount/tests/write_memory.rs:3`

**Covers:** R-tests-11 (mount site), R-tests-13 (mount part: the blanket `dead_code` allow)

**Interfaces:**
- Consumes: `tempfile` (a normal dependency of the mount crate).
- Produces: `pub struct UnreachableCore { pub core: MountCore, _cache: tempfile::TempDir }`; `pub fn unreachable_core() -> UnreachableCore` (was `-> MountCore`).

Run this task last in the section: the `dead_code` check needs every helper added by M3-M9 to have a user.

- [ ] **Step 1: Replace `unreachable_core` in `tests/common/mod.rs`.** Replace

```rust
/// A core whose server port refuses connections, with a short timeout and no retries.
pub fn unreachable_core() -> MountCore {
    let client = Client::with_config("http://127.0.0.1:9", Auth::open("t"), no_retry_config());
    let cache = std::env::temp_dir().join(format!("mindmount-mount-{}", uuid::Uuid::new_v4()));
    MountCore::new(
        MountConfig::new(FsPath::root(), cache, 1000, 1000),
        client,
        Arc::new(RecordingNotifier::default()),
    )
    .unwrap()
}
```

with

```rust
/// A core whose server port refuses connections, with a short timeout and no retries. Its
/// cache folder is removed when this is dropped.
pub struct UnreachableCore {
    pub core: MountCore,
    _cache: tempfile::TempDir,
}

pub fn unreachable_core() -> UnreachableCore {
    let client = Client::with_config("http://127.0.0.1:9", Auth::open("t"), no_retry_config());
    let cache = tempfile::tempdir().unwrap();
    let core = MountCore::new(
        MountConfig::new(FsPath::root(), cache.path().join("mount"), 1000, 1000),
        client,
        Arc::new(RecordingNotifier::default()),
    )
    .unwrap();
    UnreachableCore {
        core,
        _cache: cache,
    }
}
```

(Fields drop in order: the core first, which removes its own work folder, then the temp folder.)

- [ ] **Step 2: Update the two callers.**
  - `tests/it/lookup.rs`, `only_a_real_404_reports_absence`: replace `unreachable.lookup(ROOT_INO, "a").await,` with `unreachable.core.lookup(ROOT_INO, "a").await,`.
  - `tests/it/failures.rs`, `the_root_is_a_folder_while_the_server_was_never_reached`: replace

    ```rust
        let core = common::unreachable_core();
        let root = core.getattr(ROOT_INO).await.unwrap();
    ```

    with

    ```rust
        let unreachable = common::unreachable_core();
        let root = unreachable.core.getattr(ROOT_INO).await.unwrap();
    ```

- [ ] **Step 3: Prove nothing leaks.** Run

```bash
ls -d "${TMPDIR:-/tmp}"/mindmount-mount-* 2>/dev/null | wc -l     # note as LEFT_BEFORE
cargo test -p mindmount-mount --test it -- lookup::only_a_real_404_reports_absence failures::the_root_is_a_folder_while_the_server_was_never_reached
ls -d "${TMPDIR:-/tmp}"/mindmount-mount-* 2>/dev/null | wc -l     # expect LEFT_BEFORE (no new folder)
```

Expected: both tests pass and the count does not grow. (Before this task, each run added two `mindmount-mount-<uuid>` folders.)

- [ ] **Step 4: Narrow the `dead_code` allow (R-tests-13).** `tests/it/main.rs` compiles `common` once and every item is used there. Only `tests/write_memory.rs` uses a small part of it. Delete line 1 of `tests/common/mod.rs`

```rust
#![allow(dead_code)]

```

(the attribute and the blank line after it), and in `tests/write_memory.rs` replace `mod common;` with

```rust
#[allow(dead_code)] // this binary uses only a few of the shared helpers
mod common;
```

- [ ] **Step 5: Run the checks.** `cargo fmt --all`, `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`. Expected: clean. If clippy reports an unused item in `common` for the `it` binary, the item has no test using it. Delete it, unless another section's task in this plan still adds its user (then reorder).

- [ ] **Step 6: Run the affected binaries.** `cargo test -p mindmount-mount --test it lookup::`, `... failures::`, `cargo test -p mindmount-mount --test write_memory`. Expected: all pass.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-mount/tests/common/mod.rs crates/mindmount-mount/tests/it/lookup.rs \
  crates/mindmount-mount/tests/it/failures.rs crates/mindmount-mount/tests/write_memory.rs
git commit -m "test(mount): remove unreachable_core's temp folder, narrow the dead_code allow

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### End of section: full mount checks

- [ ] `cargo test -p mindmount-mount` (lib, `it`, `write_memory`). Expected: all pass. The `it` count is the start count + 5 (M2) − 1 (M4); the lib count is the start count − 6 (M2) + 1 (M12); the adapter tests in Linux: −1 + 1 (M7).
- [ ] `docker/dev/linux-check.sh`. Expected: passes.
- [ ] Binding rule 6: `docker/mount-e2e/run.sh --bench` after the mount tasks of the theme (no kernel-path change in this section; M1 is the only `src` change outside `#[cfg(test)]` and is a cfg gate).

---

### Task 38 (C1): proto query structs: one table test that pins every wire name

**Files:**
- Modify: `crates/mindmount-proto/src/wire.rs:93-181` (the `tests` module)

**Covers:** P-T02

**Interfaces:**
- Consumes: `StatQuery`, `PathQuery`, `ListQuery`, `TreeQuery`, `VersionsQuery`, `ChangesQuery`
  (`wire.rs:46-91`), `ChangeOp` (`types.rs:41`), dev-dependency `serde_urlencoded`.
- Produces: test-local `fn encoded(query: impl Serialize) -> String` and
  `fn at(raw: &str) -> DateTime<Utc>` inside `wire::tests`. Nothing outside the module.

- [ ] **Step 1: Record the test count before the merge**

Run: `cargo test -p mindmount-proto wire::tests::`
Expected: `test result: ok. 7 passed`

- [ ] **Step 2: Replace the five query tests with one table test**

In `crates/mindmount-proto/src/wire.rs`, replace lines 97-158 (from `#[test] fn tree_query_leaves_out_unset_limits` through the end of `fn changes_query_omits_absent_fields`) with:

```rust
    fn encoded(query: impl Serialize) -> String {
        serde_urlencoded::to_string(query).unwrap()
    }

    fn at(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .unwrap()
            .with_timezone(&Utc)
    }

    /// Every field set, against a literal query string. The server's OpenAPI query parameters
    /// are hand-written strings (`api/search.rs`, `api/browse.rs`), so a renamed field would
    /// desync them without this pin.
    #[test]
    fn every_query_field_has_its_wire_name() {
        let cases = [
            (
                "stat",
                encoded(StatQuery {
                    path: "/a b".into(),
                }),
                "path=%2Fa+b",
            ),
            ("path", encoded(PathQuery { path: "/a".into() }), "path=%2Fa"),
            (
                "list",
                encoded(ListQuery {
                    path: "/a".into(),
                    cursor: Some("c1".into()),
                    limit: Some(5),
                }),
                "path=%2Fa&cursor=c1&limit=5",
            ),
            (
                "list without its options",
                encoded(ListQuery {
                    path: "/a".into(),
                    cursor: None,
                    limit: None,
                }),
                "path=%2Fa",
            ),
            (
                "tree",
                encoded(TreeQuery {
                    path: "/a".into(),
                    depth: Some(2),
                    per_dir: Some(3),
                    limit: Some(4),
                }),
                "path=%2Fa&depth=2&per_dir=3&limit=4",
            ),
            (
                "versions by path",
                encoded(VersionsQuery {
                    path: Some("/a".into()),
                    node_id: None,
                }),
                "path=%2Fa",
            ),
            (
                "versions by node id",
                encoded(VersionsQuery {
                    path: None,
                    node_id: Some(Uuid::from_u128(1)),
                }),
                "node_id=00000000-0000-0000-0000-000000000001",
            ),
            (
                "changes",
                encoded(ChangesQuery {
                    path: "/a".into(),
                    recursive: true,
                    since: Some(at("2026-01-02T03:04:05Z")),
                    until: Some(at("2026-01-02T04:05:06Z")),
                    actor: Some("ann".into()),
                    op: Some(ChangeOp::Write),
                    cursor: Some(7),
                    limit: Some(10),
                }),
                "path=%2Fa&recursive=true&since=2026-01-02T03%3A04%3A05Z\
                 &until=2026-01-02T04%3A05%3A06Z&actor=ann&op=write&cursor=7&limit=10",
            ),
        ];
        for (name, actual, expected) in cases {
            assert_eq!(actual, expected, "{name}");
        }
    }
```

`Serialize`, `Uuid`, `DateTime`, `Utc` and `ChangeOp` come in through the module's existing `use super::*;` (the parent module imports them at `wire.rs:4-8`).

- [ ] **Step 3: Use the shared `at` in the kept time-range test**

In `fn changes_query_encodes_its_time_range_and_op` (was `wire.rs:160-181`, now just below the new test), delete the local closure:

```rust
        let at = |raw: &str| {
            DateTime::parse_from_rfc3339(raw)
                .unwrap()
                .with_timezone(&Utc)
        };
```

The rest of that test stays as it is; its `at(..)` calls now use the module function.

- [ ] **Step 4: Prove the table catches a renamed field**

Temporarily add a rename above `pub per_dir: Option<usize>,` at `wire.rs:82`:

```rust
    #[serde(rename = "perDir")]
    pub per_dir: Option<usize>,
```

Run: `cargo test -p mindmount-proto wire::tests::every_query_field_has_its_wire_name`
Expected: FAIL with
```
assertion `left == right` failed: tree
  left: "path=%2Fa&depth=2&perDir=3&limit=4"
 right: "path=%2Fa&depth=2&per_dir=3&limit=4"
```
Revert the rename (`git diff crates/mindmount-proto/src/wire.rs` must show only test-module changes).

- [ ] **Step 5: Run the module**

Run: `cargo test -p mindmount-proto wire::tests::`
Expected: `test result: ok. 3 passed` (7 before, minus the 5 merged tests, plus the table test).

- [ ] **Step 6: Lint**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`
Expected: no output from fmt, clippy finishes without warnings. If fmt reports a diff, run `cargo fmt --all` and check again.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-proto/src/wire.rs
git commit -m "test(proto): one table test pins every query wire name

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 39 (C2): delete `files_pattern_extends_the_files_prefix`

**Files:**
- Modify: `crates/mindmount-proto/src/wire.rs` (the last test of the `tests` module, was lines 183-186)

**Covers:** P-T03

**Interfaces:**
- Consumes: nothing. Produces: nothing.

- [ ] **Step 1: Name the covering tests**

The test asserts `routes::FILES_PATTERN.starts_with(routes::FILES_PREFIX)`. The server routes on
`FILES_PATTERN` and strips `FILES_PREFIX` (`crates/mindmount-server/src/api/extract.rs:150`); the
client builds file URLs from `FILES_PREFIX`. If they diverge, every file round trip through the
client fails, for example `crates/mindmount-server/tests/it/client_routes.rs:32-33` (a `put` then
a `get` through `TestServer::client`).

- [ ] **Step 2: Delete the test**

Remove from `crates/mindmount-proto/src/wire.rs`:

```rust

    #[test]
    fn files_pattern_extends_the_files_prefix() {
        assert!(routes::FILES_PATTERN.starts_with(routes::FILES_PREFIX));
    }
```

- [ ] **Step 3: Run both modules**

Run: `cargo test -p mindmount-proto wire::tests::`
Expected: `test result: ok. 2 passed`

Run: `cargo test -p mindmount-server --test it client_routes::`
Expected: all pass (needs Docker).

- [ ] **Step 4: Lint**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`
Expected: clean.

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-proto/src/wire.rs
git commit -m "test(proto): drop the route-prefix test every file route already covers

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 40 (C3): assert the root cases of `FsPath::rebase`

**Files:**
- Modify: `crates/mindmount-proto/src/path.rs` (tests module; add a test after `rebases_and_compares_subtrees`, line 372)

**Covers:** P-T04, R-tests-08 (the `rebase` part)

**Interfaces:**
- Consumes: `FsPath::rebase(&self, from: &FsPath, to: &FsPath) -> FsPath` (`path.rs:187`), test helper `p(raw: &str) -> FsPath` (`path.rs:262`).
- Produces: nothing.

This task does not change behaviour. It asserts only the root cases production reaches. The
unreachable `FsPath::root().rebase(&root, &p("/z"))`, which returns the invalid `FsPath("/z/")`,
is left out (see the notes: a GitHub issue).

- [ ] **Step 1: Add the test**

Insert after the closing `}` of `fn rebases_and_compares_subtrees` (`path.rs:372`):

```rust

    #[test]
    fn rebases_onto_and_from_the_root() {
        let root = FsPath::root();
        // A link to `/`: the resolver rebases from the link onto the root.
        assert_eq!(p("/l/x").rebase(&p("/l"), &root), p("/x"));
        assert_eq!(p("/l").rebase(&p("/l"), &root), root);
        // A read-batch whose prefix resolves to `/`: rows are rebased from the root.
        assert_eq!(p("/a/b").rebase(&root, &p("/z")), p("/z/a/b"));
        assert_eq!(p("/a").rebase(&root, &root), p("/a"));
    }
```

(Callers: `crates/mindmount-server/src/store/resolver.rs:191` for the link case;
`crates/mindmount-server/src/store/batch/read.rs:415` and `:480` for the read-batch case.)

- [ ] **Step 2: Prove the `to` root branch is asserted**

Temporarily change `path.rs:196` from

```rust
        let base = if to.is_root() { "" } else { to.as_str() };
```
to
```rust
        let base = to.as_str();
```

Run: `cargo test -p mindmount-proto path::tests::rebases_onto_and_from_the_root`
Expected: FAIL with
```
assertion `left == right` failed
  left: FsPath("//x")
 right: FsPath("/x")
```
Revert.

- [ ] **Step 3: Prove the `from` root branch is asserted**

Temporarily change `path.rs:188-192` from

```rust
        let rest = if from.is_root() {
            &self.0[..]
        } else {
            &self.0[from.0.len()..]
        };
```
to
```rust
        let rest = &self.0[from.0.len()..];
```

Run: `cargo test -p mindmount-proto path::tests::rebases_onto_and_from_the_root`
Expected: FAIL with `left: FsPath("/za/b")` and `right: FsPath("/z/a/b")`.
Revert. `git diff crates/mindmount-proto/src/path.rs` must show only the new test.

- [ ] **Step 4: Run the module**

Run: `cargo test -p mindmount-proto path::tests::`
Expected: `test result: ok. 12 passed`

- [ ] **Step 5: Lint**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`
Expected: clean.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-proto/src/path.rs
git commit -m "test(proto): assert rebase onto and from the root

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 41 (C4): path invariants as table tests (URL tail round trip, descendant bounds)

**Files:**
- Modify: `crates/mindmount-proto/src/path.rs` (tests module: replace `encodes_url_tail_round_trip` at lines 324-329; add a test after `computes_descendant_bounds`, line 362)

**Covers:** R-tests-08 (proto parts; table tests instead of proptest, binding rule 8)

**Interfaces:**
- Consumes: `FsPath::to_url_tail`, `FsPath::from_url_tail`, `FsPath::descendant_bounds`, `FsPath::is_same_or_descendant_of`, test helper `p`.
- Produces: nothing.

- [ ] **Step 1: Turn the one-sample round trip into a table**

Replace `path.rs:324-329`:

```rust
    #[test]
    fn encodes_url_tail_round_trip() {
        let path = p("/a b/c#d?e%f/ü.md");
        assert_eq!(FsPath::from_url_tail(&path.to_url_tail()).unwrap(), path);
        assert_eq!(FsPath::root().to_url_tail(), "");
    }
```
with
```rust
    #[test]
    fn url_tail_round_trips_every_valid_path() {
        for raw in [
            "/",
            "/a",
            "/a b/c#d?e%f/ü.md",
            "/100%25",
            "/%2F",
            "/a+b",
            "/x[1]{2}|^`\"<>\\",
            "/tab\there",
        ] {
            let path = p(raw);
            assert_eq!(
                FsPath::from_url_tail(&path.to_url_tail()),
                Ok(path),
                "{raw}"
            );
        }
        assert_eq!(FsPath::root().to_url_tail(), "");
    }
```

- [ ] **Step 2: Add the bounds property as a table**

Insert after the closing `}` of `fn computes_descendant_bounds` (`path.rs:362`):

```rust

    /// The server's subtree queries select `lo < path < hi` in byte order (`COLLATE "C"`), so
    /// the bounds must hold exactly the descendants, never the base itself.
    #[test]
    fn descendant_bounds_hold_exactly_the_descendants() {
        let candidates = [
            "/", "/0", "/a", "/a-", "/a.md", "/a/b", "/a/b/c", "/a0", "/ab", "/a b", "/a b/x",
            "/b", "/~",
        ];
        for base in ["/", "/a", "/a b"] {
            let base = p(base);
            let (lo, hi) = base.descendant_bounds();
            for raw in candidates {
                let inside = lo.as_str() < raw && raw < hi.as_str();
                let descendant = raw != base.as_str() && p(raw).is_same_or_descendant_of(&base);
                assert_eq!(inside, descendant, "{raw} under {base}");
            }
        }
    }
```

- [ ] **Step 3: Prove the round trip table can fail**

Temporarily delete `.add(b'%')` from `SEGMENT_ESCAPES` (`path.rs:15`).
Run: `cargo test -p mindmount-proto path::tests::url_tail_round_trips_every_valid_path`
Expected: FAIL with the message `/100%25` (left `Ok(FsPath("/100%"))`, right `Ok(FsPath("/100%25"))`). The earlier row `/a b/c#d?e%f/ü.md` still passes, because a bare `%f` is left as it is by the decoder; that is why the table needs `/100%25`. Revert.

- [ ] **Step 4: Prove the bounds table can fail**

Temporarily change `path.rs:179` from `(format!("{}/", self.0), format!("{}0", self.0))` to `(format!("{}/", self.0), format!("{}1", self.0))`.
Run: `cargo test -p mindmount-proto path::tests::descendant_bounds_hold_exactly_the_descendants`
Expected: FAIL with `left: true`, `right: false` and the message `/a0 under /a`. Revert. `git diff crates/mindmount-proto/src/path.rs` must show only test changes.

- [ ] **Step 5: Run the module**

Run: `cargo test -p mindmount-proto path::tests::`
Expected: `test result: ok. 13 passed`

- [ ] **Step 6: Lint**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`
Expected: clean (run `cargo fmt --all` first if the candidate array wraps differently).

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-proto/src/path.rs
git commit -m "test(proto): table tests for the URL tail round trip and the descendant bounds

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 42 (C5): client: one header test on `Client::request`, replacing the setter tests

**Files:**
- Modify: `crates/mindmount-client/src/transport.rs:381-418` (the `tests` module)
- Modify: `crates/mindmount-client/src/auth.rs:173-222` (delete the `tests` module)

**Covers:** CC-T02

**Interfaces:**
- Consumes: `Client::new(base_url, auth) -> Client`, `pub(crate) fn Client::request(&self, Method, &str) -> reqwest::RequestBuilder` (`transport.rs:184`), `Auth::open`, `Auth::as_principal`, `Auth::with_groups`, `Auth::Bearer`, `Auth::TokenFile`, header constants `TENANT_HEADER`, `PRINCIPAL_HEADER`, `GROUPS_HEADER` (imported at `transport.rs:5-7`).
- Produces: test-local `fn sent_headers(auth: Auth) -> Vec<(String, String)>` in `transport::tests`.

No scope case: `with_scope` is removed in theme 2 (CC-D05).

- [ ] **Step 1: Record the counts**

Run: `cargo test -p mindmount-client --lib`
Expected: passes; note the total (`auth::tests` 3, `transport::tests` 3).

- [ ] **Step 2: Add the header test**

In `crates/mindmount-client/src/transport.rs`, change the module's imports (lines 383-385) from

```rust
    use mindmount_proto::api::GrepLine;

    use super::*;
```
to
```rust
    use std::path::PathBuf;

    use mindmount_proto::api::GrepLine;

    use super::*;
```

and append before the module's closing `}` (after `backoff_without_delays_does_not_pause`, line 417):

```rust

    /// The headers `request` puts on a request for `auth`, sorted by name. A token file's
    /// header is set per attempt by `AuthState`, not here.
    fn sent_headers(auth: Auth) -> Vec<(String, String)> {
        let request = Client::new("http://x", auth)
            .request(Method::GET, "/")
            .build()
            .unwrap();
        let mut headers: Vec<_> = request
            .headers()
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
            .collect();
        headers.sort();
        headers
    }

    #[test]
    fn each_auth_mode_sends_its_headers() {
        let cases = [
            ("open as root", Auth::open("t"), vec![(TENANT_HEADER, "t")]),
            (
                "open as a principal in groups",
                Auth::open("t").as_principal("ann").with_groups(["a", "b"]),
                vec![
                    (GROUPS_HEADER, "a,b"),
                    (PRINCIPAL_HEADER, "ann"),
                    (TENANT_HEADER, "t"),
                ],
            ),
            (
                "bearer",
                Auth::Bearer("tok".into()),
                vec![("authorization", "Bearer tok")],
            ),
            (
                "token file",
                Auth::TokenFile(PathBuf::from("/no/such/token")),
                vec![],
            ),
        ];
        for (name, auth, expected) in cases {
            let expected: Vec<(String, String)> = expected
                .into_iter()
                .map(|(header, value)| (header.to_owned(), value.to_owned()))
                .collect();
            assert_eq!(sent_headers(auth), expected, "{name}");
        }
    }
```

(`reqwest::RequestBuilder::build` adds no default headers; the client's defaults are merged only at send time. The sort order is `x-mindmount-groups` < `x-mindmount-principal` < `x-mindmount-tenant`.)

- [ ] **Step 3: Prove it catches a wrong groups encoding**

Temporarily change `transport.rs:203` from `groups.join(",")` to `groups.join(";")`.
Run: `cargo test -p mindmount-client --lib transport::tests::each_auth_mode_sends_its_headers`
Expected: FAIL with `assertion `left == right` failed: open as a principal in groups` and `"a;b"` on the left. Revert.

- [ ] **Step 4: Delete the setter tests**

Delete `crates/mindmount-client/src/auth.rs:173-222` (the whole `#[cfg(test)] mod tests { ... }` block with `open_defaults_to_root_without_groups_or_scope`, `builders_set_their_field_on_open_mode`, `builders_leave_other_modes_alone`), and the blank line before it, so the file ends after `impl<'a> AuthState<'a> { ... }` at line 171.

Covering: the "open as root" row covers `open_defaults_to_root_without_groups_or_scope` (no principal or groups header); the "open as a principal in groups" row covers `builders_set_their_field_on_open_mode` for principal and groups, through the header they exist for. `builders_leave_other_modes_alone` is dropped by the spec (1B, CC-T02): it pins the silent no-op that theme 2 removes (CC-D05).

- [ ] **Step 5: Run the crate's unit tests**

Run: `cargo test -p mindmount-client --lib`
Expected: passes, with `transport::tests` 4 and no `auth::tests` (total: 3 fewer, 1 more than step 1).

- [ ] **Step 6: Lint**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`
Expected: clean.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-client/src/transport.rs crates/mindmount-client/src/auth.rs
git commit -m "test(client): assert the auth headers a request carries, not the setters

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 43 (C6): CLI harness: rename `Ran::ok()` to `assert_success()`

**Files:**
- Modify: `crates/mindmount-cli/tests/it/harness.rs:52-61`
- Modify: `crates/mindmount-cli/tests/it/admin.rs`, `basics.rs`, `cat.rs`, `every_command.rs`, `files.rs` (every `.ok()` call; 80 sites, all on a `Ran`)

**Covers:** R-tests-14

**Interfaces:**
- Produces: `pub fn assert_success(self) -> Self` on `Ran` (replaces `pub fn ok(self) -> Self`). Tasks C8 and later use `assert_success()`.

- [ ] **Step 1: Record the count**

Run: `cargo test -p mindmount-cli --test it`
Expected: `test result: ok. 26 passed`

- [ ] **Step 2: Rename the method**

In `crates/mindmount-cli/tests/it/harness.rs` change

```rust
    /// Asserts exit status 0.
    pub fn ok(self) -> Self {
```
to
```rust
    /// Asserts exit status 0.
    pub fn assert_success(self) -> Self {
```

- [ ] **Step 3: Rename the calls**

Every `.ok()` in these five files is `Ran::ok` (checked: each follows `.await`). Run:

```bash
cd /Users/orlevi/work_dev/mindmount/crates/mindmount-cli/tests/it
sed -i '' 's/\.ok()/.assert_success()/g' admin.rs basics.rs cat.rs every_command.rs files.rs
grep -c 'assert_success()' admin.rs basics.rs cat.rs every_command.rs files.rs
grep -n '\.ok()' *.rs
```
Expected: counts `admin.rs:22`, `basics.rs:12`, `cat.rs:12`, `every_command.rs:11`, `files.rs:23` (80 total), and the last grep prints nothing. (On Linux, `sed -i` takes no `''`.)

- [ ] **Step 4: Format**

Run: `cargo fmt --all` (longer lines rewrap), then `cargo fmt --all --check`.
Expected: the check is clean.

- [ ] **Step 5: Run the binary**

Run: `cargo test -p mindmount-cli --test it`
Expected: `test result: ok. 26 passed` (same count as step 1).

- [ ] **Step 6: Lint**

Run: `cargo clippy --all-targets -- -D warnings` and `docker/dev/linux-check.sh`
Expected: both clean.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-cli/tests/it/harness.rs crates/mindmount-cli/tests/it/admin.rs crates/mindmount-cli/tests/it/basics.rs crates/mindmount-cli/tests/it/cat.rs crates/mindmount-cli/tests/it/every_command.rs crates/mindmount-cli/tests/it/files.rs
git commit -m "test(cli): rename Ran::ok to assert_success, which says what it does

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 44 (C7): CLI harness: JWT server and issuer from the testkit, no blanket `dead_code`

**Files:**
- Modify: `crates/mindmount-cli/tests/it/harness.rs:1-42` (imports, constants, `Issuer`) and `:77-107` (`Fs::jwt`)
- Modify: `crates/mindmount-cli/tests/it/admin.rs:1` and `:7-8` (the only user of the JWT harness)
- Modify: `crates/mindmount-cli/Cargo.toml` (dev-dependency `uuid`, now unused)
- Modify: `Cargo.lock` (follows the `Cargo.toml` change)

**Covers:** R-tests-06 (CLI part: the harness `Issuer` and key setup were a near copy of the server's `JwtIssuer`), R-tests-11 (CLI site: the hand-removed temp key file goes away with the copy), R-tests-13 (CLI site)

**Interfaces:**
- Consumes (from Task 1 (S1), `mindmount-testkit`): `TestServer::spawn_jwt() -> (TestServer, JwtIssuer)`; `JwtIssuer::token(&self, tenant: &str, subject: &str, scope: &str, paths: Option<&[&str]>) -> String`; `ADMIN_SCOPES` (`"fs:read fs:write fs:admin"`), `READ_WRITE_SCOPES` (`"fs:read fs:write"`). `spawn_jwt` removes its key file on drop, also on a panic (S1's `RemovedOnDrop`).
- Consumes: `Ran::assert_success()` (Task 43 (C6)).
- Produces: `Fs::jwt() -> (Fs, mindmount_testkit::JwtIssuer)` (was `(Fs, Issuer)`). The harness's `Issuer`, `ISSUER`, `AUDIENCE`, `TOKEN_TTL_SECS`, `ADMIN_SCOPE` and `USER_SCOPE` are removed.

This task must run after Task 1 (S1).

- [ ] **Step 1: Record the count**

Run: `cargo test -p mindmount-cli --test it`
Expected: `test result: ok. 26 passed`

- [ ] **Step 2: Replace the harness's own issuer with the testkit's**

In `crates/mindmount-cli/tests/it/harness.rs`, replace lines 1-42:

```rust
#![allow(dead_code)]

use std::process::Stdio;

use mindmount_server::auth::dev::{TokenRequest, generate_keypair, mint_token};
use mindmount_server::config::{AuthConfig, AuthMode, IssuerConfig};
use mindmount_testkit::TestServer;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const ISSUER: &str = "mindmount-cli-test";
const AUDIENCE: &str = "mindmount-cli-test";
const TOKEN_TTL_SECS: i64 = 3600;
pub const ADMIN_SCOPE: &str = "fs:read fs:write fs:admin";
pub const USER_SCOPE: &str = "fs:read fs:write";

/// The CLI pointed at one test server, as one caller.
pub struct Fs {
    pub server: TestServer,
    token: Option<String>,
}

/// Signs tokens the server of `Fs::jwt` trusts.
pub struct Issuer {
    private_pem: String,
}

impl Issuer {
    pub fn token(&self, tenant: &str, subject: &str, scope: &str) -> String {
        let request = TokenRequest {
            issuer: ISSUER.to_owned(),
            audience: AUDIENCE.to_owned(),
            tenant: tenant.to_owned(),
            subject: subject.to_owned(),
            groups: Vec::new(),
            scope: scope.to_owned(),
            paths: None,
            expires_at: chrono::Utc::now().timestamp() + TOKEN_TTL_SECS,
        };
        mint_token(&self.private_pem, &request).expect("mint token")
    }
}
```

with

```rust
use std::process::Stdio;

use mindmount_testkit::{JwtIssuer, TestServer};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// The CLI pointed at one test server, as one caller.
pub struct Fs {
    pub server: TestServer,
    token: Option<String>,
}
```

Dropping `#![allow(dead_code)]` is safe: every remaining harness item has a caller (`Fs::jwt`, `as_token` in `admin.rs`; `stdout_bytes` in `cat.rs`; `run_stdin`, `json`, `code`, `stderr`, `Fs::open` in several files).

- [ ] **Step 3: `Fs::jwt` uses `TestServer::spawn_jwt`**

Replace `Fs::jwt` (was lines 77-107):

```rust
    pub async fn jwt() -> (Self, Issuer) {
        let keys = generate_keypair();
        let public_key_file =
            std::env::temp_dir().join(format!("mindmount-cli-test-{}.pem", uuid::Uuid::new_v4()));
        std::fs::write(&public_key_file, &keys.public_pem).expect("write public key");
        let server = TestServer::spawn_with(|config| {
            config.auth = AuthConfig {
                mode: AuthMode::Jwt,
                issuers: vec![IssuerConfig {
                    issuer: ISSUER.to_owned(),
                    audience: AUDIENCE.to_owned(),
                    jwks_url: None,
                    public_key_file: Some(public_key_file.clone()),
                    hs256_secret_env: None,
                }],
                allow_hs256: false,
            };
        })
        .await;
        let _ = std::fs::remove_file(&public_key_file);
        let fs = Self {
            server,
            token: None,
        };
        (
            fs,
            Issuer {
                private_pem: keys.private_pem,
            },
        )
    }
```

with

```rust
    /// A server in JWT mode, and the issuer whose tokens it accepts (see `as_token`).
    pub async fn jwt() -> (Self, JwtIssuer) {
        let (server, issuer) = TestServer::spawn_jwt().await;
        let fs = Self {
            server,
            token: None,
        };
        (fs, issuer)
    }
```

- [ ] **Step 4: `admin.rs` uses the testkit scopes**

In `crates/mindmount-cli/tests/it/admin.rs`, replace line 1

```rust
use crate::harness::{ADMIN_SCOPE, Fs, USER_SCOPE};
```
with
```rust
use mindmount_testkit::{ADMIN_SCOPES, READ_WRITE_SCOPES};

use crate::harness::Fs;
```

and lines 7-8

```rust
    let admin = server.as_token(issuer.token(&tenant, "admin", ADMIN_SCOPE));
    let bob = server.as_token(issuer.token(&tenant, "bob", USER_SCOPE));
```
with
```rust
    let admin = server.as_token(issuer.token(&tenant, "admin", ADMIN_SCOPES, None));
    let bob = server.as_token(issuer.token(&tenant, "bob", READ_WRITE_SCOPES, None));
```

(The scope strings are the same as before. The issuer and audience names change from `mindmount-cli-test` to the testkit's, which only the server and the issuer see: the CLI just passes the token with `--token`.)

- [ ] **Step 5: Remove the unused `uuid` dev-dependency**

`uuid::Uuid::new_v4()` in the old `jwt` was the only `uuid` use in the CLI's tests. Run `grep -rn uuid crates/mindmount-cli/src crates/mindmount-cli/tests`; expected: no output. Delete this line from `[dev-dependencies]` in `crates/mindmount-cli/Cargo.toml`:

```toml
uuid = { version = "1.29.0", features = ["v4"] }
```

Run: `cargo check -p mindmount-cli --tests` (updates `Cargo.lock`), then `git diff Cargo.lock`.
Expected: only `"uuid",` removed from the `mindmount-cli` package's dependency list.

- [ ] **Step 6: Run the JWT test, then the binary**

Run: `cargo test -p mindmount-cli --test it admin::acl_lock_grant_and_clear_as_seen_by_a_user`
Expected: `1 passed` (the only caller of `Fs::jwt`).
Run: `cargo test -p mindmount-cli --test it`
Expected: `26 passed` (same count as step 1).

- [ ] **Step 7: Lint**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings` and `docker/dev/linux-check.sh`
Expected: clean, with no `dead_code` warning from `harness.rs`. (`linux-check.sh` uses `--locked`, so the `Cargo.lock` change must be in place.)

- [ ] **Step 8: Commit**

```bash
git add crates/mindmount-cli/tests/it/harness.rs crates/mindmount-cli/tests/it/admin.rs crates/mindmount-cli/Cargo.toml Cargo.lock
git commit -m "test(cli): JWT server and issuer from the testkit; no blanket dead_code allow

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 45 (C8): CLI: set anchors with `anchor set`, and narrow the anchor test to its own assertion

**Files:**
- Modify: `crates/mindmount-cli/tests/it/admin.rs:98-110`
- Modify: `crates/mindmount-cli/tests/it/cat.rs:39-48`
- Modify: `crates/mindmount-cli/tests/it/files.rs:84-91`

**Covers:** CC-T03

**Interfaces:**
- Consumes: `Ran::assert_success()` (Task C6).
- Produces: test `anchor_rm_names_the_removed_anchor` in `admin.rs` (replaces `anchor_set_turns_snapshots_on`).

(Line numbers are from before Task C6; C6's reformat may shift them by a few lines. Find the blocks by the text shown.)

- [ ] **Step 1: Record the counts**

Run: `cargo test -p mindmount-cli --test it -- admin:: cat:: files::`
Expected: `16 passed` (admin 5, cat 5, files 6).

- [ ] **Step 2: Narrow the anchor test**

Its snapshot half (anchor with snapshots on, two puts, a non-empty `versions`) is covered by `every_command_runs_in_text_and_json` (`crates/mindmount-cli/tests/it/every_command.rs:43-56`: `anchor set /w --snapshots on`, two puts, then `versions[..].last().unwrap()` fails if there is no snapshot) and `snapshot_count` (`every_command.rs:135-140`, asserted `> 0` at `:127-130`). Its `{"anchor_removed": ...}` assertion is the only pin of that key (README "anchor rm"). In `admin.rs`, replace

the whole `async fn anchor_set_turns_snapshots_on` with its `#[tokio::test]` (lines 98-110 before C6; after C6 its `.ok()` calls read `.assert_success()` and rustfmt may have rewrapped them, so find it by name). Before C6 it read:

```rust
#[tokio::test]
async fn anchor_set_turns_snapshots_on() {
    let fs = Fs::open().await;
    fs.run(&["anchor", "set", "/n", "--snapshots", "on"])
        .await
        .ok();
    fs.run_stdin(&["put", "-", "/n/p.md"], b"one").await.ok();
    fs.run_stdin(&["put", "-", "/n/p.md"], b"two").await.ok();
    let versions = fs.run(&["--json", "versions", "/n/p.md"]).await.ok().json();
    assert!(!versions["versions"].as_array().unwrap().is_empty());
    let removed = fs.run(&["--json", "anchor", "rm", "/n"]).await.ok().json();
    assert_eq!(removed, serde_json::json!({"anchor_removed": "/n"}));
}
```

Replace it with

```rust
#[tokio::test]
async fn anchor_rm_names_the_removed_anchor() {
    let fs = Fs::open().await;
    fs.run(&["anchor", "set", "/n"]).await.assert_success();
    let removed = fs
        .run(&["--json", "anchor", "rm", "/n"])
        .await
        .assert_success()
        .json();
    assert_eq!(removed, serde_json::json!({"anchor_removed": "/n"}));
}
```

- [ ] **Step 3: `cat.rs`: set the anchor through the CLI**

In `at_reads_a_snapshot`, replace

```rust
    // Snapshots are kept only under an anchor that turns them on; the admin API is used
    // directly here because `anchor set` arrives in Task 7.
    fs.server
        .client()
        .put_anchor(&mindmount_proto::api::PutAnchorRequest {
            path: mindmount_testkit::p("/n"),
            snapshots: Some(true),
        })
        .await
        .unwrap();
```
with
```rust
    fs.run(&["anchor", "set", "/n", "--snapshots", "on"])
        .await
        .assert_success();
```

- [ ] **Step 4: `files.rs`: set the anchor through the CLI**

In `versions_and_restore`, replace

```rust
    fs.server
        .client()
        .put_anchor(&mindmount_proto::api::PutAnchorRequest {
            path: mindmount_testkit::p("/n"),
            snapshots: Some(true),
        })
        .await
        .unwrap();
```
with
```rust
    fs.run(&["anchor", "set", "/n", "--snapshots", "on"])
        .await
        .assert_success();
```

- [ ] **Step 5: Prove the moved key assertion still bites**

Temporarily rename `AnchorRemoved(FsPath),` to `AnchorGone(FsPath),` in `crates/mindmount-cli/src/output.rs:127` and its use in `crates/mindmount-cli/src/commands/admin.rs` (`grep -n AnchorRemoved crates/mindmount-cli/src/commands/admin.rs` gives the line).
Run: `cargo test -p mindmount-cli --test it admin::anchor_rm_names_the_removed_anchor`
Expected: FAIL; left `Object {"anchor_gone": String("/n")}`, right `Object {"anchor_removed": String("/n")}`. Revert both files.

- [ ] **Step 6: Run the modules**

Run: `cargo test -p mindmount-cli --test it -- admin:: cat:: files::`
Expected: `16 passed` (same count: the anchor test is narrowed and renamed, not removed).

- [ ] **Step 7: Lint**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings` and `docker/dev/linux-check.sh`
Expected: clean.

- [ ] **Step 8: Commit**

```bash
git add crates/mindmount-cli/tests/it/admin.rs crates/mindmount-cli/tests/it/cat.rs crates/mindmount-cli/tests/it/files.rs
git commit -m "test(cli): set anchors with anchor set; keep only the anchor_removed check

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 46 (C9): CLI: delete the `ls` path-parse test

**Files:**
- Modify: `crates/mindmount-cli/src/commands/files.rs:300-311`

**Covers:** CC-T04 (the deletion; the `ttl` test is tightened in Task C11)

**Interfaces:** none.

- [ ] **Step 1: Name the covering tests**

`a_path_argument_must_be_a_valid_fs_path` asserts `Cli::try_parse_from(["mindmount", "ls", "relative"]).is_err()` and the same for `/a/../b`. `ls` takes `path: FsPath` (`files.rs:22`), parsed by `FromStr`. Covering:
- `crates/mindmount-cli/tests/it/basics.rs:68-74` `a_usage_error_exits_2_with_clap_text_even_with_json`: `ls relative` exits 2.
- `crates/mindmount-proto/src/path.rs:285-298` `rejects_invalid_paths` (`/a/../b` is `DotSegment`) and `:300-305` `from_str_validates_like_parse` (`FromStr` refuses the same paths).

- [ ] **Step 2: Delete the test and its now-unused imports**

Change the start of the `tests` module in `crates/mindmount-cli/src/commands/files.rs` from

```rust
mod tests {
    use clap::Parser;

    use super::*;
    use crate::Cli;

    #[test]
    fn a_path_argument_must_be_a_valid_fs_path() {
        assert!(Cli::try_parse_from(["mindmount", "ls", "relative"]).is_err());
        assert!(Cli::try_parse_from(["mindmount", "ls", "/a/../b"]).is_err());
    }

    #[test]
    fn ls_prints_kind_size_and_name() {
```
to
```rust
mod tests {
    use super::*;

    #[test]
    fn ls_prints_kind_size_and_name() {
```

- [ ] **Step 3: Run both places**

Run: `cargo test -p mindmount-cli --bin mindmount commands::files::tests::`
Expected: `3 passed`.
Run: `cargo test -p mindmount-cli --test it basics::`
Expected: `4 passed`.
Run: `cargo test -p mindmount-proto path::tests::`
Expected: all pass.

- [ ] **Step 4: Lint**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings` and `docker/dev/linux-check.sh`
Expected: clean.

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-cli/src/commands/files.rs
git commit -m "test(cli): drop the ls path-parse test the FsPath and exit-code tests cover

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 47 (C10): CLI: pin the text output of grep, glob, log and versions

**Files:**
- Modify: `crates/mindmount-cli/src/commands/search.rs:122-137` (the `tests` module)
- Modify: `crates/mindmount-cli/src/commands/history.rs` (add a `tests` module after line 96)

**Covers:** CC-T01, R-tests-09 (as table/unit tests; `insta` is not added, binding rule 8), R-tests-15 (the two `is_ok()` at `search.rs:134-135`)

**Interfaces:**
- Consumes: `crate::output::tests::printed(json: bool, output: &dyn Output) -> String` (`output.rs:156`), `fn grep_output(files_only: bool, count: bool) -> GrepOutput` (`search.rs:38`), `GrepResults` (`search.rs:36`), `GlobResponse::new(paths, truncated_reason)` (proto `api.rs:345`), `ChangeEntry` (proto `api.rs:542`), `VersionEntry` (`api.rs:571`), `mindmount_client::Uuid`.
- Produces: nothing outside the test modules.

No production hook is needed: the `Text` impls are reachable through `printed`. The truncation notices are not tested here: they print with `eprintln!` (theme 2, CC-D01). So every fixture uses `truncated_reason: None` and `next_cursor: None`. `restore` prints `Written` (`history.rs:53`), whose text is already pinned by `output.rs:207` `a_write_shows_its_version_or_says_it_is_unknown`; no new restore test.

- [ ] **Step 1: Write the search tests**

Replace `crates/mindmount-cli/src/commands/search.rs:122-137` (the whole `tests` module) with:

```rust
#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::output::tests::printed;
    use crate::{Cli, Command};

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn summary() -> GrepLine {
        GrepLine::Summary {
            complete: true,
            truncated_reason: None,
            skipped_blob_files: 0,
            files_scanned: 2,
        }
    }

    /// The output `grep` asks the server for, given its command line.
    fn requested_output(args: &[&str]) -> GrepOutput {
        let cli = Cli::try_parse_from(args).unwrap();
        let Command::Search(SearchCommand::Grep {
            files_only, count, ..
        }) = cli.command
        else {
            panic!("parsed as another command");
        };
        grep_output(files_only, count)
    }

    #[test]
    fn grep_files_only_conflicts_with_count() {
        let conflict = Cli::try_parse_from(["mindmount", "grep", "-l", "-c", "x", "/"])
            .err()
            .expect("-l with -c is rejected");
        assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn grep_flags_choose_the_output() {
        assert_eq!(
            requested_output(&["mindmount", "grep", "x", "/"]),
            GrepOutput::Lines
        );
        assert_eq!(
            requested_output(&["mindmount", "grep", "-l", "x", "/"]),
            GrepOutput::Files
        );
        assert_eq!(
            requested_output(&["mindmount", "grep", "-c", "x", "/"]),
            GrepOutput::Count
        );
    }

    #[test]
    fn grep_prints_matching_lines_counts_or_paths() {
        let lines = GrepResults(vec![
            GrepLine::Match {
                path: p("/w/a.md"),
                line_number: 3,
                line: "needle one".into(),
                context: false,
            },
            GrepLine::Match {
                path: p("/w/b.md"),
                line_number: 1,
                line: "a needle".into(),
                context: false,
            },
            summary(),
        ]);
        assert_eq!(
            printed(false, &lines),
            "/w/a.md:3:needle one\n/w/b.md:1:a needle\n"
        );
        let counts = GrepResults(vec![
            GrepLine::File {
                path: p("/w/a.md"),
                count: Some(2),
            },
            summary(),
        ]);
        assert_eq!(printed(false, &counts), "/w/a.md:2\n");
        let files = GrepResults(vec![
            GrepLine::File {
                path: p("/w/a.md"),
                count: None,
            },
            summary(),
        ]);
        assert_eq!(printed(false, &files), "/w/a.md\n");
    }

    #[test]
    fn glob_prints_one_path_per_line() {
        let found = GlobResponse::new(vec![p("/w/a.md"), p("/w/sub/b.md")], None);
        assert_eq!(printed(false, &found), "/w/a.md\n/w/sub/b.md\n");
    }
}
```

The two `is_ok()` lines of the old `grep_files_only_conflicts_with_count` (`-l` alone and `-c` alone parse) are now asserted by `grep_flags_choose_the_output`, whose `unwrap()` fails on a parse error.

- [ ] **Step 2: Write the history tests**

Append to `crates/mindmount-cli/src/commands/history.rs` after line 96:

```rust

#[cfg(test)]
mod tests {
    use mindmount_client::Uuid;
    use mindmount_proto::api::{ChangeEntry, VersionEntry};
    use mindmount_proto::types::ChangeOp;
    use chrono::{DateTime, Utc};

    use super::*;
    use crate::output::tests::printed;

    const AT: &str = "2026-01-02T03:04:05Z";
    /// `AT` as `to_rfc3339` prints it.
    const AT_PRINTED: &str = "2026-01-02T03:04:05+00:00";

    fn at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(AT)
            .unwrap()
            .with_timezone(&Utc)
    }

    /// A change by `actor`; `path: None` is a change the caller may not see.
    fn change(actor: &str, op: ChangeOp, path: Option<&str>) -> ChangeEntry {
        ChangeEntry {
            id: 1,
            operation_id: Uuid::nil(),
            node_id: Uuid::nil(),
            op,
            path: path.map(|raw| FsPath::parse(raw).unwrap()),
            old_path: None,
            redacted: path.is_none(),
            content_sha256: None,
            size_bytes: None,
            actor: actor.to_owned(),
            context: None,
            created_at: at(),
            has_snapshot: false,
        }
    }

    fn version(change_id: i64, op: ChangeOp, size_bytes: i64) -> VersionEntry {
        VersionEntry {
            change_id,
            op,
            created_at: at(),
            actor: "ann".to_owned(),
            size_bytes,
            content_sha256: "abc".to_owned(),
        }
    }

    #[test]
    fn log_prints_time_actor_op_and_path_or_redacted() {
        let log = ChangesResponse {
            changes: vec![
                change("ann", ChangeOp::Write, Some("/w/a.md")),
                change("bob", ChangeOp::Delete, None),
            ],
            next_cursor: None,
        };
        assert_eq!(
            printed(false, &log),
            format!("{AT_PRINTED}\tann\twrite\t/w/a.md\n{AT_PRINTED}\tbob\tdelete\t<redacted>\n")
        );
    }

    #[test]
    fn versions_print_change_op_time_actor_and_size() {
        let versions = VersionsResponse {
            node_id: Uuid::nil(),
            versions: vec![version(42, ChangeOp::Write, 5), version(7, ChangeOp::Create, 3)],
        };
        assert_eq!(
            printed(false, &versions),
            format!("42\twrite\t{AT_PRINTED}\tann\t5\n7\tcreate\t{AT_PRINTED}\tann\t3\n")
        );
    }
}
```

- [ ] **Step 3: Run the new tests**

Run: `cargo test -p mindmount-cli --bin mindmount commands::search::tests::`
Expected: `4 passed`.
Run: `cargo test -p mindmount-cli --bin mindmount commands::history::tests::`
Expected: `2 passed`.

- [ ] **Step 4: Prove each test can fail (one mutation at a time, revert after each)**

1. `search.rs:97`: `writeln!(out, "{path}:{n}")?` → `writeln!(out, "{path}\t{n}")?`.
   Run `cargo test -p mindmount-cli --bin mindmount grep_prints_matching_lines_counts_or_paths`.
   Expected: FAIL, left `"/w/a.md\t2\n"`, right `"/w/a.md:2\n"`. Revert.
2. `search.rs:40` and `:42`: swap `GrepOutput::Count` and `GrepOutput::Files`.
   Run `cargo test -p mindmount-cli --bin mindmount grep_flags_choose_the_output`.
   Expected: FAIL, left `Count`, right `Files`. Revert.
3. `search.rs:113`: `writeln!(out, "{path}")?` → `write!(out, "{path} ")?`.
   Run `cargo test -p mindmount-cli --bin mindmount glob_prints_one_path_per_line`.
   Expected: FAIL, left `"/w/a.md /w/sub/b.md "`. Revert.
4. `history.rs:65`: `"<redacted>"` → `"<hidden>"`.
   Run `cargo test -p mindmount-cli --bin mindmount log_prints_time_actor_op_and_path_or_redacted`.
   Expected: FAIL, the left string ends in `delete\t<hidden>\n`. Revert.
5. `history.rs:87-88`: swap the lines `version.change_id,` and `version.op.as_str(),`.
   Run `cargo test -p mindmount-cli --bin mindmount versions_print_change_op_time_actor_and_size`.
   Expected: FAIL, left starts with `"write\t42\t"`. Revert.

`git diff crates/mindmount-cli/src` must show only the two test modules.

- [ ] **Step 5: Run the CLI unit tests**

Run: `cargo test -p mindmount-cli --bin mindmount`
Expected: all pass.

- [ ] **Step 6: Lint**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings` and `docker/dev/linux-check.sh`
Expected: clean (run `cargo fmt --all` first if a `format!` line wraps).

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-cli/src/commands/search.rs crates/mindmount-cli/src/commands/history.rs
git commit -m "test(cli): pin the text output of grep, glob, log and versions

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 48 (C11): CLI: assert the error kind or message, not only `is_err()`

**Files:**
- Modify: `crates/mindmount-cli/src/commands/token.rs:84-101`
- Modify: `crates/mindmount-cli/src/commands/settings.rs:88-101`
- Modify: `crates/mindmount-cli/src/main.rs:189-198` (Linux + `mount` feature only)
- Modify: `crates/mindmount-cli/src/mount.rs:136-150` (Linux + `mount` feature only)

**Covers:** R-tests-15 (CLI sites), CC-T04 (the optional `ttl` tightening)

**Interfaces:** none produced.

Left as they are: `acl_entry.rs:90` (every refusal goes through the one `invalid()` message, so `is_err()` already says it), `cat.rs:180` and `basics.rs:73` (they assert an absence on purpose).

- [ ] **Step 1: `ttl`: assert `ValueValidation`, and make `-1` reach the parser**

`--ttl -1` never reaches the `u32` parser today: clap reads `-1` as an unknown short flag (no `allow_negative_numbers`), so that case would pass with `ttl: i64` too. Only `--ttl=-1` tests the type. Replace `token.rs:84-101` with:

```rust
    #[test]
    fn mint_rejects_a_ttl_that_does_not_fit_a_u32() {
        let too_long = format!("--ttl={}", u64::from(u32::MAX) + 1);
        for ttl in [too_long.as_str(), "--ttl=-1"] {
            let refused = Cli::try_parse_from([
                "mindmount", "token", "mint", "--key", "k", "--tenant", "t", "--sub", "s", ttl,
            ])
            .err()
            .unwrap_or_else(|| panic!("{ttl} was accepted"));
            assert_eq!(refused.kind(), clap::error::ErrorKind::ValueValidation, "{ttl}");
        }
    }
```

Prove it: temporarily change `ttl: u32,` to `ttl: i64,` at `token.rs:36` (`i64::from(args.ttl)` at `:50` still compiles).
Run: `cargo test -p mindmount-cli --bin mindmount mint_rejects_a_ttl_that_does_not_fit_a_u32`
Expected: FAIL with `--ttl=4294967296 was accepted`. Revert.

- [ ] **Step 2: settings: assert why each assignment is refused**

Replace `settings.rs:88-101` (`unknown_keys_and_bad_values_are_rejected`) with:

```rust
    #[test]
    fn unknown_keys_and_bad_values_are_rejected() {
        let cases = [
            (
                "snapshot_keep=1",
                "unknown setting \"snapshot_keep\"; known: inline_text_max_bytes, \
                 snapshot_retention_days, snapshot_keep_last",
            ),
            (
                "snapshot_keep_last=-1",
                "snapshot_keep_last: expected a non-negative number or default, got \"-1\"",
            ),
            (
                "snapshot_keep_last",
                "expected key=value, got \"snapshot_keep_last\"",
            ),
            (
                "inline_text_max_bytes=lots",
                "inline_text_max_bytes: expected a non-negative number or default, got \"lots\"",
            ),
        ];
        for (raw, reason) in cases {
            assert_eq!(
                raw.parse::<SettingAssignment>(),
                Err(reason.to_owned()),
                "{raw}"
            );
        }
    }
```

Prove it: temporarily swap the two message strings of the `snapshot_keep_last=-1` and `snapshot_keep_last` rows.
Run: `cargo test -p mindmount-cli --bin mindmount commands::settings::tests::unknown_keys_and_bad_values_are_rejected`
Expected: FAIL with message `snapshot_keep_last=-1`. Swap them back.

- [ ] **Step 3: mount owner flags (Linux-only)**

Replace `main.rs:189-198` (`mount_owner_needs_both_uid_and_gid`) with:

```rust
    #[cfg(all(feature = "mount", target_os = "linux"))]
    #[test]
    fn mount_owner_needs_both_uid_and_gid() {
        for lone in [["--uid", "1000"], ["--gid", "1000"]] {
            let refused = Cli::try_parse_from([&["mindmount", "mount", "/mnt/fs"][..], &lone[..]].concat())
                .err()
                .unwrap_or_else(|| panic!("{lone:?} alone was accepted"));
            assert_eq!(
                refused.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{lone:?}"
            );
        }
        let cli =
            Cli::try_parse_from(["mindmount", "mount", "/mnt/fs", "--uid", "1", "--gid", "2"])
                .unwrap();
        let Command::Mount(args) = cli.command else {
            panic!("parsed as another command");
        };
        assert_eq!((args.uid, args.gid), (Some(1), Some(2)));
    }
```

(`Command` is already imported for Linux + `mount` at `main.rs:145-146`.)

- [ ] **Step 4: mount settings file (Linux-only)**

In `mount.rs` `a_settings_file_tunes_the_config_and_rejects_unknown_keys`, replace

```rust
        assert!(
            mount_config(
                &connection(),
                &MountArgs {
                    config: Some(bad),
                    ..args()
                }
            )
            .is_err()
        );
```
with
```rust
        let refused = mount_config(
            &connection(),
            &MountArgs {
                config: Some(bad),
                ..args()
            },
        )
        .expect_err("an unknown key is refused");
        assert!(
            format!("{refused:#}").contains("unknown field `attr_ttl`"),
            "{refused:#}"
        );
```

(`MountSettings` is `#[serde(deny_unknown_fields)]`, `crates/mindmount-mount/src/config.rs:148`; the error chain is `parsing <path>: ... unknown field `attr_ttl`, expected one of ...`.)

- [ ] **Step 5: Run on the host and in Linux**

Run: `cargo test -p mindmount-cli --bin mindmount`
Expected: all pass.
Run: `docker/dev/linux-check.sh` (runs `cargo test -p mindmount-cli --features mount --bin mindmount` and clippy with the `mount` feature).
Expected: all pass, including `mount_owner_needs_both_uid_and_gid` and `a_settings_file_tunes_the_config_and_rejects_unknown_keys`.

To prove the two Linux-only asserts can fail, before the run above temporarily change `MissingRequiredArgument` to `ArgumentConflict` in step 3's test and `attr_ttl` to `attr_tll` in step 4's expected text; run `docker/dev/linux-check.sh`; expected: both tests FAIL (left `MissingRequiredArgument`, and the `{refused:#}` message printed). Revert both and run it again for the pass.

- [ ] **Step 6: Lint**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`
Expected: clean (run `cargo fmt --all` first; the `concat()` line in step 3 may wrap).

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-cli/src/commands/token.rs crates/mindmount-cli/src/commands/settings.rs crates/mindmount-cli/src/main.rs crates/mindmount-cli/src/mount.rs
git commit -m "test(cli): assert the error kind or reason instead of is_err

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 49 (C12): CLI: pin the `--json` output contract of every API command

**Files:**
- Modify: `crates/mindmount-cli/src/output.rs:151-217` (the `tests` module: shared helpers and the `Done`/`Written` contract)
- Modify: `crates/mindmount-cli/src/commands/files.rs` (tests module)
- Modify: `crates/mindmount-cli/src/commands/search.rs` (tests module, as left by Task C10)
- Modify: `crates/mindmount-cli/src/commands/history.rs` (tests module, as added by Task C10)
- Modify: `crates/mindmount-cli/src/commands/admin.rs:245-277` (tests module)
- Modify: `crates/mindmount-cli/src/commands/cat.rs:149-182` (tests module)
- Modify: `crates/mindmount-cli/tests/it/admin.rs` (`acl clear` in `acl_lock_grant_and_clear_as_seen_by_a_user`)

**Covers:** R-tests-09 (the JSON half; table and round-trip tests instead of `insta`, binding rule 8)

**Interfaces:**
- Consumes: `crate::output::tests::printed(json: bool, output: &dyn Output) -> String` (`output.rs:156`); `Ran::assert_success()` (Task C6); the search and history test modules from Task C10.
- Produces (in `crate::output::tests`, all `pub(crate)`):
  - `const ID_1: &str = "00000000-0000-0000-0000-000000000001"` and `const ID_2: &str = "00000000-0000-0000-0000-000000000002"`
  - `fn printed_json(output: &dyn Output) -> serde_json::Value`
  - `fn entry_wire() -> serde_json::Value` (an `EntryMeta` with every field set)
  - `fn assert_json_round_trip<T: DeserializeOwned + Serialize + Text>(command: &str, wire: serde_json::Value)`

**How the contract is pinned.** Every API command's `--json` output is `serde_json::to_writer` of one value (`output.rs:24-28`). There are two cases:
- The value's type also deserializes (the proto response types). The test reads a literal JSON document with every field set into that type, prints it with `--json`, and asserts the output equals the literal exactly. A renamed, added or dropped field fails: a renamed or added `Option` field reads as `None` and prints as an extra `null` key; a renamed or added required field fails the read.
- The type is the CLI's own and only serializes (`Done`, `Written`, `GrepResults`, `CatFile`). The test builds the value and compares the output with an exact `json!` literal.

Fixtures carry fixed ids and timestamps, so every comparison is exact equality and none needs field-by-field checks. The type each command prints is fixed by the client method's return type (`printer.print(&client.x(..).await?)`), so the unit tests reach every command's output type. The CLI builds only two kinds of value itself: the `Done` variants and `cat`'s one-file-or-array choice (`cat.rs:124-131`). A unit test cannot reach which `Done` variant a command picks. Three of the four are pinned end to end already: `rm` (`tests/it/basics.rs:53`), `ln -d` (`tests/it/admin.rs:93`) and `anchor rm` (Task C8). Step 7 adds the fourth, `acl clear`. The cat choice is pinned by `tests/it/cat.rs:12-19` (an array for two paths) and `:64-68` (an object for one).

**Commands covered** (every command that talks to the server; `serve`, `migrate`, `keys`, `token` and `mount` have no `--json` output):

| Command | Printed type | Test |
|---|---|---|
| `put`, `edit`, `meta set`, `restore` | `Written(EntryMeta)` | `output.rs` `done_and_written_keep_their_json_contract` |
| `rm` | `Done::Deleted` | same |
| `ln -d` | `Done::Unlinked` | same |
| `acl clear` | `Done::AclCleared` | same, plus `tests/it/admin.rs` (step 7) |
| `anchor rm` | `Done::AnchorRemoved` | same |
| `stat` | `EntryMeta` | `files.rs` `file_commands_keep_their_json_contract` |
| `ls` | `ListResponse` | same |
| `mv` | `MoveResponse` | same |
| `tree` | `TreeResponse` | same |
| `rm -r` | `DeleteFolderResponse` | same |
| `lookup` | `LookupResponse` | same |
| `grep` | `GrepResults` (`Vec<GrepLine>`) | `search.rs` `search_commands_keep_their_json_contract` |
| `glob` | `GlobResponse` | same |
| `log` | `ChangesResponse` | `history.rs` `history_commands_keep_their_json_contract` |
| `versions` | `VersionsResponse` | same |
| `ln` | `EntryMeta` | `admin.rs` `admin_commands_keep_their_json_contract` |
| `acl get`, `acl set` | `AclResponse` | same |
| `acl readable` | `ReadableIdsResponse` | same |
| `anchor set` | `EntryMeta` | same |
| `settings get`, `settings set` | `TenantSettings` | same |
| `cat` (one path, several paths, `--at`) | `CatFile`, `Vec<CatFile>` | `cat.rs` `text_content_is_a_string` (exists), `non_utf8_content_is_base64` (made exact), `several_files_are_a_json_array` (new) |

- [ ] **Step 1: Shared helpers and the `Done`/`Written` contract in `output.rs`**

In `crates/mindmount-cli/src/output.rs`, change the start of the tests module (lines 151-160) from

```rust
#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// What `printer` prints for `output`.
    pub(crate) fn printed(json: bool, output: &dyn Output) -> String {
        let mut out = Vec::new();
        Printer::new(json).render(output, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }
```
to
```rust
#[cfg(test)]
pub(crate) mod tests {
    use serde::de::DeserializeOwned;
    use serde_json::json;

    use super::*;

    pub(crate) const ID_1: &str = "00000000-0000-0000-0000-000000000001";
    pub(crate) const ID_2: &str = "00000000-0000-0000-0000-000000000002";

    /// What `printer` prints for `output`.
    pub(crate) fn printed(json: bool, output: &dyn Output) -> String {
        let mut out = Vec::new();
        Printer::new(json).render(output, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    /// What `--json` prints for `output`, parsed.
    pub(crate) fn printed_json(output: &dyn Output) -> serde_json::Value {
        serde_json::from_str(&printed(true, output)).unwrap()
    }

    /// Reads `wire` as `T` and asserts `--json` prints exactly `wire` again, so a renamed,
    /// added or dropped field of `command`'s output fails.
    pub(crate) fn assert_json_round_trip<T>(command: &str, wire: serde_json::Value)
    where
        T: DeserializeOwned + Serialize + Text,
    {
        let value: T = serde_json::from_value(wire.clone())
            .unwrap_or_else(|error| panic!("{command}: {error}"));
        assert_eq!(printed_json(&value), wire, "{command}");
    }

    /// An entry with every field set, as `stat` and every write return it.
    pub(crate) fn entry_wire() -> serde_json::Value {
        json!({
            "path": "/w/a.md",
            "name": "a.md",
            "kind": "file",
            "implicit": false,
            "node_id": ID_1,
            "size_bytes": 5,
            "media_type": "text/markdown",
            "version": 3,
            "etag": format!("\"{ID_1}:3\""),
            "content_sha256": "ab12",
            "created_at": "2026-01-02T03:04:05Z",
            "created_by": "ann",
            "modified_at": "2026-01-02T04:05:06Z",
            "modified_by": "bob",
            "can_write": true,
            "acl_id": ID_2,
            "link_target": null,
            "traverse": null,
            "metadata": {"owner": "bob"}
        })
    }
```

Then append before the module's closing `}` (after `a_write_shows_its_version_or_says_it_is_unknown`):

```rust

    #[test]
    fn done_and_written_keep_their_json_contract() {
        let path = |raw: &str| FsPath::parse(raw).unwrap();
        let cases = [
            ("rm", Done::Deleted(path("/a.md")), json!({"deleted": "/a.md"})),
            ("ln -d", Done::Unlinked(path("/l")), json!({"unlinked": "/l"})),
            ("acl clear", Done::AclCleared(path("/s")), json!({"acl_cleared": "/s"})),
            ("anchor rm", Done::AnchorRemoved(path("/n")), json!({"anchor_removed": "/n"})),
        ];
        for (command, done, expected) in cases {
            assert_eq!(printed_json(&done), expected, "{command}");
        }
        let entry: EntryMeta = serde_json::from_value(entry_wire()).unwrap();
        assert_eq!(
            printed_json(&Written(entry)),
            entry_wire(),
            "put, edit, meta set and restore print the whole entry"
        );
    }
```

(Timestamps: chrono serializes `DateTime<Utc>` as RFC 3339 with `Z`, the form the wire test in `crates/mindmount-proto/src/wire.rs` already shows, so the literal survives the round trip unchanged.)

- [ ] **Step 2: File commands (`files.rs`)**

In `crates/mindmount-cli/src/commands/files.rs`, change the tests module's imports (after Task C9 it starts `mod tests { use super::*;`) to

```rust
mod tests {
    use serde_json::json;

    use super::*;
    use crate::output::tests::{assert_json_round_trip, entry_wire};
```

and append before the module's closing `}`:

```rust

    #[test]
    fn file_commands_keep_their_json_contract() {
        assert_json_round_trip::<EntryMeta>("stat", entry_wire());
        assert_json_round_trip::<ListResponse>(
            "ls",
            json!({"entries": [entry_wire()], "next_cursor": null}),
        );
        assert_json_round_trip::<MoveResponse>(
            "mv",
            json!({"from": "/a.md", "to": "/b.md", "moved": 1}),
        );
        assert_json_round_trip::<TreeResponse>(
            "tree",
            json!({
                "entries": [
                    {"path": "/t/sub", "kind": "dir", "implicit": true, "depth": 1,
                     "link_target": null, "size_bytes": null},
                    {"path": "/t/l", "kind": "link", "implicit": false, "depth": 1,
                     "link_target": "/x", "size_bytes": null}
                ],
                "more": ["/t/sub"],
                "complete": true,
                "truncated_reason": null
            }),
        );
        assert_json_round_trip::<DeleteFolderResponse>("rm -r", json!({"deleted": 2}));
        assert_json_round_trip::<LookupResponse>("lookup", json!({"entries": [entry_wire()]}));
    }
```

(The existing tests in this module call `crate::output::tests::printed` by full path; they stay as they are.)

- [ ] **Step 3: Search commands (`search.rs`)**

In the tests module from Task C10, change `use crate::output::tests::printed;` to

```rust
    use crate::output::tests::{assert_json_round_trip, printed, printed_json};
```

add `use serde_json::json;` above `use super::*;` (after `use clap::Parser;`, with a blank line between the external and the `super`/`crate` groups as rustfmt keeps them), and append before the module's closing `}`:

```rust

    #[test]
    fn search_commands_keep_their_json_contract() {
        let grep_wire = json!([
            {"type": "match", "path": "/w/a.md", "line_number": 3, "line": "needle",
             "context": false},
            {"type": "file", "path": "/w/a.md", "count": 2},
            {"type": "file", "path": "/w/b.md", "count": null},
            {"type": "summary", "complete": true, "truncated_reason": null,
             "skipped_blob_files": 1, "files_scanned": 4}
        ]);
        let lines: Vec<GrepLine> = serde_json::from_value(grep_wire.clone()).unwrap();
        assert_eq!(printed_json(&GrepResults(lines)), grep_wire, "grep");
        assert_json_round_trip::<GlobResponse>(
            "glob",
            json!({"paths": ["/w/a.md"], "complete": true, "truncated_reason": null}),
        );
    }
```

- [ ] **Step 4: History commands (`history.rs`)**

In the tests module from Task C10, change `use crate::output::tests::printed;` to

```rust
    use crate::output::tests::{ID_1, ID_2, assert_json_round_trip, printed};
```

add `use serde_json::json;` to the external imports (after `use chrono::{DateTime, Utc};`), and append before the module's closing `}`:

```rust

    #[test]
    fn history_commands_keep_their_json_contract() {
        assert_json_round_trip::<ChangesResponse>(
            "log",
            json!({
                "changes": [{
                    "id": 9, "operation_id": ID_1, "node_id": ID_2, "op": "move",
                    "path": "/w/b.md", "old_path": "/w/a.md", "redacted": false,
                    "content_sha256": "ab12", "size_bytes": 5, "actor": "ann",
                    "context": {"run": "r1"}, "created_at": AT, "has_snapshot": true
                }],
                "next_cursor": 8
            }),
        );
        assert_json_round_trip::<VersionsResponse>(
            "versions",
            json!({
                "node_id": ID_1,
                "versions": [{
                    "change_id": 42, "op": "write", "created_at": AT, "actor": "ann",
                    "size_bytes": 5, "content_sha256": "ab12"
                }]
            }),
        );
    }
```

(`AT` is the module's `"2026-01-02T03:04:05Z"` constant from Task C10. `next_cursor: 8` only matters for the text form's notice, which `--json` never calls.)

- [ ] **Step 5: Admin commands (`admin.rs`)**

In `crates/mindmount-cli/src/commands/admin.rs`, change the tests module's start (line 246-247) from

```rust
mod tests {
    use super::*;
```
to
```rust
mod tests {
    use mindmount_proto::types::EntryMeta;
    use serde_json::json;

    use super::*;
    use crate::output::tests::{ID_1, assert_json_round_trip, entry_wire};
```

and append before the module's closing `}`:

```rust

    #[test]
    fn admin_commands_keep_their_json_contract() {
        let mut link = entry_wire();
        link["kind"] = json!("link");
        link["link_target"] = json!("/target");
        link["traverse"] = json!(false);
        assert_json_round_trip::<EntryMeta>("ln", link);
        let mut anchor = entry_wire();
        anchor["kind"] = json!("dir");
        assert_json_round_trip::<EntryMeta>("anchor set", anchor);
        assert_json_round_trip::<AclResponse>(
            "acl get, acl set",
            json!({
                "path": "/s/a.md", "carrier_path": "/s", "carrier_id": ID_1, "explicit": false,
                "entries": [{"principal_type": "group", "principal_id": "eng",
                             "can_read": true, "can_write": true}]
            }),
        );
        assert_json_round_trip::<ReadableIdsResponse>(
            "acl readable",
            json!({"all": false, "ids": [ID_1], "paths": ["/a"]}),
        );
        assert_json_round_trip::<TenantSettings>(
            "settings get, settings set",
            json!({
                "inline_text_max_bytes": 1024,
                "snapshot_retention_days": 30,
                "snapshot_keep_last": 5
            }),
        );
    }
```

- [ ] **Step 6: `cat` (`cat.rs`)**

In `crates/mindmount-cli/src/commands/cat.rs`, replace `non_utf8_content_is_base64` (lines 175-181) with an exact comparison, and add the several-paths case:

```rust
    #[test]
    fn non_utf8_content_is_base64() {
        let file = CatFile::new(path(), None, None, &[0xff, 0x00]);
        assert_eq!(
            serde_json::to_value(&file).unwrap(),
            serde_json::json!({
                "path": "/a.txt", "etag": null, "media_type": null,
                "size_bytes": 2, "content_base64": "/wA="
            })
        );
    }

    #[test]
    fn several_files_are_a_json_array() {
        let files = vec![
            CatFile::new(path(), None, None, b"a"),
            CatFile::new(FsPath::parse("/b.bin").unwrap(), None, None, &[0xff]),
        ];
        assert_eq!(
            crate::output::tests::printed_json(&files),
            serde_json::json!([
                {"path": "/a.txt", "etag": null, "media_type": null, "size_bytes": 1,
                 "content": "a"},
                {"path": "/b.bin", "etag": null, "media_type": null, "size_bytes": 1,
                 "content_base64": "/w=="}
            ])
        );
    }
```

(`text_content_is_a_string`, `cat.rs:155-173`, already compares one text file exactly and stays.)

- [ ] **Step 7: Pin the `acl clear` → `acl_cleared` mapping end to end**

The only `Done` variant whose command mapping no integration test pins is `acl clear` (`every_command` runs it with `--json` but only checks that the output parses). In `crates/mindmount-cli/tests/it/admin.rs`, `acl_lock_grant_and_clear_as_seen_by_a_user`, replace

```rust
    admin.run(&["acl", "clear", "/secret"]).await.assert_success();
```
(line 38 before Task C6, where it read `.ok()`) with
```rust
    let cleared = admin
        .run(&["--json", "acl", "clear", "/secret"])
        .await
        .assert_success()
        .json();
    assert_eq!(cleared, serde_json::json!({"acl_cleared": "/secret"}));
```

- [ ] **Step 8: Run the contract tests**

Run: `cargo test -p mindmount-cli --bin mindmount keep_their_json_contract`
Expected: `5 passed` (output, files, search, history, admin).
Run: `cargo test -p mindmount-cli --bin mindmount commands::cat::tests::`
Expected: `3 passed`.
Run: `cargo test -p mindmount-cli --test it admin::acl_lock_grant_and_clear_as_seen_by_a_user`
Expected: `1 passed`.

- [ ] **Step 9: Prove the contract tests fail on a rename (one at a time, revert after each)**

1. Proto field: add `#[serde(rename = "sizeBytes")]` above `pub size_bytes: Option<i64>,` in `EntryMeta` (`crates/mindmount-proto/src/types.rs:83`).
   Run `cargo test -p mindmount-cli --bin mindmount keep_their_json_contract`.
   Expected: FAIL in the three tests that print an entry (`done_and_written_...` at the `Written` row, `file_commands_...` at `stat`, `admin_commands_...` at `ln`), with `"sizeBytes": Null` on the left and `"size_bytes"` on the right. Revert.
2. CLI type: change `#[serde(rename_all = "snake_case")]` on `Done` (`output.rs:122`) to `#[serde(rename_all = "camelCase")]`.
   Run `cargo test -p mindmount-cli --bin mindmount done_and_written_keep_their_json_contract`.
   Expected: FAIL with message `acl clear` (left `{"aclCleared": "/s"}`). (Run `cargo test -p mindmount-cli --test it admin::acl_lock_grant_and_clear_as_seen_by_a_user` too: it fails on the same key.) Revert.
3. Tagged enum: change `#[serde(tag = "type", rename_all = "snake_case", from = "GrepLineWire")]` on `GrepLine` (`crates/mindmount-proto/src/api.rs:454`) to `tag = "kind"` (only the `GrepLine` attribute, not `GrepLineWire`).
   Run `cargo test -p mindmount-cli --bin mindmount search_commands_keep_their_json_contract`.
   Expected: FAIL with message `grep`, the left side carrying `"kind": "match"`. Revert.
4. CLI flatten: remove `#[serde(flatten)]` from `CatFile.content` (`cat.rs:25`).
   Run `cargo test -p mindmount-cli --bin mindmount commands::cat::tests::`.
   Expected: FAIL in all three cat tests (left has `"content": {"content": ...}`). Revert.

`git diff crates/mindmount-proto crates/mindmount-cli/src` must show only test-module changes.

- [ ] **Step 10: Run everything touched**

Run: `cargo test -p mindmount-cli --bin mindmount`
Expected: all pass.
Run: `cargo test -p mindmount-cli --test it`
Expected: `26 passed`.

- [ ] **Step 11: Lint**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings` and `docker/dev/linux-check.sh`
Expected: clean (run `cargo fmt --all` first; rustfmt leaves the inside of `json!` alone, but may rewrap the calls around it).

- [ ] **Step 12: Commit**

```bash
git add crates/mindmount-cli/src/output.rs crates/mindmount-cli/src/commands/files.rs crates/mindmount-cli/src/commands/search.rs crates/mindmount-cli/src/commands/history.rs crates/mindmount-cli/src/commands/admin.rs crates/mindmount-cli/src/commands/cat.rs crates/mindmount-cli/tests/it/admin.rs
git commit -m "test(cli): pin the --json field names of every API command

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---
