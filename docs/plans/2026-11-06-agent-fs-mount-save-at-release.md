# Mount: save an unwritten file at release, not at flush — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `echo two > file` (and `cat a > b`) records one change on the server instead of two (an empty save, then the content).

**Architecture:** The mount saves a dirty file at every `flush` (each `close`). The shell's `>` opens the file, `dup2`s it onto stdout and closes the original descriptor before the command writes, so the first `flush` saves an empty file. New rule: a `flush` (not an `fsync`) of a file that is dirty only because of an open with `O_TRUNC`, a plain create, or a truncate — no `write` since the last successful upload — does not upload; it marks the file "save at release". The last `release` of such a file uploads it. A file that received a `write` still uploads at `flush`, exactly as today, and `release` still never uploads written data (the mmap-after-close case stays "discarded and logged").

**Tech Stack:** Rust (`crates/agent-fs-mount`), tokio tests with the in-process `Harness` (`crates/agent-fs-mount/tests/common`), Python e2e (`docker/mount-e2e`).

**Spec:** `docs/superpowers/specs/2026-10-24-agent-fs-mount-design.md`, section "When uploads happen" (line ~260). This plan changes that section; the ruling is the user's approval in conversation on 2026-11-06 of the "save at release" pitch.

## Global Constraints

- Paths below are relative to `apps/agent-fs` unless they start with `docs/`.
- `fsync` always uploads a dirty file (it is an explicit durability request): it never defers.
- A file that had a `write` since its last successful upload uploads at `flush`, as today; errors reach `close()`.
- `release` uploads only a file whose save was deferred by a `flush` and that had no `write` since. Any other dirty file at its last `release` keeps today's behaviour: discarded and logged with `DISCARDED_AT_RELEASE` ("unsaved changes discarded").
- Defer only when the save status is `SaveStatus::Dirty`. A file whose status is `OutcomeUnknown` (an upload whose response never arrived) commits at `flush` as today, so its key is settled.
- A failed upload at `release` is recorded in the error log (`/.agent-fs/errors`) like other failures that cannot reach the program; it never panics and never blocks other handles.
- Exclusive creates (`O_EXCL`) are unchanged: they reach the server at once.
- Shutdown still saves every dirty file, deferred ones included (verify `core/shutdown.rs` covers them; add a test if it does not).
- Do not stage or commit `docker/mount-e2e/compose.yml` (it carries the user's local, uncommitted port mapping), `docker/playground/`, `docs/` under `apps/agent-fs`, or `README.md` hunks you did not write. Stage files by explicit path, never `git add -A` / `git add .`.
- Commit messages end with: `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`
- Code style: match the surrounding code (doc comments state the rule and its why; names reveal intent; no magic values).

---

### Task 1: Defer the save of an unwritten file from flush to release

**Files:**
- Modify: `crates/agent-fs-mount/src/buffer.rs` (`WriteState`: track whether a `write` happened since the last successful upload, and whether a flush deferred the save)
- Modify: `crates/agent-fs-mount/src/core/write.rs` (`flush`, `fsync`, `release_write`)
- Modify (if needed): `crates/agent-fs-mount/src/core/shutdown.rs`
- Test: `crates/agent-fs-mount/tests/it/write.rs`, unit tests in `buffer.rs`

**Interfaces:**
- Produces: the behaviour in Global Constraints. No public API change other than test seams if needed.

- [ ] **Step 1: Update the existing tests whose expectation changes, and add the new ones (all in `tests/it/write.rs`)**

  Rename and rewrite:
  - `shell_redirection_into_a_new_file_uploads_twice` → `shell_redirection_into_a_new_file_uploads_once`: create with `write_mode()`, `flush` (the duplicate descriptor), assert the file does **not** exist on the server yet (`h.api().stat(&p("/out.txt")).await.is_err()`), `write` `b"data"`, `flush`, `release`; assert exactly 1 `RequestKind::Put` since `before` and server bytes `b"data"`.
  - `truncating_without_writing_commits_on_flush` → `truncating_without_writing_saves_at_release`: after `flush`, the server still has `b"content"`; after `release`, it has `b""`.
  - `touch_creates_an_empty_file_on_close` → `touch_creates_an_empty_file_at_release`: after `flush` the file does not exist on the server; after `release` its size is `Some(0)`.

  Add:
  - `shell_redirection_over_an_existing_file_uploads_once`: `h.put("/f.txt", "old")`; open with `truncate_mode()`; `flush`; `write` `b"new"`; `flush`; `release`; exactly 1 `Put`; server bytes `b"new"`.
  - `fsync_of_a_truncated_file_saves_at_once`: `h.put("/f.txt", "content")`; open with `truncate_mode()`; `fsync`; server bytes `b""` before `release`.
  - `a_deferred_save_that_fails_at_release_is_logged`: make the release upload fail (use the proxy `Mode` the other failure tests use, e.g. the one that answers errors or drops the server), open an existing file with `truncate_mode()`, `flush`, `release`; the error log text names the path; nothing panics.
  - Keep `release_never_uploads_and_reports_discarded_changes` passing unchanged: a file with a `write` and no `flush` is still discarded at release.

- [ ] **Step 2: Run the tests to verify the new expectations fail**

  Run: `cargo test -p agent-fs-mount --test it write::`
  Expected: the renamed and new tests fail (two uploads, or saved at flush); the rest pass.

- [ ] **Step 3: Implement**

  - In `WriteState` add the two facts (for example `written_since_upload: bool`, set by `write_at`, cleared when an upload succeeds; and `save_at_release: bool`, set by a deferring flush, cleared by any successful upload and by a later `write`). Name them for what they mean; document each with the rule.
  - `flush`: if the state is `SaveStatus::Dirty` and nothing was written since the last upload, mark it "save at release" and return `Ok(())` without a request. Otherwise commit as today.
  - `fsync`: always commit (it must not call the deferring path).
  - `release_write` (last handle): if the state is dirty and marked "save at release" and nothing was written since, commit it (with the inode lock already held there); on failure record the error in the error log. Otherwise keep today's discard-and-log behaviour.
  - Update the doc comments on `flush` and `release_write` (today: "each close uploads a dirty file" / "release never commits") to state the new rule and its why (the shell's `dup2` + `close`).
  - Check `core/shutdown.rs`: a deferred file must be saved at shutdown. If it is not, make it so and add a test next to the existing shutdown tests.

- [ ] **Step 4: Run the mount tests**

  Run: `cargo test -p agent-fs-mount` then `cargo clippy -p agent-fs-mount --all-targets -- -D warnings` then `cargo fmt --check`
  Expected: all pass, no warnings.

- [ ] **Step 5: Commit**

  ```bash
  git add crates/agent-fs-mount/src/buffer.rs crates/agent-fs-mount/src/core/write.rs crates/agent-fs-mount/tests/it/write.rs  # plus shutdown.rs if changed
  git commit -m "fix(agent-fs): an unwritten file saves at release, so shell redirection saves once"
  ```

---

### Task 2: End-to-end tests and docs

**Files:**
- Modify: `docker/mount-e2e/tests/test_behaviour.py`
- Modify: `docs/superpowers/specs/2026-10-24-agent-fs-mount-design.md` ("When uploads happen")
- Modify: `README.md` (Mount section: where it describes when saves happen, and "Mount limitations" if it mentions the double upload)

**Interfaces:**
- Consumes: Task 1's behaviour.

- [ ] **Step 1: Update the e2e tests**

  - `test_cat_into_a_new_file_costs_two_uploads` → `test_cat_into_a_new_file_costs_one_upload`: assert `delta(...)["put"] == 1` and the content.
  - Add `test_echo_over_an_existing_file_records_one_change`: `put` a file, run `echo two > <mount path>` via `sh`, then wait until the server content is `b"two\n"` and assert the server's change history for that path (`/v1/changes?path=...`, use the helper the other tests use to call the server, or add a small one beside them) shows exactly one `write` after the `put`'s change.
  - `test_touch_and_truncate`: the empty save of `touch` and `: >` now happens at `release`, which the kernel sends after `close()` returns. Replace the immediate `get` asserts with a bounded wait (poll the server until the expected bytes, with a short timeout, as other tests in this suite wait for asynchronous effects; reuse an existing helper if there is one).

- [ ] **Step 2: Run the e2e suite**

  Run (from `apps/agent-fs`): `docker/mount-e2e/run.sh`
  Expected: all green. It builds images and takes about 15 minutes; run it in the background and wait for it to finish (never with a `pgrep -f` loop). The suite uses its own compose project; do not prune Docker globally.

- [ ] **Step 3: Update the spec and README**

  - Spec "When uploads happen": replace the bullet "`flush` (each `close`) and `fsync` upload a dirty file … `release` never commits" and the "Cost: the shell's `>` …" bullet with the new rule: `fsync` uploads a dirty file; `flush` uploads a file that had a `write`; a file dirty only from `O_TRUNC`, a plain create or a truncate is saved at its last `release`, because the shell's `>` closes a duplicate descriptor before the command writes. State the cost: for `touch` or `: > f`, `close()` returns before the save, a failed save shows only in `/.agent-fs/errors`, and other clients see the file a moment after `close()`. `release` still never uploads written data.
  - README Mount section: the same rule in one or two sentences where saves on close are described; remove any mention that `>` uploads twice.

- [ ] **Step 4: Commit**

  ```bash
  git add docker/mount-e2e/tests/test_behaviour.py docs/superpowers/specs/2026-10-24-agent-fs-mount-design.md
  # README.md already holds an unrelated uncommitted hunk (a link to docs/ventos-integration.md
  # in the Kubernetes section). Stage only this change's hunks: interactive `git add -p` is not
  # available, so write those hunks to a patch file and stage them with `git apply --cached`.
  git commit -m "test(agent-fs): shell redirection records one change end to end"
  ```
