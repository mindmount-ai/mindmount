# Open bugs, wave 1 (issue #6 and small fixes) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fix the ten wave 1 items of the open-bugs spec: the flaky e2e benchmark row (issue #6), two latent or docs bugs (X-1, X-3), and seven small behaviour bugs in the client, CLI, server and mount (B-13, B-17, B-23, B-29, B-30, B-39, B-42). No wire or API change.

**Architecture:**
- One task per item, cheap and independent first: test-only and docs (issue #6, X-3), proto (X-1), client (B-17), CLI (B-23), server (B-39, B-42, B-13), mount (B-29, B-30). The last task runs the full checks and the e2e benchmark once.
- No two items touch the same code, so no tasks are combined.
- Each fix task starts with a test that fails before the fix, then the fix, then the checks, then one commit that also marks the bug fixed in the spec's tables.

**Tech Stack:** Rust 2024; axum, sqlx (Postgres with RLS); reqwest client; clap CLI; fuser mount (Linux only); testcontainers through `mindmount-testkit`; Python e2e tests in `docker/mount-e2e/tests/`.

**Spec:** `docs/specs/2026-11-08-mindmount-open-bugs.md` (sections "Owner decisions", "Waves", "Rules for every fix", and each bug's evidence section)

## Global Constraints

- **No wire or API change.** Status codes, JSON shapes, header names and the OpenAPI document stay as they are.
  - No task touches a wire type (`crates/mindmount-proto/src/api.rs`, `types.rs`, `error.rs`) or a server handler signature. X-1 changes `FsPath::rebase` behaviour only (not its schema). So no OpenAPI dump is needed.
  - If a task finds it must touch one of those, it dumps the document before and after with the method of the theme 2 plan, Task C1 Step 1 (`docs/plans/2026-11-08-quality-pass-theme-2-refactors.md`, temporary `crates/mindmount-server/tests/openapi_dump.rs`, absolute `$PWD/target/...` output path, deleted before the commit), and `diff` shows nothing.
  - B-39 changes only the order of the `ids` list of `GET /v1/acl/readable-ids` (sorted instead of the database's unspecified `DISTINCT` order). The schema and the set of ids stay the same.
- **Config keys, `MINDMOUNT_*` env vars and CLI output stay the same**, except the intended B-23 change: a closed stdout is not an error (exit 0, no message). B-30 adds a forced exit on a second signal (exit 1, see Task 10).
- **Every fix starts with a test that fails before the fix** (spec, "Rules for every fix"). Exceptions, each stated in its task:
  - issue #6 (test code only) and X-3 (docs only): the task says how it is checked;
  - B-13 (fewer SQL statements, the same rows): no test can fail before it without statement instrumentation, so the task adds a parity test that guards the rows (see Task 8);
  - a step that adds a new function or type is red by a compile error, as in theme 3's plan.
- **Every task leaves the workspace green:**
  - `cargo fmt --all --check`;
  - `cargo clippy --all-targets -- -D warnings`;
  - the task's own test filter while working, then `cargo test --workspace` before the commit (needs Docker: testcontainers);
  - for mount and CLI changes, also `docker/dev/linux-check.sh` (Linux-only `runner.rs`, `adapter.rs` and the CLI's mount feature).
- **Never run two `cargo test` at once.** Run long commands in the background and wait for the completion notice (or `kill -0 <pid>`); never `until ! pgrep -f ...`.
- **Never mount on the macOS host.** Mount code runs only in `linux-check.sh`, `docker/mount-e2e/run.sh` and the playground.
- **No new dependencies.** A crate uses only what its own `Cargo.toml` lists. B-17 takes its randomness from `uuid` (`features = ["v4"]`), which the client already depends on; see Task 4.
- **Docs move with behaviour:** a task that changes documented behaviour updates the README and the spec that describe it in the same commit (named in the task). Mount tasks follow `CLAUDE.md` (core or unit test, the mount spec `docs/specs/2026-10-24-mindmount-mount-design.md` and the README "Mount" section when behaviour there changes).
- **Spec tables:** each fix task marks its bug fixed in the table row of `docs/specs/2026-11-08-mindmount-open-bugs.md` in the same commit: the "Bug" cell starts with `**Fixed** (wave 1). ` (like B-24's `**Fixed.**`). Task 11 updates the Summary counts once, at the end.
- **House style:** match the surrounding code; comments only for a non-obvious why; named constants; early returns; doc comments state the rule and its reason.
- **Commits:**
  - message `fix(<crate>): <what changed>` (or `test(...)` / `docs(...)` when that is all the task does), ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`;
  - stage files by explicit path, never `git add -A` (the tree has untracked `.agents/`, `.claude/`, `skills-lock.json` that are not ours);
  - commit on branch `fix/open-bugs` (HEAD at the start: `8a2f4fa`);
  - never push, merge or open a PR without the user's go-ahead.
- **Line numbers** below are those of `8a2f4fa`. A later task that edits a file an earlier task changed finds the code by its text.

---

## Task order

| Task | Item | Crate / area | Test it adds |
|---|---|---|---|
| 1 | issue #6 | `docker/mount-e2e` (test code) | none; checked by a simulated slow run and Task 11 |
| 2 | X-3 | README (docs) | none; checked by `grep` |
| 3 | X-1 | `mindmount-proto` | `path::tests::the_root_rebased_from_itself_is_the_target` |
| 4 | B-17 | `mindmount-client` | `transport::tests::backoff_varies_between_runs` |
| 5 | B-23 | `mindmount-cli` | `it::basics::a_closed_stdout_ends_the_command_quietly` |
| 6 | B-39 | `mindmount-server` | `store::access::tests::allows_finds_every_carrier_of_an_unsorted_list` |
| 7 | B-42 | `mindmount-server` | `it::idempotency::an_expired_key_can_name_a_new_operation` |
| 8 | B-13 | `mindmount-server` | `it::batch::a_batch_stores_the_same_snapshots_as_puts` (parity guard) |
| 9 | B-29 | `mindmount-mount` | `content::tests::an_entry_whose_file_is_gone_is_dropped` |
| 10 | B-30 | `mindmount-mount` (Linux only) | `runner::tests::a_second_signal_cuts_a_hanging_shutdown_short` |
| 11 | all | checks, e2e bench, spec summary | none |

## Decisions for the controller

- **B-30 exits with status 1 on a forced exit.** Unsaved buffers may be lost, so the process does not report success. The log line names how many buffers were not saved. Change to exit 0 by returning `Ok(())` in Task 10 Step 3 if the owner prefers.
- **B-30 test lives in `runner.rs`'s own test module, not in an extracted pure function.** The new `shut_down_unless_forced` takes the second signal as a plain future, so the existing fakes plus a tokio timer stand in for the signal. `runner.rs` is Linux-only, so this test runs in `docker/dev/linux-check.sh` (which runs `runner::` tests). No e2e test: the kernel path does not change, and `run.sh`'s existing single-SIGTERM check (exit 0 within 27 s) would catch a second listener that fires on the first signal.
- **B-17 randomness comes from `Uuid::new_v4()`** (the OS RNG through `getrandom`), which the client already depends on. A clock or `RandomState` hash would also work, but a v4 UUID is a real random source and needs no new code beyond 3 lines.
- **B-42 computes the cutoff with `database_cutoff`** (one extra query, only for keyed writes), like `recall`, instead of an inline `now() - make_interval(..)`. `database_cutoff`'s doc says "never computed inline"; keeping one convention costs one round trip on a keyed write.
- **B-42: the bug says 409, the code answers 412.** `AppError::version_conflict` maps to 412 (`a_key_reused_for_another_path_is_refused_without_a_replay` asserts 412). The red step expects 412.
- **B-13's test cannot fail before the fix** (see Global Constraints). It pins the rows; review checks the statement count.
- **B-23 covers API commands only.** The local commands (`token mint`, `keys`, `migrate`) print with `println!`, which panics on a closed stdout. They are not in the bug and print one or two lines; left as they are.
- **Issue #6 commit says `Refs #6`, not `Fixes #6`.** The fix is proven on a slow runner only by the `main` CI run after merge; the owner closes the issue then.

---

### Task 1: issue #6, warm the path before the "50 MB read, repeat" row

The row fails on slow CI runners: the cold read takes over 1 s, so the folders on the path expire before the repeat read and each costs one `stat` (diagnosis: issue #6). Warming the path just before the measured read leaves only the file's own record able to expire.

**Files:**
- Modify: `docker/mount-e2e/tests/bench.py` (comment and constant at lines 22-24; `main()` at lines 165-166)

- [ ] **Step 1: Change the comment above `CACHED_REPEAT_READ`.** Replace lines 22-23:

```python
# A repeat read is served from the cache; its record may have expired, so one stat may
# revalidate it, but no content may be fetched again.
```

with:

```python
# A repeat read is served from the cache. The path is walked just before it, so only the
# file's own record can expire: one stat may revalidate it, but no content may be fetched
# again.
```

Keep `CACHED_REPEAT_READ = {"get": 0, "range": 0, "stat": 1, "total": 1}` as it is.

- [ ] **Step 2: Warm the path.** In `main()`, between the two 50 MB rows (lines 165-166), insert one line so they read:

```python
    measure("50 MB read, cold", 50 * 1024 * 1024 / (150 * 1024 * 1024), None, lambda: run(f"cat {mounted}/mixed/50mb.bin > /dev/null"))
    os.stat(f"{mounted}/mixed/50mb.bin")
    measure("50 MB read, repeat", None, None, lambda: run(f"cat {mounted}/mixed/50mb.bin > /dev/null"), CACHED_REPEAT_READ)
```

- [ ] **Step 3: Check under a simulated slow runner.** The red state is already on record: the `main` runs `a1606f2` and `0ccdf13` report `stat=3` (issue #6). Locally the cold read takes ~0.35 s, so a plain local run passes before and after. To show the fix holds when the cold read is slow, temporarily add a sleep longer than the 1 s attribute TTL between the cold read and the warm-up:

```python
    measure("50 MB read, cold", 50 * 1024 * 1024 / (150 * 1024 * 1024), None, lambda: run(f"cat {mounted}/mixed/50mb.bin > /dev/null"))
    time.sleep(PAST_FRESHNESS_SECONDS)  # TEMPORARY: stands in for a cold read over 1 s
    os.stat(f"{mounted}/mixed/50mb.bin")
    measure("50 MB read, repeat", None, None, lambda: run(f"cat {mounted}/mixed/50mb.bin > /dev/null"), CACHED_REPEAT_READ)
```

Run in the background (about 15 min) and wait for the completion notice:

```bash
docker/mount-e2e/run.sh --bench > target/wave1-issue6-sim.log 2>&1
```

Expected: exit 0, and `grep '50 MB read, repeat' target/wave1-issue6-sim.log` shows `ok` with `stat=1` or no `stat` at all (`-`). Then remove the temporary `time.sleep` line; `git diff docker/mount-e2e/tests/bench.py` shows only Steps 1 and 2.

- [ ] **Step 4: Commit.** Nothing Rust changed, so the cargo checks are not needed for this task (Task 11 runs everything).

```bash
git add docker/mount-e2e/tests/bench.py
git commit -m "test(mount-e2e): warm the path before the repeat-read bench row

The repeat read ran right after the cold read. On a slow runner the cold
read takes over 1 s, the folders on the path expire, and each costs one
stat (3-4 against a limit of 1). A stat of the file just before the
measured read leaves only the file's own record able to expire.

Refs #6

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 2: X-3, README says a new tenant's root has no ACL entries

`tenancy::create` (`crates/mindmount-server/src/tenancy.rs:102-103`) inserts the root anchor and `tenant:* read+write`. The playground README (`docker/playground/README.md:51`) already says so; the main README is wrong.

**Files:**
- Modify: `README.md` (lines 80-82)
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (X table, row X-3)

- [ ] **Step 1: Fix the sentence.** Replace README lines 80-82:

```markdown
A new tenant's root carries no ACL entries, so only `fs:admin` tokens can use it until an
admin grants access (`mindmount acl set`, or `PUT /v1/acl`). Run `cargo run -p mindmount-cli --`
where `mindmount` is not installed.
```

with:

```markdown
A new tenant's root grants `tenant:*` read and write, so every token of the tenant with
`fs:read` and `fs:write` can use it. To restrict a folder, set its ACL (`mindmount acl set`,
or `PUT /v1/acl`). Run `cargo run -p mindmount-cli --` where `mindmount` is not installed.
```

- [ ] **Step 2: Check for the same claim elsewhere.**

```bash
grep -rn -i "carries no ACL\|no ACL entries" README.md docs/ docker/
```

Expected: only `docs/specs/2026-11-06-mindmount-cli-design.md:33` (a historical out-of-scope list that names the wrong sentence; leave it), the open-bugs spec's own X-3 lines, and plans under `docs/plans/` that quote it (this one included).

- [ ] **Step 3: Mark X-3 fixed.** In `docs/specs/2026-11-08-mindmount-open-bugs.md`, X table, replace `| X-3 | docs | README "Development tokens"` with `| X-3 | docs | **Fixed** (wave 1). README "Development tokens"`.

- [ ] **Step 4: Commit.**

```bash
git add README.md docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "docs(readme): a new tenant's root grants tenant:* read and write

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 3: X-1, `FsPath::rebase` of a path from itself onto another path

`FsPath::root().rebase(&root, &p("/z"))` returns the invalid path `/z/`: with `from` the root, `rest` is `"/"`, so the `rest.is_empty()` return does not fire. `try_rebase` calls `rebase`, so it inherits the fix.

**Files:**
- Modify: `crates/mindmount-proto/src/path.rs` (`rebase`, lines 193-205; tests after `rebases_onto_and_from_the_root`, lines 468-477)
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (X table, row X-1)

- [ ] **Step 1: Failing test.** Add after `rebases_onto_and_from_the_root` in `path.rs`'s `mod tests`:

```rust
    /// A path rebased from itself is the target, the root included: the root's rest is "/",
    /// which must not be appended to the target.
    #[test]
    fn the_root_rebased_from_itself_is_the_target() {
        let root = FsPath::root();
        assert_eq!(root.rebase(&root, &p("/z")), p("/z"));
        assert_eq!(root.try_rebase(&root, &p("/z")), Ok(p("/z")));
        assert_eq!(root.rebase(&root, &root), root);
        assert_eq!(p("/a").rebase(&p("/a"), &p("/z")), p("/z"));
    }
```

- [ ] **Step 2: Run it.**

```bash
cargo test -p mindmount-proto --lib path::tests::the_root_rebased_from_itself_is_the_target
```

Expected: FAIL at the first `assert_eq!`: `left: FsPath("/z/")`, `right: FsPath("/z")`.

- [ ] **Step 3: Fix.** Replace `rebase` (lines 193-205) with:

```rust
    /// Replaces the `from` prefix with `to`. The caller guarantees `self` is within `from`.
    pub fn rebase(&self, from: &FsPath, to: &FsPath) -> FsPath {
        // Checked first: the root's rest is "/", not empty, and would end the result in "/".
        if self == from {
            return to.clone();
        }
        let rest = if from.is_root() {
            &self.0[..]
        } else {
            &self.0[from.0.len()..]
        };
        let base = if to.is_root() { "" } else { to.as_str() };
        FsPath(format!("{base}{rest}"))
    }
```

(The old `rest.is_empty()` return is gone: within `from`, `rest` is empty only when `self == from`.)

- [ ] **Step 4: Run again.** `cargo test -p mindmount-proto --lib path::tests` passes (the existing rebase tests included).
- [ ] **Step 5: Mark X-1 fixed.** In the spec's X table, replace `| X-1 | proto | ` with `| X-1 | proto | **Fixed** (wave 1). `.
- [ ] **Step 6: Checks.** `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`.
- [ ] **Step 7: Commit.**

```bash
git add crates/mindmount-proto/src/path.rs docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "fix(proto): rebasing a path from itself returns the target

FsPath::root().rebase(&root, &/z) returned the invalid path /z/.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4: B-17, jitter in the client's retry backoff

Many clients that lose the server at the same moment retry in lockstep (+100/+500/+2100 ms). Scale each pause by a random factor in [0.5, 1.0) ("equal jitter"): still exponential and capped, as `CLAUDE.md` asks, and never longer than today.

**Randomness:** the client has no RNG crate. It already depends on `uuid` with `v4`, whose random bits come from the OS generator. A v4 UUID's low 64 bits hold 62 random bits (the 2 variant bits are the top ones), so the low 53 bits give an evenly spread `f64` in [0, 1).

**Files:**
- Modify: `crates/mindmount-client/src/transport.rs` (`impl RetryPolicy`, lines 18-24; tests `backoff_repeats_the_last_delay` and `backoff_without_delays_does_not_pause`, lines 475-493)
- Modify: `docs/specs/2026-10-24-mindmount-mount-design.md` (table row "Retries", line 140)
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (B table, row B-17)

**Interfaces:** private only. `RetryPolicy::schedule()` (the old `backoff`), `RetryPolicy::backoff()` (now jittered), `fn jittered(pause, unit)`, `fn random_unit()`. `RetryPolicy`'s public fields do not change.

- [ ] **Step 1: Failing test.** Add to `transport.rs`'s `mod tests` (it compiles against today's code):

```rust
    /// Clients that failed at the same moment must not retry in lockstep: each pause is a
    /// random part, from half to all, of its delay.
    #[test]
    fn backoff_varies_between_runs() {
        let policy = RetryPolicy {
            attempts: 4,
            delays: vec![Duration::from_millis(100), Duration::from_millis(400)],
        };
        let delays = [100, 400, 400].map(Duration::from_millis);
        let runs: Vec<Vec<Duration>> = (0..20)
            .map(|_| policy.backoff().take(delays.len()).collect())
            .collect();
        for pauses in &runs {
            for (pause, delay) in pauses.iter().zip(delays) {
                assert!(
                    *pause >= delay / 2 && *pause <= delay,
                    "{pause:?} for a {delay:?} delay"
                );
            }
        }
        assert!(
            runs.iter().any(|pauses| *pauses != runs[0]),
            "every run paused the same: {:?}",
            runs[0]
        );
    }
```

- [ ] **Step 2: Run it.**

```bash
cargo test -p mindmount-client --lib transport::tests::backoff
```

Expected: `backoff_varies_between_runs` FAILS with `every run paused the same: [100ms, 400ms, 400ms]`.

- [ ] **Step 3: Fix.** Replace lines 18-24 of `transport.rs` with:

```rust
/// Each pause is scaled by a random factor from this up to 1 ("equal jitter"), so clients that
/// lost the server at the same moment do not retry in lockstep.
const MIN_JITTER_FACTOR: f64 = 0.5;
/// An `f64` holds this many bits exactly.
const UNIT_BITS: u32 = 53;

impl RetryPolicy {
    /// The pause before each retry in turn: the `schedule`, each pause jittered.
    fn backoff(&self) -> impl Iterator<Item = Duration> + '_ {
        self.schedule()
            .map(|pause| jittered(pause, random_unit()))
    }

    /// `delays`, then the last one forever.
    fn schedule(&self) -> impl Iterator<Item = Duration> + '_ {
        let last = self.delays.last().copied().unwrap_or_default();
        self.delays.iter().copied().chain(std::iter::repeat(last))
    }
}

/// `pause` scaled by `MIN_JITTER_FACTOR` at `unit` 0, up to all of it as `unit` nears 1.
fn jittered(pause: Duration, unit: f64) -> Duration {
    pause.mul_f64(MIN_JITTER_FACTOR + (1.0 - MIN_JITTER_FACTOR) * unit)
}

/// A random number in [0, 1). The client has no RNG crate: a v4 UUID's random bits come from
/// the OS generator, and its low `UNIT_BITS` bits are all random (the version and variant
/// bits lie above them).
fn random_unit() -> f64 {
    let (_, low) = Uuid::new_v4().as_u64_pair();
    let random_bits = low & ((1 << UNIT_BITS) - 1);
    random_bits as f64 / (1_u64 << UNIT_BITS) as f64
}
```

`Uuid` is already imported (line 12). In `mod tests`, rename `backoff_repeats_the_last_delay` to `the_schedule_repeats_the_last_delay` and make it call `policy.schedule()` instead of `policy.backoff()` (the exact values are the schedule's; the jittered pauses are covered by the new test). `backoff_without_delays_does_not_pause` stays: a zero pause stays zero. Add:

```rust
    #[test]
    fn jitter_keeps_a_pause_between_half_and_all_of_it() {
        let pause = Duration::from_millis(400);
        let shortest = jittered(pause, 0.0);
        assert!(
            shortest.abs_diff(pause / 2) < Duration::from_micros(1),
            "{shortest:?}"
        );
        assert!(jittered(pause, 0.999_999) <= pause);
        for _ in 0..1_000 {
            let unit = random_unit();
            assert!((0.0..1.0).contains(&unit), "{unit}");
        }
    }
```

- [ ] **Step 4: Run again.** `cargo test -p mindmount-client --lib transport::tests` passes. The server's client tests (`crates/mindmount-server/tests/it/client.rs`, `fast_config` with 1 ms delays) and the mount's (`delays: vec![]`) only get shorter pauses.
- [ ] **Step 5: Docs.** In `docs/specs/2026-10-24-mindmount-mount-design.md` line 140 replace `| Retries | 3 attempts, 100 ms / 400 ms / 1.6 s |` with `| Retries | 3 attempts, 100 ms / 400 ms / 1.6 s, each cut to a random 50-100 % (jitter) |`. In the open-bugs spec's B table replace `| B-17 | Low | client | ` with `| B-17 | Low | client | **Fixed** (wave 1). `.
- [ ] **Step 6: Checks.** `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`.
- [ ] **Step 7: Commit.**

```bash
git add crates/mindmount-client/src/transport.rs docs/specs/2026-10-24-mindmount-mount-design.md docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "fix(client): jitter retry pauses

Each pause is a random 50-100 % of its delay, so clients that lost the
server together do not retry in lockstep. The random bits come from a v4
UUID; the client has no RNG crate.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 5: B-23, a closed stdout is not an error

Rust ignores SIGPIPE, so `mindmount ls / | head -1` gets `EPIPE`, prints `error: Broken pipe (os error 32)` and exits 1. `main` alone cannot fix `cat`: `cat` prints each failing path's error itself and goes on to the next path. So a stdout write turns `BrokenPipe` into a marker error `StdoutClosed`; `cat` stops on it, and `main` exits 0 on it without a message. A failed **stderr** write is not mapped and stays an error.

**Files:**
- Modify: `crates/mindmount-cli/src/output.rs` (`Printer::print` and `print_json`, lines 65-76; new type after `Reported`, line 149)
- Modify: `crates/mindmount-cli/src/commands/cat.rs` (import line 16; the body error branch, lines 115-118; `stream_to_stdout`, lines 124-132)
- Modify: `crates/mindmount-cli/src/main.rs` (import line 7; `respond`'s match, lines 106-114)
- Modify: `crates/mindmount-cli/tests/it/harness.rs` (run helpers)
- Modify: `crates/mindmount-cli/tests/it/basics.rs` (new test)
- Modify: `README.md` ("Exit status" paragraph, lines 152-156)
- Modify: `docs/specs/2026-11-06-mindmount-cli-design.md` ("Errors and exit codes", line 183)
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (B table, row B-23)

**Interfaces:** `crate::output::StdoutClosed` (error type), `crate::output::stdout_error(io::Error) -> anyhow::Error`. Test harness: `Fs::run_with_stdout_closed(&self, args) -> Ran`.

- [ ] **Step 1: Harness helper.** Replace `run_stdin` in `crates/mindmount-cli/tests/it/harness.rs` (and change the import `use tokio::process::Command;` to `use tokio::process::{Child, Command};`) with:

```rust
    pub async fn run_stdin(&self, args: &[&str], stdin: &[u8]) -> Ran {
        let mut child = self.spawn(args);
        let mut input = child.stdin.take().unwrap();
        input.write_all(stdin).await.unwrap();
        drop(input);
        Ran::from(child.wait_with_output().await.unwrap())
    }

    /// Runs with stdout already closed by its reader, as in `mindmount ls / | head -0`. The read
    /// end is dropped right after the spawn, long before the binary has its server answer, so
    /// its first stdout write fails with `EPIPE`.
    pub async fn run_with_stdout_closed(&self, args: &[&str]) -> Ran {
        let mut child = self.spawn(args);
        drop(child.stdout.take());
        drop(child.stdin.take());
        Ran::from(child.wait_with_output().await.unwrap())
    }

    fn spawn(&self, args: &[&str]) -> Child {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mindmount"));
        command
            .env_remove("MINDMOUNT_TOKEN")
            .env_remove("MINDMOUNT_SERVER")
            .env_remove("MINDMOUNT_TENANT")
            .args([
                "--server",
                &self.server.base_url,
                "--tenant",
                &self.server.tenant,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(token) = &self.token {
            command.args(["--token", token]);
        }
        command.args(args).spawn().expect("spawn mindmount")
    }
```

and add after `impl Ran`:

```rust
impl From<std::process::Output> for Ran {
    fn from(output: std::process::Output) -> Self {
        Self {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            stdout_bytes: output.stdout,
        }
    }
}
```

- [ ] **Step 2: Failing test.** Add to `crates/mindmount-cli/tests/it/basics.rs`:

```rust
/// `mindmount ls / | head -1`: the reader closing stdout early is not a failure, as with Unix
/// tools. `cat` of two paths stops at the first write instead of reporting each path.
#[tokio::test]
async fn a_closed_stdout_ends_the_command_quietly() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/d/a.md"], b"hello")
        .await
        .assert_success();
    let commands: [&[&str]; 3] = [
        &["ls", "/d"],
        &["cat", "/d/a.md", "/d/a.md"],
        &["--json", "cat", "/d/a.md"],
    ];
    for args in commands {
        let ran = fs.run_with_stdout_closed(args).await;
        assert_eq!((ran.code, ran.stderr.as_str()), (0, ""), "{args:?}");
    }
}
```

- [ ] **Step 3: Run it.**

```bash
cargo test -p mindmount-cli --test it basics::a_closed_stdout_ends_the_command_quietly
```

Expected: FAIL for `["ls", "/d"]` with `left: (1, "error: Broken pipe (os error 32)\n")`, `right: (0, "")`.

- [ ] **Step 4: Fix, `output.rs`.** Replace `print` and `print_json` (lines 65-76) with:

```rust
    pub fn print(&self, output: &dyn Output) -> anyhow::Result<()> {
        self.render(output, &mut io::stdout().lock())
            .map_err(stdout_error)?;
        self.render_notices(output, &mut io::stderr().lock())?;
        Ok(())
    }

    /// Prints `value` as JSON, for a command with no text form of its result: `cat` streams
    /// the bytes in text mode and calls this only with `--json`.
    pub fn print_json<T: Serialize>(&self, value: &T) -> anyhow::Result<()> {
        json_line(value, &mut io::stdout().lock()).map_err(stdout_error)
    }
```

and add after `impl std::error::Error for Reported {}` (line 149):

```rust
/// Stdout was closed by its reader (`mindmount ls / | head -1`). Like Unix tools, the command
/// stops there and exits 0 without a message. Only stdout counts: a failed stderr write stays
/// an error.
#[derive(Debug)]
pub struct StdoutClosed;

impl std::fmt::Display for StdoutClosed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("stdout was closed")
    }
}

impl std::error::Error for StdoutClosed {}

/// The error of a stdout write, with a closed pipe turned into `StdoutClosed`.
pub fn stdout_error(error: io::Error) -> anyhow::Error {
    if error.kind() == io::ErrorKind::BrokenPipe {
        return StdoutClosed.into();
    }
    error.into()
}
```

(`json_line` keeps the `io::ErrorKind`: serde_json's `From<serde_json::Error> for io::Error` returns the inner I/O error unchanged.)

- [ ] **Step 5: Fix, `cat.rs`.** Change the import (line 16) to `use crate::output::{Printer, Reported, StdoutClosed, stdout_error};`. Replace the body error branch (lines 115-118):

```rust
        if let Err(error) = body {
            printer.error(&error);
            failed = true;
        }
```

with:

```rust
        if let Err(error) = body {
            // Nobody reads the next paths either.
            if error.is::<StdoutClosed>() {
                return Err(error);
            }
            printer.error(&error);
            failed = true;
        }
```

and `stream_to_stdout` (lines 124-132) with:

```rust
async fn stream_to_stdout(response: Response) -> anyhow::Result<()> {
    let mut stream = response.bytes_stream();
    let mut out = io::stdout().lock();
    while let Some(chunk) = stream.next().await {
        out.write_all(&chunk?).map_err(stdout_error)?;
    }
    out.flush().map_err(stdout_error)?;
    Ok(())
}
```

- [ ] **Step 6: Fix, `main.rs`.** Change line 7 to `use output::{Printer, Reported, StdoutClosed};` and the match in `respond` (lines 106-114) to:

```rust
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        // The reader of stdout took what it wanted (`| head`): not a failure.
        Err(error) if error.is::<StdoutClosed>() => ExitCode::SUCCESS,
        Err(error) => {
            if !error.is::<Reported>() {
                printer.error(&error);
            }
            ExitCode::FAILURE
        }
    }
```

(`anyhow::Error::is` also sees through `.context(..)`.)

- [ ] **Step 7: Run again.** `cargo test -p mindmount-cli --test it` passes (the new test and every existing CLI test, which use the refactored `run_stdin`). `cargo test -p mindmount-cli --bins` passes.
- [ ] **Step 8: Docs.**
  - `README.md`, after the sentence `` `cat` of several paths prints the ones it can read and exits 1 if any failed. `` (line 156) add: `` A closed stdout (`mindmount ls / | head -1`) is not an error: the command stops and exits 0. ``
  - `docs/specs/2026-11-06-mindmount-cli-design.md`, "Errors and exit codes", after the bullet `- An error goes to stderr and the process exits with status 1.` (and its sub-bullets) add the bullet `` - A closed stdout (`| head`) is not an error: the command stops quietly and exits 0. ``
  - Open-bugs spec, B table: replace `| B-23 | Low | CLI | ` with `| B-23 | Low | CLI | **Fixed** (wave 1). `.
- [ ] **Step 9: Checks.** `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`, then `docker/dev/linux-check.sh` (it builds and tests the CLI binary with the `mount` feature).
- [ ] **Step 10: Commit.**

```bash
git add crates/mindmount-cli/src/output.rs crates/mindmount-cli/src/commands/cat.rs crates/mindmount-cli/src/main.rs crates/mindmount-cli/tests/it/harness.rs crates/mindmount-cli/tests/it/basics.rs README.md docs/specs/2026-11-06-mindmount-cli-design.md docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "fix(cli): a closed stdout ends a command quietly with status 0

mindmount ls / | head -1 printed 'Broken pipe' and exited 1, which breaks
scripts with pipefail. A stdout write's BrokenPipe becomes StdoutClosed:
cat stops at it, and main exits 0 without a message. A failed stderr
write is still an error.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 6: B-39, readable-carrier membership by binary search

`Readable::allows` scans `Arc<[CarrierId]>` linearly; a caller can read 100k carriers and `list_changes` checks up to three per row. Sort the ids once when they are built and binary-search them. `CarrierId` already derives `Ord` (`crates/mindmount-proto/src/ids.rs:15-17`). A newtype with a private field makes "sorted" impossible to skip: every `Readable::Only` goes through `CarrierIds::from`, so `allows` gives the same answers for any input order.

**Files:**
- Modify: `crates/mindmount-server/src/store/access.rs` (`Readable`, lines 30-56; `readable_carrier_ids`, lines 528-541; new `#[cfg(test)] mod tests` at the end of the file)
- Modify: `crates/mindmount-server/src/store/listing.rs` (`has_readable_descendant`, line 273)
- Modify: `crates/mindmount-server/src/store/write.rs` (`preferred`, line 134)
- Modify: `crates/mindmount-server/src/store/acl.rs` (`get_readable_ids`, line 478)
- Modify: `crates/mindmount-server/src/store/history.rs` (tests: import at line 551, constructions at lines 618 and 640)
- Modify: `crates/mindmount-server/tests/it/access.rs` (line 204)
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (B table, row B-39)

**Interfaces:** `store::access::CarrierIds` with `From<Vec<CarrierId>>` and `as_slice(&self) -> &[CarrierId]`; `Readable::Only(CarrierIds)`. `Readable::allows` and `Readable::sql_filter` keep their signatures and answers.

- [ ] **Step 1: Failing test.** Add at the end of `access.rs`:

```rust
#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;

    /// The ids come from `SELECT DISTINCT` in no particular order; membership must not depend
    /// on it.
    #[test]
    fn allows_finds_every_carrier_of_an_unsorted_list() {
        let unsorted: Vec<CarrierId> = (0..64_u128)
            .rev()
            .map(|n| CarrierId::new(Uuid::from_u128(n * 7 % 64)))
            .collect();
        let readable = Readable::Only(CarrierIds::from(unsorted.clone()));
        for carrier in &unsorted {
            assert!(readable.allows(*carrier), "{carrier}");
        }
        assert!(!readable.allows(CarrierId::new(Uuid::from_u128(64))));
        assert!(!Readable::Only(CarrierIds::from(Vec::new())).allows(unsorted[0]));
        assert!(Readable::All.allows(unsorted[0]));
    }
}
```

- [ ] **Step 2: Run it.**

```bash
cargo test -p mindmount-server --lib store::access::tests
```

Expected: FAIL to compile: `cannot find type CarrierIds in this scope` (and `Readable::Only` expects `Arc<[CarrierId]>`).

- [ ] **Step 3: Fix, `access.rs`.** Replace lines 30-56 with:

```rust
/// The carriers a caller may read: the one input of every ACL filter.
#[derive(Debug, Clone)]
pub enum Readable {
    /// No filter: the caller bypasses the ACL (`fs:admin`).
    All,
    /// Only these carriers; empty when the caller may read nothing (no `fs:read`).
    Only(CarrierIds),
}

impl Readable {
    pub fn allows(&self, carrier: CarrierId) -> bool {
        match self {
            Self::All => true,
            Self::Only(ids) => ids.contains(carrier),
        }
    }

    /// The bind value of a `$n::uuid[] IS NULL OR acl_node_id = ANY($n)` filter, where SQL
    /// `NULL` stands for `All`. This is the one place that convention is written: a
    /// `sql_filter().unwrap_or_default()` would turn "every carrier" into "none".
    pub fn sql_filter(&self) -> Option<&[CarrierId]> {
        match self {
            Self::All => None,
            Self::Only(ids) => Some(ids.as_slice()),
        }
    }
}

/// Carrier ids, sorted once so that membership is a binary search: a caller with per-file
/// ACLs can read 100k carriers, and `list_changes` checks up to three per row. The field is
/// private, so every list is sorted.
#[derive(Debug, Clone)]
pub struct CarrierIds(Arc<[CarrierId]>);

impl CarrierIds {
    pub fn as_slice(&self) -> &[CarrierId] {
        &self.0
    }

    fn contains(&self, carrier: CarrierId) -> bool {
        self.0.binary_search(&carrier).is_ok()
    }
}

impl From<Vec<CarrierId>> for CarrierIds {
    fn from(mut ids: Vec<CarrierId>) -> Self {
        ids.sort_unstable();
        ids.dedup();
        Self(Arc::from(ids))
    }
}
```

In `readable_carrier_ids`, replace `return Ok(Readable::Only(Arc::from([])));` (line 529) with `return Ok(Readable::Only(CarrierIds::from(Vec::new())));` and `Ok(Readable::Only(Arc::from(ids)))` (line 541) with `Ok(Readable::Only(CarrierIds::from(ids)))`.

- [ ] **Step 4: Fix the callers that read the slice.**
  - `listing.rs:273`: `.bind(&ids[..])` → `.bind(ids.as_slice())`.
  - `write.rs:134`: `Readable::Only(ids) => ids,` → `Readable::Only(ids) => ids.as_slice(),`.
  - `acl.rs:478`: `ids: ids.to_vec(),` → `ids: ids.as_slice().to_vec(),`.
  - `history.rs` tests: replace `use std::sync::Arc;` (line 551) with `use crate::store::access::CarrierIds;`, and both `&Readable::Only(Arc::from([public])),` (lines 618, 640) with `&Readable::Only(CarrierIds::from(vec![public])),`.
  - `tests/it/access.rs:204`: `assert_eq!(ids.len(), 2, "root (tenant:*) and /team");` → `assert_eq!(ids.as_slice().len(), 2, "root (tenant:*) and /team");`.
- [ ] **Step 5: Run again.**

```bash
cargo test -p mindmount-server --lib store::
cargo test -p mindmount-server --test it access:: history:: acl:: browse::
```

Expected: pass.
- [ ] **Step 6: Mark B-39 fixed.** B table: replace `| B-39 | Low | server | ` with `| B-39 | Low | server | **Fixed** (wave 1). `.
- [ ] **Step 7: Checks.** `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`.
- [ ] **Step 8: Commit.**

```bash
git add crates/mindmount-server/src/store/access.rs crates/mindmount-server/src/store/listing.rs crates/mindmount-server/src/store/write.rs crates/mindmount-server/src/store/acl.rs crates/mindmount-server/src/store/history.rs crates/mindmount-server/tests/it/access.rs docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "fix(server): readable carriers are sorted once, membership is a binary search

Readable::allows scanned every readable carrier for each row or link.
CarrierIds sorts the ids when it is built (its field is private), so
allows is O(log n) and gives the same answers for any input order.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 7: B-42, an expired but unpruned idempotency key can name a new operation

`REMEMBER_SQL` ends `ON CONFLICT (tenant_id, key) DO NOTHING`, so a key past retention but not yet pruned refuses a new operation, while `recall` (which reads only `created_at > cutoff`) has nothing to replay. The client gets 412 `version_conflict` ("idempotency key already used"). Replace an expired row instead. `mindmount_app` has `UPDATE` on the table (`migrations/0004_idempotency_keys.sql`), so no migration.

Consistency with `recall`: `recall` replays when `created_at > cutoff`, `remember` replaces when `created_at <= cutoff`; `remember`'s cutoff is computed later than `recall`'s, so a key `recall` found expired is also expired for `remember`.

**Files:**
- Modify: `crates/mindmount-server/src/store/idempotency.rs` (`REMEMBER_SQL`, lines 17-19; `remember`, lines 123-153)
- Modify: `crates/mindmount-server/src/store/write.rs` (`remember_write`, lines 198-221; `commit_write`, lines 226-250)
- Modify: `crates/mindmount-server/src/store/moves.rs` (`move_path`, lines 325-347; `move_locked`, lines 351-406; `remember_move`, lines 465-489)
- Modify: `crates/mindmount-server/src/store/files.rs` (`delete_file`, lines 64-104)
- Modify: `crates/mindmount-server/tests/it/idempotency.rs` (new test)
- Modify: `README.md` (idempotency bullet, lines 185-187)
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (B table, row B-42)

**Interfaces:** `idempotency::remember` gains a last parameter `retention: Duration` (7 parameters, within clippy's limit). `remember_write` and `remember_move` gain the same last parameter; `move_locked` gains `retention: Duration` after `max_hops`.

- [ ] **Step 1: Failing test.** Add to `crates/mindmount-server/tests/it/idempotency.rs`, after `an_expired_key_is_not_replayed`:

```rust
/// A key past retention but not pruned yet names nothing any more: reusing it runs the new
/// operation and records it, instead of refusing it with nothing to replay.
#[tokio::test]
async fn an_expired_key_can_name_a_new_operation() {
    let app = TestApp::spawn().await;
    let key = Uuid::new_v4();
    assert_eq!(put_keyed(&app.root(), "/old.md", "x", key).await.status(), 201);
    app.owner_sql(
        "UPDATE idempotency_keys SET created_at = now() - interval '2 days' WHERE tenant_id = $1",
    )
    .await;
    let reused = put_keyed(&app.root(), "/new.md", "y", key).await;
    assert_eq!(reused.status(), 201);
    let retry = put_keyed(&app.root(), "/new.md", "y", key).await;
    assert_eq!(retry.status(), 201, "the key now names the new put");
    assert_eq!(etag_of(&retry), etag_of(&reused));
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE path = '/new.md'").await,
        1
    );
}
```

- [ ] **Step 2: Run it.**

```bash
cargo test -p mindmount-server --test it idempotency::an_expired_key_can_name_a_new_operation
```

Expected: FAIL at `assert_eq!(reused.status(), 201)` with `left: 412` (the spec text says 409; `version_conflict` answers 412).

- [ ] **Step 3: Fix, `idempotency.rs`.** Add `use std::time::Duration;` at the top. Replace `REMEMBER_SQL` (lines 17-19) with:

```rust
/// `$8` is the retention cutoff (`database_cutoff`). A key recorded at or before it is past
/// retention: `recall` no longer replays it, so it is free and names this operation. A key
/// recorded after it updates nothing, and the operation is refused.
pub const REMEMBER_SQL: &str = "INSERT INTO idempotency_keys
     (tenant_id, key, actor, operation, paths, status, body)
 VALUES ($1, $2, $3, $4, $5, $6, $7)
 ON CONFLICT (tenant_id, key) DO UPDATE
   SET actor = EXCLUDED.actor, operation = EXCLUDED.operation, paths = EXCLUDED.paths,
       status = EXCLUDED.status, body = EXCLUDED.body, created_at = now()
   WHERE idempotency_keys.created_at <= $8";
```

Replace `remember` (lines 123-153) with:

```rust
/// Records the answer to `keyed`, which `request` carries a key for, in the operation's
/// transaction. A key recorded within `retention` refuses the operation (rolling it back), so
/// that its handler replays the first result: one key names one operation. A key past
/// `retention` that the prune job has not deleted yet is replaced.
pub async fn remember(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    keyed: KeyedOperation<'_>,
    outcome: KeyedOutcome,
    body: Option<&serde_json::Value>,
    retention: Duration,
) -> AppResult<()> {
    let Some(key) = request.idempotency_key else {
        return Ok(());
    };
    let cutoff = database_cutoff(&mut *conn, retention).await?;
    let recorded = sqlx::query(REMEMBER_SQL)
        .bind(tenant)
        .bind(key)
        .bind(&request.actor)
        .bind(keyed.name())
        .bind(keyed.stored_paths())
        .bind(outcome.stored())
        .bind(body)
        .bind(cutoff)
        .execute(&mut *conn)
        .await
        .db("remember")?
        .rows_affected();
    if recorded == 0 {
        return Err(AppError::version_conflict("idempotency key already used"));
    }
    Ok(())
}
```

- [ ] **Step 4: Fix the callers.**
  - `write.rs`: add `use std::time::Duration;` next to `use std::collections::HashMap;`. Add the parameter `retention: Duration,` after `kind: WriteKind,` in `remember_write`, and pass it as the last argument of its `remember(..)` call (after `Some(&body),`). In `commit_write`, add `let retention = state.config.jobs.idempotency_retention;` before `let target = LockPath {`, and change the call to `remember_write(tx, op.tenant, &op.ctx, &outcome, write.path, write.kind, retention).await?;`.
  - `moves.rs`: add `use std::time::Duration;` at the top. In `move_path`, after `let max_hops = state.config.limits.links.max_link_hops;` add `let retention = state.config.jobs.idempotency_retention;` and change the closure to `|Locked { tx, resolved, .. }| Box::pin(move_locked(tx, op, options, max_hops, retention, resolved)),`. Give `move_locked` the parameter `retention: Duration,` after `max_hops: u8,`. Change `remember_move(conn, op.tenant, &op.ctx, &response).await?;` to `remember_move(conn, op.tenant, &op.ctx, &response, retention).await?;`. Give `remember_move` the parameter `retention: Duration,` after `response: &MoveResponse,` and pass it as the last argument of its `remember(..)` call (after `Some(&body),`).
  - `files.rs`, `delete_file`: add `let retention = state.config.jobs.idempotency_retention;` before `let target = LockPath {`, and change the call to `remember(tx, op.tenant, &op.ctx, keyed, KeyedOutcome::Deleted, None, retention).await`.

- [ ] **Step 5: Run again.**

```bash
cargo test -p mindmount-server --test it idempotency:: append:: moves:: files_delete:: concurrency::
```

Expected: pass. `an_expired_key_is_not_replayed` still answers 412: its retry carries a stale `If-Match`, which fails before `remember`.
- [ ] **Step 6: Docs.** README line 186-187: replace `with the same key after a lost response gets the first attempt's result (kept 24 h,` / `` `jobs.idempotency_retention_secs`). `` with `with the same key after a lost response gets the first attempt's result (kept 24 h,` / `` `jobs.idempotency_retention_secs`; after that the key is free for a new operation). ``. Open-bugs spec, B table: replace `| B-42 | Low | server | ` with `| B-42 | Low | server | **Fixed** (wave 1). `.
- [ ] **Step 7: Checks.** `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace` (includes `--test query_plans`; `RECALL_SQL` did not change).
- [ ] **Step 8: Commit.**

```bash
git add crates/mindmount-server/src/store/idempotency.rs crates/mindmount-server/src/store/write.rs crates/mindmount-server/src/store/moves.rs crates/mindmount-server/src/store/files.rs crates/mindmount-server/tests/it/idempotency.rs README.md docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "fix(server): an expired idempotency key can name a new operation

Between retention and the next prune, reusing a key refused the new
operation with version_conflict while recall had nothing to replay.
remember now replaces a row older than the retention cutoff.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 8: B-13, batch snapshots in one statement

Under a snapshot policy, `record_batch` inserts one snapshot per item: up to 1,000 round trips while the batch holds its path and row locks. Add `record_snapshots` built on `unnest`, like `record_changes`, and call it once. The per-item error index on a snapshot insert failure is lost; such a failure is a system failure anyway (spec, B-13 fix).

**Test policy:** the change keeps the same rows, so no behaviour test fails before it. The existing parity test `a_batch_stores_the_same_rows_as_a_put` (`tests/it/batch.rs:339-375`) compares node rows and audit rows, not snapshots; `acl_links_and_snapshots_apply_per_item` only counts one snapshot. This task adds the missing parity test for a multi-item batch with snapshots, runs it before the change (pass), and after (pass).

**Files:**
- Modify: `crates/mindmount-server/src/store/audit.rs` (new `record_snapshots` after `record_snapshot`, line 301)
- Modify: `crates/mindmount-server/src/store/batch/write.rs` (import, lines 13-15; `record_batch`, lines 478-531)
- Modify: `crates/mindmount-server/tests/it/batch.rs` (new helper and test after `a_batch_stores_the_same_rows_as_a_put`)
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (B table, row B-13)

**Interfaces:** `store::audit::record_snapshots(conn: &mut PgConnection, tenant: TenantId, records: &[SnapshotRecord<'_>]) -> AppResult<()>`; no statement when `records` is empty. `record_snapshot` stays for the single-file write.

- [ ] **Step 1: Parity test.** Add to `crates/mindmount-server/tests/it/batch.rs` after `a_batch_stores_the_same_rows_as_a_put`:

```rust
/// The snapshots under `folder`: each file's name below it, its content and sizes, and
/// whether the row points at the file's node, carrier and audit row.
async fn snapshotted(app: &TestApp, folder: &str) -> serde_json::Value {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar(
        "SELECT jsonb_agg(jsonb_build_array(
                    substr(c.path, length($1) + 1), s.content, s.blob_sha256 IS NULL,
                    encode(s.content_sha256, 'hex'), s.size_bytes,
                    s.node_id = c.node_id, s.acl_node_id = n.acl_node_id)
                ORDER BY c.path)
         FROM snapshots s
         JOIN changes c ON c.id = s.change_id
         JOIN nodes n ON n.id = s.node_id
         WHERE c.path LIKE $1 || '%'",
    )
    .bind(folder)
    .fetch_one(&mut *tx)
    .await
    .unwrap()
}

/// A batch writes its snapshots in one statement; each row must still be the one a `PUT`
/// stores, and only for the items whose anchor keeps snapshots.
#[tokio::test]
async fn a_batch_stores_the_same_snapshots_as_puts() {
    let app = TestApp::spawn().await;
    app.anchor("/put", Some(true)).await;
    app.anchor("/batch", Some(true)).await;
    app.root().seed_text("/put/a.md", "alpha").await;
    app.root().seed_text("/put/b.md", "beta").await;
    let response = batch(
        &app,
        vec![
            item("/batch/a.md", "alpha"),
            item("/plain.md", "no snapshot"),
            item("/batch/b.md", "beta"),
        ],
    )
    .await;
    assert_eq!(response.status(), 200);
    let batched = snapshotted(&app, "/batch/").await;
    assert_eq!(batched.as_array().map(Vec::len), Some(2), "{batched}");
    assert_eq!(snapshotted(&app, "/put/").await, batched);
    assert_eq!(count(&app, "SELECT count(*) FROM snapshots").await, 4);
}
```

- [ ] **Step 2: Run it before the change.**

```bash
cargo test -p mindmount-server --test it batch::a_batch_stores_the_same_snapshots_as_puts
```

Expected: PASS (it pins today's rows).

- [ ] **Step 3: Add `record_snapshots`.** In `audit.rs`, after `record_snapshot` (line 301):

```rust
/// Writes many snapshots of one request in a single statement; none when `records` is empty,
/// so a batch outside any snapshot policy costs no round trip.
pub async fn record_snapshots(
    conn: &mut PgConnection,
    tenant: TenantId,
    records: &[SnapshotRecord<'_>],
) -> AppResult<()> {
    if records.is_empty() {
        return Ok(());
    }
    let change_ids: Vec<ChangeId> = records.iter().map(|r| r.change_id).collect();
    let node_ids: Vec<NodeId> = records.iter().map(|r| r.node_id).collect();
    let carrier_ids: Vec<CarrierId> = records.iter().map(|r| r.carrier_id).collect();
    let contents: Vec<Option<&str>> = records.iter().map(|r| r.content).collect();
    let blob_sha256s: Vec<Option<Sha256>> = records.iter().map(|r| r.blob_sha256).collect();
    let content_sha256s: Vec<Sha256> = records.iter().map(|r| r.content_sha256).collect();
    let sizes: Vec<i64> = records.iter().map(|r| r.size_bytes).collect();
    sqlx::query(
        "INSERT INTO snapshots (tenant_id, change_id, node_id, acl_node_id, content, blob_sha256,
                                content_sha256, size_bytes)
         SELECT $1, r.change_id, r.node_id, r.acl_node_id, r.content, r.blob_sha256,
                r.content_sha256, r.size_bytes
         FROM unnest($2::bigint[], $3::uuid[], $4::uuid[], $5::text[], $6::bytea[],
                     $7::bytea[], $8::bigint[])
              AS r(change_id, node_id, acl_node_id, content, blob_sha256, content_sha256,
                   size_bytes)",
    )
    .bind(tenant)
    .bind(&change_ids)
    .bind(&node_ids)
    .bind(&carrier_ids)
    .bind(&contents)
    .bind(&blob_sha256s)
    .bind(&content_sha256s)
    .bind(&sizes)
    .execute(&mut *conn)
    .await
    .db("record_snapshots")?;
    Ok(())
}
```

(`ChangeId`, `NodeId`, `CarrierId`, `Sha256` are already imported in `audit.rs`; `record_changes` binds `Vec`s of the same transparent types.)

- [ ] **Step 4: Call it once.** In `batch/write.rs`, change the import (lines 13-15) to:

```rust
use crate::store::audit::{
    ChangeRecord, RequestContext, SnapshotRecord, record_changes, record_snapshots,
};
```

Replace the doc comment and the loop of `record_batch` (lines 478-479 and 507-530): the doc comment becomes

```rust
/// One audit row per item in a single insert, and one insert for the snapshots of the items
/// under a snapshot policy.
```

and the code from `for (p, id) in prepared.iter().zip(node_ids) {` to the end of the function becomes:

```rust
    let mut snapshots = Vec::new();
    for (p, id) in prepared.iter().zip(node_ids) {
        if !p.resolved.keeps_snapshots {
            continue;
        }
        let change_id = *change_ids
            .get(id)
            .ok_or_else(|| AppError::internal("a batch change has no id"))?;
        snapshots.push(SnapshotRecord {
            change_id,
            node_id: *id,
            carrier_id: batch_row(nodes, id)?.carrier_id,
            content: Some(&p.item.content),
            blob_sha256: None,
            content_sha256: p.sha,
            size_bytes: p.size,
        });
    }
    record_snapshots(conn, tenant, &snapshots).await
}
```

- [ ] **Step 5: Run again.**

```bash
cargo test -p mindmount-server --test it batch::
```

Expected: pass, the new parity test included.
- [ ] **Step 6: Mark B-13 fixed.** B table: replace `| B-13 | Medium | server | ` with `| B-13 | Medium | server | **Fixed** (wave 1). `.
- [ ] **Step 7: Checks.** `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`.
- [ ] **Step 8: Commit.**

```bash
git add crates/mindmount-server/src/store/audit.rs crates/mindmount-server/src/store/batch/write.rs crates/mindmount-server/tests/it/batch.rs docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "fix(server): a batch inserts its snapshots in one statement

record_batch made one round trip per snapshot while it held the batch's
locks. record_snapshots inserts them with unnest, like record_changes.
A new test pins that the rows equal those of single PUTs.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 9: B-29, content cache: rename under the index lock, drop an entry whose file is gone

`ContentCache::store` renames the temp file in before it takes the index lock (`content.rs:200-201`). A concurrent `store` that evicts the old entry of the same key can then unlink the new file, and the index records the key anyway. `get` touches the entry before it opens the file, so a missing file keeps the key as the most recently used, `contains` stays true (read-ahead skips the fetch), and `used` counts bytes that are not on disk. Nothing heals it.

Minimal change: (1) rename while holding the index lock, so a rename-and-insert and an evict-and-unlink of the same key never interleave; (2) in `get`, open the file under the lock and, when it cannot be opened, drop the entry, subtract its size from `used`, and remove any file left at that name. Both are one syscall under a std mutex; neither is held across an await (`ContentCache` has no async code).

**Test policy:** the race itself cannot be forced from a test without a seam. The test reproduces its outcome (an index entry with no file) by removing the file behind the cache's back, and checks that `get` heals it. `ContentCache` is `pub(crate)` (`lib.rs:9`), so the test is a unit test in `content.rs`, not a `tests/it` core test. No spec or README text describes this behaviour; neither changes.

**Files:**
- Modify: `crates/mindmount-mount/src/content.rs` (`get`, lines 169-172; `store`, lines 189-208; `mod tests`)
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (B table, row B-29)

- [ ] **Step 1: Failing test.** Add to `content.rs`'s `mod tests`:

```rust
    /// An index entry whose file is gone (the rename race, or anything that removes the file)
    /// must not stay cached: the next read fetches the content again.
    #[test]
    fn an_entry_whose_file_is_gone_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ContentCache::new(dir.path().join("c"), 1024).unwrap();
        let key = ContentKey::whole(NodeId::new_v4(), Version::new(1));
        cache.insert(key, b"one").unwrap();
        std::fs::remove_file(dir.path().join("c").join(key.file_name())).unwrap();

        assert!(cache.get(&key).is_none());
        assert!(!cache.contains(&key), "a later read fetches it again");
        assert_eq!(cache.used_bytes(), 0);
    }
```

- [ ] **Step 2: Run it.**

```bash
cargo test -p mindmount-mount --lib content::tests::an_entry_whose_file_is_gone_is_dropped
```

Expected: FAIL at `assert!(!cache.contains(&key), "a later read fetches it again")`.

- [ ] **Step 3: Fix `get`.** Replace lines 169-172 with:

```rust
    /// The cached file of `key`. An entry whose file cannot be opened is dropped, so the next
    /// read fetches the content again instead of missing it forever. The file is opened under
    /// the index lock, which `store` and `evict` also hold while they rename or unlink.
    pub fn get(&self, key: &ContentKey) -> Option<File> {
        let mut index = self.index.lock().unwrap();
        index.sizes.touch(key)?;
        let path = self.dir.join(key.file_name());
        match File::open(&path) {
            Ok(file) => Some(file),
            Err(_) => {
                if let Some(size) = index.sizes.remove(key) {
                    index.used -= size;
                }
                // A file that exists but cannot be opened would otherwise stay on disk uncounted.
                let _ = std::fs::remove_file(&path);
                None
            }
        }
    }
```

- [ ] **Step 4: Fix `store`.** Replace lines 200-201:

```rust
        std::fs::rename(&temp, self.dir.join(key.file_name()))?;
        let mut index = self.index.lock().unwrap();
```

with:

```rust
        let mut index = self.index.lock().unwrap();
        // Under the index lock: a concurrent `evict` of the same key unlinks its file under this
        // lock too, so it cannot remove the file renamed in here after the insert below.
        std::fs::rename(&temp, self.dir.join(key.file_name()))?;
```

- [ ] **Step 5: Run again.** `cargo test -p mindmount-mount --lib content::` passes. Then the mount's core tests: `cargo test -p mindmount-mount --test it read_small:: read_large:: prefetch::`.
- [ ] **Step 6: Mark B-29 fixed.** B table: replace `| B-29 | Low | mount | ` with `| B-29 | Low | mount | **Fixed** (wave 1). `.
- [ ] **Step 7: Checks.** `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`, `docker/dev/linux-check.sh`.
- [ ] **Step 8: Commit.**

```bash
git add crates/mindmount-mount/src/content.rs docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "fix(mount): content cache renames under its index lock and drops entries with no file

A rename outside the lock could race an eviction of the same key and
leave an index entry with no file, which get kept as the newest entry
forever. get now drops an entry whose file cannot be opened.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 10: B-30, a second SIGINT/SIGTERM during shutdown forces exit

After the first signal, `run` blocks on `shut_down(..)` with no signal listener; tokio's handler stays installed, so later signals do nothing for up to about 27 s while saves hang on a dead server. Race the shutdown against a second `termination()`. On the second signal, log "forced exit" with the count of unsaved buffers, stop the runtime in the background, and return an error (exit 1, see "Decisions for the controller"). After an external unmount there was no first signal, so one signal forces exit.

A new `termination()` call subscribes after the first signal was delivered and does not see it (tokio's per-signal `watch` channel marks the current value seen on subscribe). `run.sh`'s single-SIGTERM check (exit 0 within 27 s) would catch it if it did.

**Test placement:** `runner.rs` is Linux-only (`lib.rs:20-21`). The new function takes the second signal as a plain future, so the test module's fakes (`FakeSession`, `Events`) and a tokio timer stand in for the kernel and the signal; no pure function needs extracting. The test runs in `docker/dev/linux-check.sh` (`cargo test -p mindmount-mount --lib -- adapter:: runner::`).

**Files:**
- Modify: `crates/mindmount-mount/src/runner.rs` (`run`, lines 79-93; new `Shutdown` enum after `FuseLoop`, line 111; new `shut_down_unless_forced` after `shut_down`, line 200; const after line 32; `mod tests`)
- Modify: `crates/mindmount-mount/src/core/lookup.rs` (`dirty_buffer_count`, line 227: private → `pub(crate)`)
- Modify: `README.md` ("Shutdown", lines 382-390)
- Modify: `docs/specs/2026-10-24-mindmount-mount-design.md` (shutdown bullet, lines 116-125)
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (B table, row B-30)

**Interfaces:** private to `runner.rs`: `enum Shutdown { Completed(FuseLoop), Forced }`, `async fn shut_down_unless_forced(core, session, ending, deadlines, second_signal: impl Future<Output = ()>) -> Shutdown`. `MountCore::dirty_buffer_count(&self) -> usize` becomes `pub(crate)`.

- [ ] **Step 1: Failing tests.** In `runner.rs`'s `mod tests`, add after `impl ShutdownCore for FakeCore`:

```rust
    /// A core whose save never finishes: the server is gone and the deadline is far away.
    struct HangingCore;

    impl ShutdownCore for HangingCore {
        async fn shutdown(&self, _deadline: Duration) -> ShutdownReport {
            std::future::pending().await
        }
    }
```

and after `the_late_budget_never_runs_past_the_flush_deadline_plus_the_loop_wait`:

```rust
    #[test]
    fn a_second_signal_cuts_a_hanging_shutdown_short() {
        let events = Events::default();
        let mut session = FakeSession {
            events: events.clone(),
            loop_ends: true,
        };
        let paused_clock = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        let outcome = paused_clock.block_on(async {
            let deadlines = Deadlines {
                flush: FLUSH,
                signalled_at: Instant::now(),
            };
            let second_signal = tokio::time::sleep(Duration::from_secs(1));
            shut_down_unless_forced(
                &HangingCore,
                &mut session,
                Ending::Signalled,
                deadlines,
                second_signal,
            )
            .await
        });
        assert_eq!(outcome, Shutdown::Forced);
        assert_eq!(*events.borrow(), [Event::Detach]);
    }

    #[test]
    fn without_a_second_signal_the_shutdown_completes() {
        let events = Events::default();
        let core = FakeCore(events.clone());
        let mut session = FakeSession {
            events: events.clone(),
            loop_ends: true,
        };
        let outcome = test_runtime().block_on(async {
            let deadlines = Deadlines {
                flush: FLUSH,
                signalled_at: Instant::now(),
            };
            shut_down_unless_forced(
                &core,
                &mut session,
                Ending::Signalled,
                deadlines,
                std::future::pending(),
            )
            .await
        });
        assert_eq!(outcome, Shutdown::Completed(FuseLoop::Ended));
    }
```

- [ ] **Step 2: Run them.** `docker/dev/linux-check.sh` (in the background; wait for the notice).

Expected: FAIL to compile: `cannot find function shut_down_unless_forced` and `cannot find type Shutdown`.

- [ ] **Step 3: Fix, `runner.rs`.** After `const LATE_SAVE_PASS: &str = ...;` (line 32) add:

```rust
const FORCED_EXIT: &str = "forced exit: a second signal stopped the shutdown";
```

After the `FuseLoop` enum (line 111) add:

```rust
/// How the shutdown ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shutdown {
    /// Every step ran.
    Completed(FuseLoop),
    /// A second signal cut it short.
    Forced,
}
```

After `shut_down` (line 200) add:

```rust
/// `shut_down`, unless `second_signal` comes first: an operator who signals again does not
/// want to wait out the deadlines (up to the flush deadline plus 5 s) for a dead server.
async fn shut_down_unless_forced(
    core: &impl ShutdownCore,
    session: &mut impl Session,
    ending: Ending,
    deadlines: Deadlines,
    second_signal: impl Future<Output = ()>,
) -> Shutdown {
    tokio::select! {
        fuse_loop = shut_down(core, session, ending, deadlines) => Shutdown::Completed(fuse_loop),
        () = second_signal => Shutdown::Forced,
    }
}
```

In `run`, replace lines 84-93:

```rust
    match runtime.block_on(shut_down(&core, &mut mounted, ending, deadlines)) {
        FuseLoop::Ended => fuse_loop
            .join()
            .map_err(|_| io::Error::other("the FUSE loop panicked"))?,
        FuseLoop::StillInUse => {
            // Process exit closes /dev/fuse; the next start clears a stale mount.
            runtime.shutdown_background();
            Ok(())
        }
    }
```

with:

```rust
    let shutdown = runtime.block_on(shut_down_unless_forced(
        &core,
        &mut mounted,
        ending,
        deadlines,
        termination(),
    ));
    match shutdown {
        Shutdown::Completed(FuseLoop::Ended) => fuse_loop
            .join()
            .map_err(|_| io::Error::other("the FUSE loop panicked"))?,
        Shutdown::Completed(FuseLoop::StillInUse) => {
            // Process exit closes /dev/fuse; the next start clears a stale mount.
            runtime.shutdown_background();
            Ok(())
        }
        Shutdown::Forced => {
            tracing::warn!(unsaved = core.dirty_buffer_count(), "{FORCED_EXIT}");
            runtime.shutdown_background();
            Err(io::Error::other(FORCED_EXIT))
        }
    }
```

(`Future` is in the Rust 2024 prelude.)

- [ ] **Step 4: Fix, `lookup.rs`.** Line 227: `fn dirty_buffer_count(&self) -> usize {` → `pub(crate) fn dirty_buffer_count(&self) -> usize {`. Its doc comment already says what it counts (a buffer whose lock is held, as during a hanging save, counts as unsaved).
- [ ] **Step 5: Run again.** `docker/dev/linux-check.sh`: clippy clean, `runner::` tests pass (the two new ones and the existing `shut_down_with_fakes` tests). On the host, `cargo clippy --all-targets -- -D warnings` (the `lookup.rs` change compiles on macOS too).
- [ ] **Step 6: Docs.**
  - `README.md`, "Shutdown": after `...within at most 2 s, and exits regardless.` (line 386) insert: `` A second `SIGTERM` or `SIGINT` during this stops the mount at once: it logs how many buffers were not saved and exits with status 1. ``
  - Mount spec, the shutdown bullet: after `at most 2 s (less when the earlier steps used the budget), and exits regardless.` (line 121) insert: `A second signal during the shutdown forces exit at once: the mount logs how many buffers were not saved and exits with status 1.`
  - Open-bugs spec, B table: replace `| B-30 | Low | mount | ` with `| B-30 | Low | mount | **Fixed** (wave 1). `.
- [ ] **Step 7: Checks.** `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`, `docker/dev/linux-check.sh`.
- [ ] **Step 8: Commit.**

```bash
git add crates/mindmount-mount/src/runner.rs crates/mindmount-mount/src/core/lookup.rs README.md docs/specs/2026-10-24-mindmount-mount-design.md docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "fix(mount): a second signal during shutdown forces exit

After the first SIGINT/SIGTERM nothing listened, so Ctrl-C again did
nothing for up to ~27 s while saves hung. The shutdown now races a second
signal; on it the mount logs how many buffers are unsaved and exits 1.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 11: full checks, the e2e benchmark, and the spec summary

**Files:**
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (intro line 3, Summary table lines 13-19)

- [ ] **Step 1: Host checks.** `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace` (background; wait for the notice).
- [ ] **Step 2: Linux checks.** `docker/dev/linux-check.sh`.
- [ ] **Step 3: e2e with the benchmark, once.** In the background (about 15 min), wait for the completion notice:

```bash
docker/mount-e2e/run.sh --bench > target/wave1-e2e.log 2>&1
```

Expected:
  - exit 0 (benchmark request counts, pytest, the SIGTERM check with exit code 0 within 27 s, fsx, pjdfstest against `known-pjdfstest-failures.txt`);
  - `grep '50 MB read, repeat' target/wave1-e2e.log` shows `ok`, and its "by kind" column shows `stat=1` or no `stat` (`-`): stat ≤ 1 (issue #6);
  - no new `MISSED` row (`grep MISSED target/wave1-e2e.log` prints nothing).

  If it fails, read the log, fix in the task that caused it (new commit on the branch), and run this step again. If pjdfstest reports a changed baseline line, follow `CLAUDE.md` (fix the behaviour, or update the baseline with a reason).
- [ ] **Step 4: Summary counts.** In the open-bugs spec:
  - line 3: replace `Two are now fixed (B-24, X-4) and one is mostly not a bug (B-34); the rest are open.` with `B-24 and X-4 were fixed before the waves, wave 1 fixed X-1, X-3, B-13, B-17, B-23, B-29, B-30, B-39 and B-42, and one is mostly not a bug (B-34); the rest are open.`
  - Summary table rows:

```markdown
| B: first-pass bugs, medium | 15 | 14 | 1 (B-13) | 0 |
| B: first-pass bugs, low | 36 | 28 | 7 (B-24, B-17, B-23, B-29, B-30, B-39, B-42) | 1 (B-34, mostly) |
| H: held fixes | 2 | 2 | 0 | 0 |
| X: other known bugs | 8 | 5 | 3 (X-4, X-1, X-3) | 0 |
| Total | 61 | 49 | 11 | 1 |
```

- [ ] **Step 5: Commit.**

```bash
git add docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "docs(specs): open bugs summary after wave 1

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

- [ ] **Step 6: Report.** `git log --oneline 8a2f4fa..HEAD` (11 commits), the bench row from Step 3, and any decision taken on the way. Do not push or open the PR; the user decides. Note for the PR text: on CI the benchmark runs only on `main`, so issue #6 is proven on a slow runner only after merge, unless the user wants the temporary "always `--bench`" workflow change from the issue's "Verify" section on the PR.
