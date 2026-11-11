# Open bugs, wave 5 (client and CLI) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fix the six wave 5 items of the open-bugs spec: a stalled streamed read (B-01), uploads with no deadline (B-02), an unknown error code that drops the error body (B-18), control characters in CLI text output (B-19), the unguarded `settings set` (B-21) and the missing `--token-file` (B-22). Also finish the follow-up wave 3 left for the client: retry the 503 of the server's buffered-body cap, which never ran the request (from wave 3's "Flagged as dangerous", not from the spec).

**This wave changes the API.** Every change is listed under "API changes" below; the PR says so. The project is not live, so behaviour changes are allowed. Every API change updates the OpenAPI document (where it can express it) and the README in the same commit.

**Architecture:**
- One task per bug, the timeout group first (B-01, B-02: both in the client's transport), then the error body (B-18), the CLI-only fixes (B-19, B-22), the settings guard (B-21: server, client and CLI), and the wave 3 follow-up (server marker, client retry). The last task runs every check, the mount e2e once, and updates the spec summary.
- Code is in `mindmount-client` and `mindmount-cli`, plus `mindmount-server` and `mindmount-proto` for B-21 and the follow-up, and small compile-only edits in `mindmount-mount` for B-18's new error field. The mount library's behaviour does not change (its retry timing included: `Retry-After` is honoured only for the follow-up's not-started retries). The `mindmount mount` command does change: B-22 moves its `--token-file` to the global connection option, which conflicts with `--token` (Task 5).
- Client tests live in `crates/mindmount-server/tests/it/client.rs` and `client_routes.rs` (the client crate has no test binary; these need a server). CLI tests live in `crates/mindmount-cli/tests/it/`.

**Tech Stack:** Rust 2024, reqwest 0.13.5 (`Response::chunk`, `Body::wrap` over an `http_body::Body`), http-body 1.1.0 (already locked; becomes a direct client dependency in Task 2), tokio (`time`, plus `sync` for a oneshot and `macros` for `tokio::select!` in Task 2), clap 4 (`conflicts_with`, `env`), axum and utoipa on the server, sha2 and hex (already server dependencies) for the settings tag.

**Spec:** `docs/specs/2026-11-08-mindmount-open-bugs.md` (sections "Owner decisions", "Waves", "Rules for every fix", "Fix groups", and the evidence sections of B-01, B-02, B-18, B-19, B-21, B-22)

**Stacked on wave 4.** Branch `fix/open-bugs-wave-5` starts from the head of `fix/open-bugs-wave-4` (waves 3 and 4 implemented; this plan was checked against `b5b075a`). Plans: `docs/plans/2026-11-09-open-bugs-wave-3.md`, `docs/plans/2026-11-09-open-bugs-wave-4.md`. This wave relies on:
- wave 3 B-10: `api/buffered.rs` `limit_buffered_bodies` answers `AppError::unavailable(..)` (503 with `Retry-After: 1`) on `write-batch` and `edit` when no slot frees within `config.limits.batch.buffered_body_wait` (TOML `[limits.batch] buffered_body_wait_secs`, 10 s); `openapi::error_responses::Unavailable`;
- wave 3 B-08: an `edit` can also wait up to `limits.upload_slot_wait_secs` (30 s) for an upload slot; the server's body idle timeout (60 s) cuts a stalled upload body;
- wave 3 B-09/B-03: `ApiJson` and `deny_unknown_fields` on request bodies. `TenantSettings` is strict too (`#[serde(deny_unknown_fields)]`, `proto/src/api.rs`): an unknown stored key fails to decode (500) before any tag is computed;
- `api/headers.rs`: `check_read_if_match(headers, &tag)` (absent, `*`, or a list naming `tag` passes; else `AppError::changed_since_read()`, `412 version_conflict`); B-21 reuses it;
- wave 4 B-37: `store::settings::put(state, tenant, actor, settings)` logs `tenant settings changed`; B-21 keeps that line;
- wave 4 B-12: `Client::versions(path, limit)` and the CLI `versions -n`; Task 4 escapes the actor that command prints.

## API changes

| Item | Change |
|---|---|
| B-21 | `GET` and `PUT /v1/tenant/settings` answer with an `ETag` (a strong tag over the stored settings). `PUT` accepts `If-Match`: a tag that no longer names the stored settings answers `412 version_conflict`, and nothing is stored. `PUT` without `If-Match` (or with `*`) stays an unconditional replace. |
| Follow-up | A `503 unavailable` from the buffered-body cap (wave 3 B-10) carries the new header `x-mindmount-not-started: true`: the request did not run and may be sent again. No other answer carries it. |
| B-22 | CLI: a global `--token-file <path>` (env `MINDMOUNT_TOKEN_FILE`), which conflicts with `--token`. It replaces `mindmount mount`'s own `--token-file`, whose rule was "the file wins over `--token`". Not on the wire. |
| B-19 | CLI text output (not `--json`) prints a control character in a name or path as its Rust escape (`\n`, `\t`, `\u{1b}`). |
| B-01, B-02, B-18 | Client library only: `read_response`/`read_at` return a `Download`; `ClientError::Api` gains `unrecognized`; `ClientConfig` gains `queued_timeout`. The CLI's exit codes stay; a stalled `cat` or upload now fails with "request timed out" instead of hanging. |

## Global Constraints

- **Every fix starts with a test that fails before it and passes after it** (spec, "Rules for every fix"). A compile error never counts as the red step: when a test needs a new name, first add the name with today's behaviour (a `Download` whose `chunk` has no timeout, a field nothing fills), see the test fail on an assertion (or on an outer `tokio::time::timeout` that runs out), then change the behaviour.
- **An API change updates the OpenAPI document and the README in the same commit** (spec, "Rules for every fix"). Everything else keeps the wire, config keys and CLI output unchanged.
- **No status codes or error codes beyond the existing ones.** B-21's refusal is `412 version_conflict`; the follow-up adds a header, not a code.
- **Every task leaves the workspace green:**
  - `cargo fmt --all --check`;
  - `cargo clippy --locked --all-targets -- -D warnings` (workspace lints, including the cast lints, are on);
  - the task's own test filters while working;
  - before the commit, the tests of every crate the task touches, each its own command: `cargo test --locked -p mindmount-client` (its unit tests: backoff, jitter, auth headers, range header; seconds, no Docker; Tasks 1, 2, 3, 6, 7), `cargo test --locked -p mindmount-server` (its `it` binary holds the client tests; about 10 min here), `cargo test --locked -p mindmount-cli` (Tasks 1-7), `cargo test --locked -p mindmount-mount` (Tasks 3 and 7), `cargo test --locked -p mindmount-proto` (Task 7). Task 8 runs `cargo test --locked --workspace`.
- **Valid cargo commands only.** `cargo test` takes one test-name filter. To run two filters, run two commands. Example: `cargo test --locked -p mindmount-server --test it client::a_streamed` and, separately, `cargo test --locked -p mindmount-cli --test it files::put`.
- **One heavy command at a time.** The host is Linux aarch64 with 2 cores and 3 GB RAM. Never overlap `cargo test`, `cargo clippy`, `docker/dev/linux-check.sh`, a Docker build or the mount e2e. Run long commands in the background (`run_in_background`) and wait for the completion notice (or `kill -0 <pid>`); never `until ! pgrep -f ...`.
- **The host is Linux.** `cargo clippy --locked --all-targets --features mindmount-cli/mount -- -D warnings` lints the Linux-only code natively (`crates/mindmount-cli/src/mount.rs` is `#[cfg(all(feature = "mount", target_os = "linux"))]`, so plain clippy never compiles it); Tasks 3, 5 and 7 and Task 8 run it. Task 5 also runs `docker/dev/linux-check.sh` (the mount-feature CLI tests).
- **Known flake:** a test can fail with "test environment did not start" (testkit container start under load). Rerun that test alone; if it passes, note it in the report and go on.
- **Never mount on the host.** Mount code runs only in `linux-check.sh`, `docker/mount-e2e/run.sh` and the playground.
- **Docker hygiene:** throwaway compose projects (`-p <name>`), each ended with `down -v`. Never a global `docker system prune` or `volume prune`.
- **Dependencies:** no new package. Task 2 makes the already-locked `http-body 1.1.0` a direct dependency of `mindmount-client` and adds tokio's `sync` and `macros` features there (workspace feature unification hides a missing feature in workspace builds, but `cargo build -p mindmount-client` alone needs them); `Cargo.lock` changes only in the client's dependency list. Run `cargo metadata --format-version 1 > /dev/null` (without `--locked`) once after that manifest edit, check `git diff Cargo.lock` adds only `"http-body"` to `mindmount-client`'s list, and commit `Cargo.lock` with Task 2. If the client crate lacks serde's `derive` feature, Task 3 adds it (features do not change the lock).
- **Spec tables:** each fix task marks its bug in the table row of `docs/specs/2026-11-08-mindmount-open-bugs.md` in the same commit: the "Bug" cell starts with `**Fixed** (wave 5). ` and the evidence section gets a `**Status:**` line right under its heading:

  ```markdown
  **Status:** fixed in wave 5 (this commit): <one sentence>; <test names>.
  ```

  Task 7 (the follow-up) has no spec row; its commit adds one line to wave 3's B-10 Status: `Client retry of this 503: wave 5 (this commit).` Task 8 replaces each `(this commit)` with the short hash.
- **House style:** match the surrounding code; comments only for a non-obvious why; named constants; doc comments state the rule and its reason (see `crates/mindmount-mount/src/core/write/`).
- **Commits:**
  - message `<type>(<scope>): <what changed>` in plain words, ending with the `Co-Authored-By` line your harness provides;
  - stage files by explicit path, never `git add -A` (the tree has untracked `.agents/`, `TASK.md`, `skills-lock.json` that are not ours);
  - commit on branch `fix/open-bugs-wave-5`, which starts from the head of `fix/open-bugs-wave-4` once all of wave 4 is committed. The PR is stacked on wave 4. If wave 4 is squash-merged first, the controller rebases with `git rebase --onto <new base> fix/open-bugs-wave-4 fix/open-bugs-wave-5`;
  - never push, merge or open a PR; the controller does that.
- **Line numbers** below are those of `fix/open-bugs-wave-4` at `b5b075a`. A later task that edits a file an earlier task changed finds the code by its text.

## Review Focus

Inputs the spec implies but no single fix covers. Each has its test in the owning task.

1. **A slow but live download** (a body that sends a chunk every half stall-timeout) must never be cut: the stall timeout is per chunk, not total. Task 1 checks it.
2. **A slow pipe into `mindmount put -`** (stdin that pauses longer than `request_timeout` before it ends) must succeed: the no-answer deadline starts only when the body has ended. Task 2 checks it.
3. **A newer server's error with a new code and no `request_id`** (or one that is not JSON at all) must keep its message when it has one and still say "(no error body)" when it has none. Task 3 covers both.
4. **A name that is plain text with a backslash or a non-ASCII letter** (`a\b`, `café`) prints unchanged: only control characters are escaped. Task 4 checks it.
5. **`settings set` racing another admin** must apply its own keys on top of the other admin's change, not fail and not undo it. Task 6 checks the re-read through the client against a stub, and the server's 412 against a real server.

## Decisions for the controller

- **B-01 with a `Download` type, not a stream adapter.** The client has no `futures` dependency; `Response::chunk()` under `tokio::time::timeout(stall_timeout, ..)` is what `read_body` already does. `read_response` and `read_at` return `Download { response, stall_timeout }` with `headers()`, `status()`, `async chunk(&mut self) -> Result<Option<Bytes>>` and `async bytes(self) -> Result<Bytes>`; a chunk that does not arrive within `stall_timeout` is `ClientError::Timeout`. `Client::checked` becomes a method that reads the error body through `read_body(response, self.config.stall_timeout)` (a stalled error body becomes "(no error body)" as an unreadable one does today, after at most `stall_timeout`). The body is still not retried (it is the caller's).
- **B-02 file:** the CLI reads `metadata()` and, only when `metadata.is_file()`, calls `put_with` with `WriteOptions { content_length: Some(metadata.len()), .. }`: the upload gets the existing length deadline and is sent with `Content-Length`. Anything else (a FIFO, a process substitution such as `/dev/fd/63`, a character device, a `/proc` file, whose `len()` is 0 or meaningless) goes through `client.put` as stdin does: the unknown-length path below. The choice is one small function, `known_length(&Metadata) -> Option<u64>`, so it has a unit test. A regular file that changes size while uploading fails at the server, as any short body does; accepted.
- **B-02 stdin (unknown length):** `put_with` wraps a body of unknown length in `BodyEnd` (an `http_body::Body` that forwards the inner body's frames and fires a `tokio::sync::oneshot` when the inner body returns `None`, or when it is dropped), and sends it once through a new `Client::send_streamed_upload` in `transport.rs` (which also decodes the JSON answer there, with the private `decode_error`). The response must arrive within `request_timeout` after the body ended; before that there is no client deadline (the server's 60 s body idle timeout, wave 3 B-08, bounds a stalled sender). A server that stops reading mid-body is not detected by the client: the server's own S3 timeouts end such a request. Recorded as accepted.
- **B-18 fallback, not a `#[serde(other)]` variant** (spec, Verified paragraph). `ClientError::Api` gains `unrecognized: Option<UnrecognizedError>` (`code: String`, `message: String`, `request_id: Option<String>`, `Serialize`), filled only when the typed `ApiError` parse fails and the body is a JSON object with string `code` and `message`. `code()` stays `None` for it, so every `ErrorCode` match (the mount's `errno.rs`) keeps working by status. The `ChangeOp` half of the spec's evidence is not done: the spec's Verified paragraph did not re-check it, and a `log` page that a newer server's new op cannot decode fails loudly (a decode error), not silently. Noted in the B-18 Status line.
- **B-19 in the CLI only** (the spec's default). Rejecting control characters in `FsPath` is a wire and data change and hits the mount (pjdfstest creates names with control characters). One display wrapper, `output::Escaped<'a>(pub &'a str)`, prints every char for which `char::is_control` is true as `char::escape_default`, and every other char as is. It is applied to every name, path, link target, principal and folder notice the `Text` impls print. A grep match's line text is file content and stays raw, as Unix `grep` prints it; `cat` stays raw. A name that contains a literal backslash prints as is, so `a\nb` (backslash, n) and `a<newline>b` look alike; the JSON output tells them apart. Accepted.
- **B-21 with an ETag and `If-Match` on the settings, not a PATCH route.** No migration: the tag is `"settings-<16 hex>"`, the first 8 bytes of the SHA-256 of `serde_json::to_vec(&TenantSettings)` (the decoded struct, so the stored JSON's key order does not matter). A `PUT` with `If-Match` reads the stored JSON and its decoded settings, checks the header with the existing `headers::check_read_if_match(headers, &tag)` (so a list or `*` behaves as on files; a mismatch is `AppError::changed_since_read()`, `412 version_conflict`), then writes with compare-and-swap: `UPDATE tenants SET settings = $2 WHERE id = $1 AND settings = $3` with `$3` the JSON it read; zero rows is also `changed_since_read()`. Without `If-Match` the `PUT` replaces unconditionally, as today (and `*` passes the check, then swaps against what it read). The client gains `update_tenant_settings(change)`, which reads with the tag, applies `change`, writes with `If-Match`, and on `VersionConflict` reads again and re-applies, at most `SETTINGS_UPDATE_ATTEMPTS = 3` times. The assignments are absolute values, so re-applying them on top of another admin's change is right. `set_tenant_settings` stays unconditional (its doc says so).
- **B-22 as the spec writes it:** `--token-file` conflicts with `--token`. Because clap counts an env value as given, `MINDMOUNT_TOKEN` in the environment plus `--token-file` (or `MINDMOUNT_TOKEN_FILE`) is a usage error (exit 2) naming both; the help text says so.
- **B-22 and `mindmount mount`:** the mount subcommand already has its own `MountArgs::token_file` (`--token-file`, env `MINDMOUNT_TOKEN_FILE`, "a token file wins over the connection's own auth", `crates/mindmount-cli/src/mount.rs`). Clap does not propagate a global into a subcommand that defines the same id, so keeping both would give the mount inconsistent rules depending on spelling. `MountArgs::token_file` is removed; the mount uses `connection.token_file` (`auth` becomes `connection.auth()`, `mount_config` sets `config.token_file = connection.token_file.clone()`). One rule for every command: the two conflict. The mount's "file wins" rule goes, in the README "Mount" options and the mount spec's `--token-file` line.
- **Follow-up: a marker header, not a guess from the status.** Some 503s happen after a write may have committed (a database whose commit answer was lost is "database unavailable"), so a 503 alone does not mean "did not run". The buffered-body middleware is the one place that answers before the handler starts. `AppError` gains `not_started: bool` (default false) and a builder `.not_started()`; `IntoResponse` inserts `x-mindmount-not-started: true` when set (the name is `mindmount_proto::wire::NOT_STARTED_HEADER`). Only the two `AppError`s of `limit_buffered_bodies` (no slot in time, server shutting down) set it. The client gets `Retry::NotStarted`: such a call is retried (per `ClientConfig::retry`) only when the answer is a 503 that carries the header; any other failure, a timeout included, is final. `edit` and `write_batch` use it.
- **Follow-up: a longer deadline for `edit` and `write-batch`.** The server may hold them for up to 10 s (buffered-body slot) plus 30 s (an edit's upload slot) before it answers, while `request_timeout` is 10 s, so today the client would time out exactly when the server's 503 is due. They get `Deadline::Queued`, the whole attempt within the new `ClientConfig::queued_timeout` (`DEFAULT_QUEUED_TIMEOUT = 60 s`, doc: above the server's default waits for a buffered-body slot and an upload slot).
- **Follow-up: `Retry-After` is honoured only for `Retry::NotStarted` retries.** For those, the pause is the larger of the jittered backoff and the answer's `Retry-After` seconds, capped at `MAX_RETRY_AFTER = 5 s`. Every other retry keeps today's backoff (100 ms / 400 ms / 1.6 s, jittered), so the mount's documented retry timing (mount spec "Retries" row, README "Mount") and its Ctrl-C bound are unchanged. Honouring `Retry-After` everywhere would re-time every read and keyed save against a server that sends `Retry-After: 1` on each 503, which wave 3's follow-up did not ask for.
- **Test stubs in `tests/it/client.rs`.** The existing `stub(respond)` helper's responder gets the request index and headers and returns `(StatusCode, String)`: no method, no response headers. Tests that need either (Tasks 3, 6 and 7) build an axum `Router` with their own counter and serve it with the existing `serve(Router)` helper; raw-socket servers (Tasks 1 and 2) follow `breaks_after_headers`. No new shared helper.
- **Per-task test scope.** Each task runs the tests of the crates it touches (see Global Constraints); Task 8 runs the whole workspace, `linux-check.sh` and the mount e2e.

## Flagged as dangerous

Nothing in wave 5 is skipped. Each change has a test that fails before it, and Task 8 runs the mount e2e against the changed client. The risks, all accepted because the project is not live:
- **The client's `read_response`/`read_at` return type changes** (B-01). Only the CLI and the server's client tests call them; the mount does not.
- **`ClientError::Api` gains a field** (B-18). Every struct pattern without `..` and every construction must change: the mount (`errno.rs:126` pattern, `:201` literal; `core/mod.rs:519,526` literals), the CLI (`output.rs:106` pattern is fine with its `..`; `:276` literal) and the server tests (`tests/it/client.rs:207` pattern). The mount's other sites already use `..`. The mount's behaviour stays (it matches on status).
- **`MINDMOUNT_TOKEN` exported plus `--token-file`** is now a usage error (B-22, spec's `conflicts_with`), for `mindmount mount` too: today the mount accepts both and the file wins. A sidecar spec that sets both (for example `MINDMOUNT_TOKEN` left over in its env next to `--token-file`) now exits 2 at start. The README's Kubernetes example passes only `--token-file`, so it is unaffected.
- **`edit` and `write-batch` wait up to 60 s** for an answer instead of 10 s (Follow-up), so a dead server is noticed later on those two calls.

## Task order

| Task | Item | Area | Red test |
|---|---|---|---|
| 1 | B-01 | client `Download`, `checked` reads the error body under the stall timeout, CLI `cat` | `it::client::a_streamed_read_that_stalls_after_the_headers_times_out`, `it::client::an_error_body_that_stalls_is_given_up_after_the_stall_timeout` |
| 2 | B-02 | CLI `put` of a file sends its length; an upload of unknown length must be answered within `request_timeout` of its end | `mindmount-cli it::files::put_of_a_local_file_sends_its_length`, `mindmount-cli commands::files::tests::only_a_regular_file_has_a_known_length`, `it::client::an_upload_of_unknown_length_times_out_when_no_answer_follows_its_end` |
| 3 | B-18 | client error fallback, CLI error rendering, compile edits in mount and tests | `it::client::an_error_with_an_unknown_code_keeps_its_message`, `mindmount-cli output::tests::an_unrecognized_error_prints_its_code_and_message` |
| 4 | B-19 | `output::Escaped`, every CLI `Text` impl | `mindmount-cli output::tests::control_characters_are_escaped_and_other_text_is_not`, `mindmount-cli commands::files::tests::a_listing_escapes_control_characters_in_names` |
| 5 | B-22 | CLI global `--token-file`; `mindmount mount` uses it instead of its own flag | `mindmount-cli it::basics::a_token_file_authenticates`, `mindmount-cli it::basics::token_and_token_file_conflict` |
| 6 | B-21 | settings `ETag`/`If-Match` on the server, `update_tenant_settings` in the client, CLI `settings set` | `it::settings::settings_carry_an_etag_and_a_stale_if_match_is_refused`, `it::client::update_tenant_settings_reapplies_its_change_after_a_conflict`, `openapi::tenant_settings_document_their_etag_and_if_match` |
| 7 | Follow-up (wave 3 B-10) | `x-mindmount-not-started` on the cap's 503 (and in OpenAPI), `Retry::NotStarted` with its `Retry-After` pause, `Deadline::Queued` | `it::batch::the_buffered_body_cap_says_the_request_did_not_start`, `openapi::the_buffered_body_cap_documents_its_not_started_header`, `it::client::a_not_started_edit_is_sent_again`, `it::client::edit_may_wait_longer_than_a_metadata_call`, `it::client::a_not_started_retry_waits_for_retry_after` |
| 8 | all | full checks, `linux-check.sh`, mount e2e, spec summary | none |

---

### Task 1: B-01, a streamed read stalls into a timeout

**Files:**
- Modify: `crates/mindmount-client/src/endpoints/files.rs` (`read_response`, `read_at`, `stream_from`, `:148-168`; new `Download`)
- Modify: `crates/mindmount-client/src/transport.rs` (`Client::checked` `:373-380` becomes a `&self` method using `read_body`; `read_body` becomes `pub(crate)`)
- Modify: `crates/mindmount-client/src/endpoints/mod.rs` (`pub use files::{Download, ..}`), `crates/mindmount-client/src/lib.rs` (re-export `Download` from `endpoints`)
- Modify: `crates/mindmount-cli/src/commands/cat.rs` (`CatFile::read`, `stream_to_stdout`, the `cat` loop; drop the now unused `use futures::StreamExt`)
- Modify: `crates/mindmount-server/tests/it/client_routes.rs` (`restore_brings_back_an_old_version_that_read_at_also_serves` reads through `Download::chunk`; drop the now unused `use futures::StreamExt`; `read_at_an_unknown_change_is_not_found` keeps its `unwrap_err`, which needs `Download: Debug`)
- Test: `crates/mindmount-server/tests/it/client.rs`
- Modify: `README.md` (CLI section: one sentence that `cat` gives up on a body that sends nothing for 10 s), the open-bugs spec (B-01 row and section)

**Interfaces:**
- Produces: `#[derive(Debug)] pub struct Download` in `mindmount_client` (`Debug` because `Result<Download>::unwrap_err` needs it) with `pub fn status(&self) -> StatusCode`, `pub fn headers(&self) -> &HeaderMap`, `pub async fn chunk(&mut self) -> Result<Option<Bytes>>`, `pub async fn bytes(self) -> Result<Bytes>`; `Client::read_response(&self, path) -> Result<Download>`, `Client::read_at(&self, path, change_id) -> Result<Download>`.

- [ ] **Step 1: Add the name with today's behaviour.** Add `Download` holding the `Response` and the `stall_timeout`, whose `chunk` is `self.response.chunk().await` with no timeout and whose `bytes` is `self.response.bytes().await`; make `read_response`/`read_at` return it; update `cat.rs` and `client_routes.rs` to use it. It builds; behaviour is unchanged.

- [ ] **Step 2: Write the failing tests** in `tests/it/client.rs`, next to `a_body_that_stalls_after_the_headers_is_retried`. Generalise `breaks_after_headers` to take the status line (`"200 OK"` for its existing callers) so a test can send `"500 Internal Server Error"` headers and then stall.

```rust
/// A streamed read is the caller's to consume, so it is not retried; a chunk that does not
/// come within the stall timeout fails it instead of waiting forever (B-01).
#[tokio::test]
async fn a_streamed_read_that_stalls_after_the_headers_times_out() {
    let (url, _) = breaks_after_headers(1, Break::Stall, "200 OK").await;
    let config = ClientConfig { stall_timeout: Duration::from_millis(200), ..fast_config(1) };
    let fs = Client::with_config(url, open_auth(), config).unwrap();
    let mut download = fs.read_response(&p("/a")).await.unwrap();
    let chunk = tokio::time::timeout(Duration::from_secs(2), download.chunk())
        .await
        .expect("the stall timeout ends the read");
    assert!(matches!(chunk, Err(ClientError::Timeout)), "{chunk:?}");
}

/// An error response whose body stalls is reported after the stall timeout.
#[tokio::test]
async fn an_error_body_that_stalls_is_given_up_after_the_stall_timeout() {
    let (url, _) = breaks_after_headers(1, Break::Stall, "500 Internal Server Error").await;
    let config = ClientConfig { stall_timeout: Duration::from_millis(200), ..fast_config(1) };
    let fs = Client::with_config(url, open_auth(), config).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), fs.read_response(&p("/a")))
        .await
        .expect("the stall timeout ends the error body");
    assert_eq!(result.unwrap_err().status(), Some(500));
}
```

Add the Review Focus 1 test: a raw server that sends `200` headers with `content-length: 3`, then `a`, `b`, `c` 120 ms apart; with `stall_timeout` 200 ms, `download.bytes()` returns `abc` (`a_slow_but_live_download_is_not_cut`).

- [ ] **Step 3: Run them.** `cargo test --locked -p mindmount-server --test it client::a_streamed_read`, then `client::an_error_body_that_stalls`. Expected: FAIL (the outer 2 s timeout runs out: "the stall timeout ends ...").
- [ ] **Step 4: Implement.** `chunk`: `tokio::time::timeout(self.stall_timeout, self.response.chunk())`, elapsed → `ClientError::Timeout`, a reqwest error through `ClientError::from`. `bytes`: `read_body(self.response, self.stall_timeout)`. `checked(&self, response)`: a success passes through; else `read_body(response, self.config.stall_timeout).await.unwrap_or_default()` into `ClientError::from_response`. `stream_from` builds the `Download` with `self.config.stall_timeout`. Doc comment on `Download`: the rule (each chunk within the stall timeout) and the reason (a server that stops mid-body would otherwise hold the caller forever).
- [ ] **Step 5: Run** the three tests, then `client::` and `client_routes::`, then `cargo test --locked -p mindmount-cli --test it cat::`. Expected: PASS.
- [ ] **Step 6: Docs and spec.** README CLI section: "`cat` gives up on a file whose body sends nothing for 10 s (the client's stall timeout) and reports a timeout." Spec: B-01 row `**Fixed** (wave 5). `; Status: `fixed in wave 5 (this commit): `read_response`/`read_at` return a `Download` whose every chunk must arrive within `stall_timeout`, and an error body is read under the same timeout; `it::client::a_streamed_read_that_stalls_after_the_headers_times_out`, `it::client::an_error_body_that_stalls_is_given_up_after_the_stall_timeout`.`
- [ ] **Step 7: Checks.** fmt, clippy, then `cargo test --locked -p mindmount-client`, `cargo test --locked -p mindmount-server` (background) and `cargo test --locked -p mindmount-cli`, one after the other.
- [ ] **Step 8: Commit.** Stage the files above. Message: `fix(client): time out a streamed read whose body stalls`.

---

### Task 2: B-02, uploads always have a deadline

**Files:**
- Modify: `crates/mindmount-cli/src/commands/files.rs` (`Put`, `:120-130`)
- Modify: `crates/mindmount-client/src/endpoints/files.rs` (`put_with`)
- Create: `crates/mindmount-client/src/body_end.rs` (`BodyEnd`); Modify: `crates/mindmount-client/src/lib.rs` (`mod body_end;`)
- Modify: `crates/mindmount-client/src/transport.rs` (`send_streamed_upload`, which decodes the JSON answer with the private `decode_error`; `Deadline::Upload` doc)
- Modify: `crates/mindmount-client/Cargo.toml` (`http-body = "1.1.0"`, tokio features `sync` and `macros`), `Cargo.lock`
- Test: `crates/mindmount-cli/tests/it/files.rs`, `crates/mindmount-server/tests/it/client.rs`
- Modify: `README.md` (CLI `put` row or note), the open-bugs spec (B-02 row and section)

**Interfaces:**
- Consumes: Task 1's `Client::checked(&self, ..)` and `read_body`.
- Produces: `pub(crate) struct BodyEnd<B> { inner: B, ended: Option<oneshot::Sender<()>> }` with `BodyEnd::new(inner: reqwest::Body) -> (Self, oneshot::Receiver<()>)`, implementing `http_body::Body<Data = Bytes, Error = reqwest::Error>`; `Client::send_streamed_upload<T: DeserializeOwned>(&self, builder: RequestBuilder, ended: oneshot::Receiver<()>) -> Result<T>`; in the CLI, `fn known_length(metadata: &std::fs::Metadata) -> Option<u64>` (`Some(len)` only for a regular file).

- [ ] **Step 1: Write the failing CLI test** in `crates/mindmount-cli/tests/it/files.rs`. It needs no testkit server: a raw `tokio::net::TcpListener` reads the request head (until `\r\n\r\n`) and records whether it has a `content-length:` header (case-insensitive). It must read the body in either framing: `content-length` bytes, or a chunked body up to its last chunk `0\r\n\r\n` (the red run is chunked; a server that waits for the wrong framing hangs instead of failing the assertion). Then it answers `200` with the JSON of `EntryMeta::implicit_dir(FsPath::parse("/r.txt").unwrap(), true)` (`content-type: application/json`, `connection: close`). Run the binary with `--server http://<addr>` directly (`tokio::process::Command::new(env!("CARGO_BIN_EXE_mindmount"))`, `env_remove` the `MINDMOUNT_*` variables as `harness.rs` does).

```rust
/// A local file has a known length: `put` sends it as `Content-Length`, which also gives the
/// upload its deadline (B-02).
#[tokio::test]
async fn put_of_a_local_file_sends_its_length() {
    // write 5 bytes to a tempfile; serve once as above
    // mindmount --server <url> put <tempfile> /r.txt → exit 0
    // assert the recorded head had content-length: 5
}
```

- [ ] **Step 2: Run it.** `cargo test --locked -p mindmount-cli --test it files::put_of_a_local_file`. Expected: FAIL (the request is chunked, no `content-length`).
- [ ] **Step 3: Implement the file half.** In `Put`, for a path other than `-`: open the file, `let metadata = file.metadata().await.with_context(..)?;`, and when `known_length(&metadata)` is `Some(length)`, call `client.put_with(&remote, Body::wrap_stream(ReaderStream::new(file)), &WriteOptions { content_length: Some(length), ..WriteOptions::default() })`; otherwise `client.put(&remote, body, None)` as stdin does (a FIFO, `/dev/fd/N` of a process substitution, a device or a `/proc` file reports a length of 0 or a meaningless one). Doc comment on `known_length`: the rule and that reason.
- [ ] **Step 4: Run it**, and add the decision's unit test in `commands/files.rs` tests: `only_a_regular_file_has_a_known_length` (a tempfile's metadata gives `Some(5)`; `std::fs::metadata("/dev/null")`, a character device, gives `None`). A FIFO test is not needed in-process: `/dev/null` exercises the same branch. Expected: PASS.
- [ ] **Step 5: Write the failing client tests** in `tests/it/client.rs`. A raw server reads the request head and a chunked body up to its last chunk (`0\r\n\r\n`), then answers nothing for 5 s (`answers_nothing_after_the_body`).

```rust
/// An upload of unknown length (stdin) has no total deadline, but once its body has ended
/// the answer must come within `request_timeout` (B-02).
#[tokio::test]
async fn an_upload_of_unknown_length_times_out_when_no_answer_follows_its_end() {
    let url = answers_nothing_after_the_body().await;
    let config = ClientConfig { request_timeout: Duration::from_millis(200), ..fast_config(1) };
    let fs = Client::with_config(url, open_auth(), config).unwrap();
    let body = reqwest::Body::wrap_stream(futures::stream::iter([Ok::<_, std::io::Error>(
        bytes::Bytes::from_static(b"hello"),
    )]));
    let put = tokio::time::timeout(Duration::from_secs(2), fs.put(&p("/a"), body, None))
        .await
        .expect("the answer deadline after the body ends");
    assert!(matches!(put, Err(ClientError::Timeout)), "{put:?}");
}
```

Add the Review Focus 2 test, `a_slow_stream_upload_is_not_cut_before_its_end`: `request_timeout` 200 ms; the body stream yields `he`, sleeps 400 ms, yields `llo`, ends; the server (the `serve(Router)` helper, a handler that reads the whole body and answers `EntryMeta::implicit_dir` JSON) answers at once; the `put` succeeds.

- [ ] **Step 6: Run them.** `cargo test --locked -p mindmount-server --test it client::an_upload_of_unknown_length`. Expected: FAIL (the outer 2 s timeout runs out). The slow-stream test passes before and after (it guards the fix).
- [ ] **Step 7: Implement the stdin half.** Manifest edit, then the `Cargo.lock` step from Global Constraints. `BodyEnd::poll_frame` forwards the inner frame; on `Poll::Ready(None)` it takes and fires the sender; `Drop` fires it too (a body dropped early starts the answer clock as well, and the request fails on its own). `is_end_stream` and `size_hint` forward. In `put_with`, when `length` is `None`: wrap the body (`reqwest::Body::wrap(body_end)`), apply `opts`, and return `self.send_streamed_upload(builder, ended).await`; otherwise keep today's path. `send_streamed_upload`: build the request, apply `AuthState` once, and race with `tokio::select!` `self.http.execute(request)` against `async { let _ = ended.await; tokio::time::sleep(self.config.request_timeout).await }` (the latter → `ClientError::Timeout`); then read the body with `read_body`, `.checked()` it as a `Buffered`, and decode the JSON with `decode_error::<T>` as `json` does. No retry: the body cannot be sent again. Update `Deadline::Upload`'s doc ("unbounded while an unknown-length body is still being sent; then within `request_timeout`").
- [ ] **Step 8: Run** both client tests, then `client::`. Expected: PASS.
- [ ] **Step 9: Docs and spec.** README CLI section: "`put` of a local file sends its length, so the upload has a deadline (10 s plus 1 s per MiB); `put -` (stdin) must be answered within 10 s of the end of its input." Spec: B-02 row and Status: `fixed in wave 5 (this commit): `put` of a local file sends `Content-Length` (length deadline); an upload of unknown length must be answered within `request_timeout` after its body ends; `mindmount-cli it::files::put_of_a_local_file_sends_its_length`, `it::client::an_upload_of_unknown_length_times_out_when_no_answer_follows_its_end`.`
- [ ] **Step 10: Checks.** fmt, clippy, `cargo test --locked -p mindmount-client`, `cargo test --locked -p mindmount-server`, `cargo test --locked -p mindmount-cli`.
- [ ] **Step 11: Commit.** Stage the files above with `Cargo.lock`. Message: `fix(client): give every upload a deadline`.

---

### Task 3: B-18, an unknown error code keeps its message

**Files:**
- Modify: `crates/mindmount-client/src/error.rs` (`ClientError::Api`, `from_response`, new `UnrecognizedError`, Display)
- Modify: `crates/mindmount-client/src/lib.rs` (export `UnrecognizedError`)
- Modify: `crates/mindmount-cli/src/output.rs` (`render_error`, the `api_error` test helper)
- Modify (add `unrecognized: None`, or `..` to a pattern): `crates/mindmount-mount/src/errno.rs` (`:126` pattern, `:201` literal), `crates/mindmount-mount/src/core/mod.rs` (`:519`, `:526` literals in tests), `crates/mindmount-cli/src/output.rs` (`:276` literal; the `:106` pattern already has `..`), `crates/mindmount-server/tests/it/client.rs` (`:207` pattern in `api_errors_carry_the_server_error_body`). The mount's `remote.rs`, `core/write/upload.rs`, `tests/common/mod.rs` and `tests/it/remote.rs` already use `..` and need no change.
- Test: `crates/mindmount-server/tests/it/client.rs`, `crates/mindmount-cli/src/output.rs` (tests module)
- Modify: the open-bugs spec (B-18 row and section)

**Interfaces:**
- Produces: `ClientError::Api { status: u16, error: Option<ApiError>, unrecognized: Option<UnrecognizedError> }`; `#[derive(Debug, Clone, PartialEq, Serialize)] pub struct UnrecognizedError { pub code: String, pub message: String, pub request_id: Option<String> }`.

- [ ] **Step 1: Add the field with today's behaviour** (`unrecognized` always `None`) and fix every construction and pattern listed above. It builds.
- [ ] **Step 2: Write the failing tests.** In `tests/it/client.rs`, a `Router` stub (through the existing `serve(Router)` helper; see "Decisions for the controller", test stubs) answering `409` with body `{"code":"brand_new_code","message":"the newer reason","request_id":"r1"}`:

```rust
/// A newer server's new error code must not cost an older client the message (B-18).
#[tokio::test]
async fn an_error_with_an_unknown_code_keeps_its_message() {
    // fs.stat(&p("/a")) → Err
    // assert_eq!(error.status(), Some(409)); assert_eq!(error.code(), None);
    // assert!(error.to_string().contains("the newer reason"), "{error}");
    // match error { ClientError::Api { unrecognized: Some(u), .. } => {
    //     assert_eq!(u.code, "brand_new_code"); assert_eq!(u.request_id.as_deref(), Some("r1")) } .. }
}
```

  Review Focus 3, in the same test file: a 409 whose body is `{"code":"brand_new_code","message":"m"}` keeps `m` (no `request_id`), and a 502 whose body is `<html>` still displays `(no error body)`.

  In `output.rs` tests: `an_unrecognized_error_prints_its_code_and_message`: text mode renders `brand_new_code: the newer reason`; JSON mode renders the `UnrecognizedError` as one JSON line with `code`, `message`, `request_id`.

- [ ] **Step 3: Run them.** `cargo test --locked -p mindmount-server --test it client::an_error_with_an_unknown_code`, then `cargo test --locked -p mindmount-cli --bin mindmount output::tests::an_unrecognized`. Expected: FAIL ("(no error body)").
- [ ] **Step 4: Implement.** `from_response`: try `ApiError`; on failure, parse a private lenient struct `{ code: String, message: String, request_id: Option<String> }` (serde, unknown fields ignored) into `unrecognized`. Display: the message of `error`, else of `unrecognized`, else `(no error body)`. `render_error`: an `unrecognized` error renders like an `ApiError` (`code: message` in text, its JSON in `--json`).
- [ ] **Step 5: Run** the tests, then `client::`. Expected: PASS.
- [ ] **Step 6: Spec.** B-18 row and Status: `fixed in wave 5 (this commit): when the typed parse fails, the client keeps `code`, `message` and `request_id` as `ClientError::Api::unrecognized`, and the CLI prints them; the `ChangeOp` half is not done (a new op still fails the page with a decode error, loudly); `it::client::an_error_with_an_unknown_code_keeps_its_message`, `mindmount-cli output::tests::an_unrecognized_error_prints_its_code_and_message`.`
- [ ] **Step 7: Checks.** fmt, clippy (also `--features mindmount-cli/mount`, since mount code changed), `cargo test --locked -p mindmount-client`, `-p mindmount-server`, `-p mindmount-cli`, `-p mindmount-mount`.
- [ ] **Step 8: Commit.** Message: `fix(client): keep the message of an error with an unknown code`.

---

### Task 4: B-19, the CLI escapes control characters in names

**Files:**
- Modify: `crates/mindmount-cli/src/output.rs` (`Escaped`; `Written`'s path. `Done` prints nothing in text mode, so it needs no change)
- Modify: `crates/mindmount-cli/src/commands/files.rs` (`ListResponse`, `EntryMeta`, `TreeResponse` and its notices, `LookupResponse`), `commands/search.rs` (grep paths, glob paths), `commands/history.rs` (`ChangesResponse` paths and actor, `VersionsResponse`'s actor: it prints no path), `commands/admin.rs` (`AclResponse` carrier and entries, `ReadableIdsResponse` paths)
- Test: `crates/mindmount-cli/src/output.rs` and `src/commands/files.rs` (tests modules)
- Modify: `README.md` (CLI output paragraph), `docs/specs/2026-11-06-mindmount-cli-design.md` (output rules), the open-bugs spec (B-19 row and section)

**Interfaces:**
- Produces: `pub struct Escaped<'a>(pub &'a str)` in `crate::output`, `impl fmt::Display`.

- [ ] **Step 1: Add `Escaped` with today's behaviour** (writes the text unchanged).
- [ ] **Step 2: Write the failing tests.**

```rust
// output.rs tests
#[test]
fn control_characters_are_escaped_and_other_text_is_not() {
    assert_eq!(Escaped("a\nb\tc\u{1b}[31m").to_string(), "a\\nb\\tc\\u{1b}[31m");
    assert_eq!(Escaped("caf\u{e9} a\\b").to_string(), "caf\u{e9} a\\b"); // Review Focus 4
}

// commands/files.rs tests
#[test]
fn a_listing_escapes_control_characters_in_names() {
    // a ListResponse with one file entry named "x\n/etc/passwd" (size 1)
    // printed text is exactly one line: "file\t1\tx\\n/etc/passwd\n"
}
```

- [ ] **Step 3: Run them.** `cargo test --locked -p mindmount-cli --bin mindmount control_characters`, then `a_listing_escapes`. Expected: FAIL (raw newline).
- [ ] **Step 4: Implement** `Escaped` per "Decisions for the controller" (B-19) and wrap every name, path, link target, principal and folder notice the listed `Text` impls print (`Escaped(entry.name.as_str())`, `Escaped(path.as_str())`). Grep match text stays raw. JSON output is unchanged. Error output (`render_error` prints the server's `message`, which can quote a path) is not escaped: it goes to stderr, not to a record stream that scripts split, and a later change can wrap it if needed. Accepted; say so in the report.
- [ ] **Step 5: Run** both tests, then `cargo test --locked -p mindmount-cli`. Expected: PASS.
- [ ] **Step 6: Docs and spec.** README CLI: "Text output prints a control character in a name as its escape (`\n`, `\u{1b}`), so one record stays one line; `--json` has the exact names." CLI design spec, output rules: the same sentence. Spec: B-19 row and Status: `fixed in wave 5 (this commit): CLI text output escapes control characters in names and paths (`output::Escaped`); `FsPath` still accepts them (a wire and mount change, not made); `mindmount-cli output::tests::control_characters_are_escaped_and_other_text_is_not`, `commands::files::tests::a_listing_escapes_control_characters_in_names`.`
- [ ] **Step 7: Checks.** fmt, clippy, `cargo test --locked -p mindmount-cli`.
- [ ] **Step 8: Commit.** Message: `fix(cli): escape control characters in names in text output`.

---

### Task 5: B-22, `--token-file`

**Files:**
- Modify: `crates/mindmount-cli/src/commands/mod.rs` (`Connection`, `auth`)
- Modify: `crates/mindmount-cli/src/mount.rs` (remove `MountArgs::token_file` `:22-24` and the private `auth` `:77-82`; `run_blocking` uses `connection.auth()`; `mount_config` sets `config.token_file = connection.token_file.clone()`; the tests' `Connection { .. }` literals `:88-92`, `:166-169` gain `token_file`; `a_token_file_wins_over_a_token` `:156` becomes `a_connection_token_file_reaches_the_mount_config`: a connection with `token_file: Some("/run/token")` gives `config.token_file == Some(..)` and `connection.auth()` is `Auth::TokenFile`)
- Modify: `crates/mindmount-cli/tests/it/harness.rs` (`env_remove("MINDMOUNT_TOKEN_FILE")`)
- Test: `crates/mindmount-cli/tests/it/basics.rs`
- Modify: `README.md` (CLI connection sentence, `:88`; "Mount" options `:331` and `:341-343`: `--token-file` and `--token` conflict, the "wins over" sentence goes), `docs/specs/2026-10-24-mindmount-mount-design.md` (`--token-file` line `:114-115`: say it conflicts with `--token` / `MINDMOUNT_TOKEN`), `docs/specs/2026-11-06-mindmount-cli-design.md` (global options), the open-bugs spec (B-22 row and section)

**Interfaces:**
- Produces: `Connection { server, token: Option<String>, token_file: Option<PathBuf>, tenant }`; `auth()` gives `Auth::TokenFile(path)` for `token_file`. `MountArgs` loses `token_file`.

- [ ] **Step 1: Add the field with today's behaviour**: `#[arg(long, global = true, env = "MINDMOUNT_TOKEN_FILE")] pub token_file: Option<PathBuf>` (no `conflicts_with` yet) that `auth()` ignores. In the same step remove `MountArgs::token_file` and make `mount.rs` read `connection.token_file` exactly as it read its own field (file wins in its private `auth`), so the mount keeps today's behaviour and the global and subcommand ids no longer clash.
- [ ] **Step 2: Write the failing tests** in `tests/it/basics.rs`:

```rust
/// A token in a file stays out of argv and shell history (B-22).
#[tokio::test]
async fn a_token_file_authenticates() {
    let (fs, issuer) = Fs::jwt().await;
    // write issuer's token for a principal with "fs:read fs:write" to a
    // tempfile::NamedTempFile (removed on drop)
    // fs.run_stdin(&["--token-file", path, "put", "-", "/t.txt"], b"x") → success
    // and fs.run(&["--token-file", path, "ls", "/"]) lists t.txt
}

#[tokio::test]
async fn token_and_token_file_conflict() {
    let fs = Fs::open().await;
    let ran = fs.run(&["--token", "x", "--token-file", "/nope", "ls", "/"]).await;
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("--token-file"), "{}", ran.stderr);
}
```

  Mint the token with `issuer.token(&fs.server.tenant, "ann", "fs:read fs:write", None)` (testkit `JwtIssuer::token`).
- [ ] **Step 3: Run them.** `cargo test --locked -p mindmount-cli --test it basics::a_token_file`, then `basics::token_and_token_file_conflict`. Expected: both FAIL (the first: open mode answers 401, the server is in JWT mode; the second: no conflict yet, so `ls` runs and exits 0 or 1, not 2).
- [ ] **Step 4: Implement.** Add `conflicts_with = "token"` to `--token-file`. `auth()`: `token_file`, else `token`, else open mode. `mount.rs`: drop its private `auth`, use `connection.auth()`, and rename/rewrite its token test as in Files. Help on `--token`: "Visible in process listings and shell history; prefer --token-file or MINDMOUNT_TOKEN." Help on `--token-file`: "A file holding the JWT, read again when it changes. Conflicts with --token (and MINDMOUNT_TOKEN)."
- [ ] **Step 5: Run** both, then `basics::`. Expected: PASS.
- [ ] **Step 6: Docs and spec.** README `:88`: "authenticates with `--token-file` / `MINDMOUNT_TOKEN_FILE` (a JWT file) or `--token` / `MINDMOUNT_TOKEN`; the two conflict, and `--token` shows in process listings." README "Mount" options: the `--token-file` bullet loses "It wins over `--token`" and says the two conflict (as for every command). Mount design spec `--token-file` line: the same. CLI design spec: the same in the global options. Spec: B-22 row and Status: `fixed in wave 5 (this commit): global `--token-file` (`MINDMOUNT_TOKEN_FILE`) mapped to `Auth::TokenFile`, conflicting with `--token`; `mindmount mount` uses it instead of its own flag; `mindmount-cli it::basics::a_token_file_authenticates`, `it::basics::token_and_token_file_conflict`.`
- [ ] **Step 7: Checks.** fmt, clippy, `cargo clippy --locked --all-targets --features mindmount-cli/mount -- -D warnings` (compiles `mount.rs`), `cargo test --locked -p mindmount-cli`, then `docker/dev/linux-check.sh` (background; it runs the mount-feature CLI tests, including `cli_definition_is_valid` with `mount` and the `mount.rs` tests).
- [ ] **Step 8: Commit.** Message: `feat(cli): read the token from a file with --token-file`.

---

### Task 6: B-21, `settings set` cannot lose another admin's change

**Files:**
- Modify: `crates/mindmount-server/src/store/settings.rs` (`settings_etag`, `get_stored`, `put` takes `swap_from: Option<&serde_json::Value>`)
- Modify: `crates/mindmount-server/src/api/admin.rs` (`get_settings`, `put_settings`: `ETag` header out, `If-Match` in through `headers::check_read_if_match`; utoipa)
- Modify: `crates/mindmount-client/src/endpoints/admin.rs` (`update_tenant_settings`, `SETTINGS_UPDATE_ATTEMPTS`)
- Modify: `crates/mindmount-cli/src/commands/admin.rs` (`SettingsCommand::Set`)
- Test: `crates/mindmount-server/tests/it/settings.rs`, `crates/mindmount-server/tests/it/client.rs`, `crates/mindmount-server/tests/openapi.rs`
- Modify: `README.md` (`settings set` paragraph, `:135-137`; API "Conditional and retried requests" list, `:186`), `docs/specs/2026-10-23-mindmount-server-design.md` (`PUT /v1/tenant/settings` row), `docs/specs/2026-11-06-mindmount-cli-design.md` ("settings set", the lost-update sentence at `:111-113`), the open-bugs spec (B-21 row and section)

**Interfaces:**
- Consumes: wave 4's `store::settings::put(state, tenant, actor, settings)` and its log line; `api::headers::check_read_if_match`.
- Produces: `store::settings::settings_etag(&TenantSettings) -> ETag`; `store::settings::get_stored(db, tenant) -> AppResult<(TenantSettings, serde_json::Value)>` (`get` keeps its signature on top of it); `put(state, tenant, actor, settings, swap_from: Option<&serde_json::Value>)` (with `Some(json)`, zero updated rows is `AppError::changed_since_read()`); `Client::update_tenant_settings(&self, change: impl Fn(&mut TenantSettings)) -> Result<TenantSettings>`.

- [ ] **Step 1: Write the failing server test** in `tests/it/settings.rs`:

```rust
/// Settings carry a tag; a PUT with a tag that no longer names them is refused (B-21).
#[tokio::test]
async fn settings_carry_an_etag_and_a_stale_if_match_is_refused() {
    // GET → 200 with ETag e1
    // PUT inline_limit(10) with If-Match e1 → 200 with ETag e2 != e1
    // PUT inline_limit(20) with If-Match e1 → 412, code version_conflict
    // stored_settings(&app) is still inline_limit(10)
    // PUT inline_limit(30) with no If-Match → 200 (unconditional replace is kept)
}
```

- [ ] **Step 2: Run it.** `cargo test --locked -p mindmount-server --test it settings::settings_carry`. Expected: FAIL (no `ETag` header).
- [ ] **Step 3: Implement the server behaviour** per "Decisions for the controller" (B-21): `put_settings` takes `HeaderMap`; with an `If-Match` header it calls `get_stored`, `check_read_if_match(&headers, &settings_etag(&current))?`, then `put(.., Some(&stored_json))`; without one, `put(.., None)`. Both handlers set `ETag` on the answer (`put_settings`: the tag of the settings it stored). Leave the utoipa annotations for Step 5.
- [ ] **Step 4: Write the failing OpenAPI test** in `tests/openapi.rs`, `tenant_settings_document_their_etag_and_if_match`: `put /v1/tenant/settings` lists an `if-match` header parameter and a `412` response. Run it: `cargo test --locked -p mindmount-server --test openapi tenant_settings_document`. Expected: FAIL (neither is documented yet).
- [ ] **Step 5: Document it.** utoipa: `get` documents the `etag` response header; `put` adds `("if-match" = Option<String>, Header, description = "Store only if the settings still have this ETag; 412 otherwise")`, the `etag` response header and `PreconditionFailed`. Run the OpenAPI test again. Expected: PASS.
- [ ] **Step 6: Write the failing client test** in `tests/it/client.rs`: an axum `Router` stub with a request counter, served with the existing `serve(Router)` helper (the `stub` helper's responder gets neither the method nor a way to send headers). `GET` answers `{}` with `ETag: "settings-1"` the first time and `{"snapshot_keep_last":7}` with `ETag: "settings-2"` the second time; the first `PUT` answers `412` with a `version_conflict` `ApiError` body; the second `PUT` must carry `If-Match: "settings-2"` and answers its body back.

```rust
/// Another admin's change between our read and our write is kept: we read again and
/// re-apply our own key (B-21, Review Focus 5).
#[tokio::test]
async fn update_tenant_settings_reapplies_its_change_after_a_conflict() {
    // fs.update_tenant_settings(|s| s.snapshot_retention_days = Some(30)) → Ok(settings)
    // settings == { snapshot_keep_last: Some(7), snapshot_retention_days: Some(30), .. }
    // the stub saw GET, PUT, GET, PUT, and the last PUT's If-Match was "settings-2"
}
```

  First add `update_tenant_settings` with today's behaviour (GET, apply, unconditional `PUT`); the test fails on the request sequence.
- [ ] **Step 7: Implement the client and the CLI.** `update_tenant_settings`: read with `send` (keep the `ETag` header), apply `change`, `PUT` with `If-Match` (`Retry::No`); on `ErrorCode::VersionConflict` go round again, at most `SETTINGS_UPDATE_ATTEMPTS` (3) rounds, then return the last error. CLI `Set`: `client.update_tenant_settings(|settings| for a in &assignments { a.apply(settings) })`; update the comment above it.
- [ ] **Step 8: Run** the three tests, then `settings::`, `client::`, the `openapi` binary and `cargo test --locked -p mindmount-cli --test it admin::`. Expected: PASS.
- [ ] **Step 9: Docs and spec.** README `settings set` paragraph: it reads the settings with their tag, writes with `If-Match`, and on a conflict reads again and re-applies the named keys (up to 3 times). README API list: `GET`/`PUT /v1/tenant/settings` carry an `ETag`; `PUT` takes `If-Match` (412 when stale). Server design spec row and CLI design spec "settings set" (replace the lost-update sentence). Spec: B-21 row and Status: `fixed in wave 5 (this commit): settings `ETag` (hash of the stored settings) and `If-Match` with compare-and-swap (412), and `settings set` re-reads and re-applies on a conflict; `it::settings::settings_carry_an_etag_and_a_stale_if_match_is_refused`, `it::client::update_tenant_settings_reapplies_its_change_after_a_conflict`, `openapi::tenant_settings_document_their_etag_and_if_match`.`
- [ ] **Step 10: Checks.** fmt, clippy, `cargo test --locked -p mindmount-client`, `cargo test --locked -p mindmount-server`, `cargo test --locked -p mindmount-cli`.
- [ ] **Step 11: Commit.** Message: `fix(settings): guard settings changes with an ETag and If-Match`.

---

### Task 7: wave 3 follow-up, the buffered-body cap's 503 is retried

**Files:**
- Modify: `crates/mindmount-proto/src/wire.rs` (`NOT_STARTED_HEADER`)
- Modify: `crates/mindmount-server/src/error.rs` (`AppError::not_started` field and builder; `IntoResponse` header)
- Modify: `crates/mindmount-server/src/api/buffered.rs` (both errors of `limit_buffered_bodies` call `.not_started()`)
- Modify: `crates/mindmount-server/src/openapi.rs` (`error_responses::UnavailableNotStarted`: `#[derive(IntoResponses)] #[response(status = 503, headers(("x-mindmount-not-started" = String, description = "true: the request did not start and may be sent again")))]`, with a one-line doc; the shared `Unavailable` stays for every other route)
- Modify: `crates/mindmount-server/src/api/batch.rs` (`write_batch_handler`, `:21`), `api/tree_ops.rs` (`edit_handler`, `:90`): `Unavailable` → `UnavailableNotStarted` in `responses(..)` (`read_batch` keeps `Unavailable`)
- Modify: `crates/mindmount-client/src/transport.rs` (`Retry::NotStarted`, `Deadline::Queued`, `Answer::headers`, `is_transient`, the `Retry-After` pause for not-started retries, `MAX_RETRY_AFTER`), `src/config.rs` (`queued_timeout`, `DEFAULT_QUEUED_TIMEOUT`), `src/endpoints/files.rs` (`edit`), `src/endpoints/batch.rs` (`write_batch`)
- Modify: `crates/mindmount-mount/tests/common/mod.rs` (`no_retry_config` lists every `ClientConfig` field: add `queued_timeout: Duration::from_secs(1)`)
- Modify: `crates/mindmount-server/tests/it/client.rs` `metadata_and_stall_calls_time_out_on_a_silent_server` (`:28`): it calls `edit` and `write_batch` against a silent server and asserts an elapsed time under 2 s, so its config gains `queued_timeout: Duration::from_millis(200)`, and its doc comment says `edit` and `write-batch` use the queued deadline
- Test: `crates/mindmount-server/tests/it/batch.rs`, `crates/mindmount-server/tests/it/client.rs`, `crates/mindmount-server/tests/openapi.rs`
- Modify: `README.md` ("Slow clients" item on the cap, API retry notes), `docs/specs/2026-10-23-mindmount-server-design.md` (error table, 503 row), the open-bugs spec (one line in B-10's Status, see Global Constraints)

**Interfaces:**
- Consumes: wave 3's `limit_buffered_bodies` and `AppState::buffered_bodies`.
- Produces: `mindmount_proto::wire::NOT_STARTED_HEADER: &str = "x-mindmount-not-started"`; `AppError::not_started(self) -> Self`; `openapi::error_responses::UnavailableNotStarted`; `Retry::NotStarted`; `Deadline::Queued`; `ClientConfig::queued_timeout: Duration`.

- [ ] **Step 1: Write the failing server tests.** In `tests/it/batch.rs`, next to wave 3's `buffered_body_requests_wait_for_a_slot_then_are_unavailable` (`:1550`; reuse its setup: `config.limits.batch.buffered_body_concurrency = 1`, a short `config.limits.batch.buffered_body_wait`, one request holding the slot with an unfinished body):

```rust
/// The cap answers before the handler runs, and says so: a client may send it again.
#[tokio::test]
async fn the_buffered_body_cap_says_the_request_did_not_start() {
    // the refused request: 503 unavailable with x-mindmount-not-started: true
    // the waiting request that gets the slot once the holder lets go: its 200 has no such header
}
```

  In `tests/openapi.rs`, `the_buffered_body_cap_documents_its_not_started_header`: the 503 responses of `post /v1/edit` and `post /v1/write-batch` list the `x-mindmount-not-started` header.
- [ ] **Step 2: Run them.** `cargo test --locked -p mindmount-server --test it batch::the_buffered_body_cap_says`, then `cargo test --locked -p mindmount-server --test openapi the_buffered_body_cap_documents`. Expected: FAIL (no header; not documented).
- [ ] **Step 3: Implement the server half.** As "Decisions for the controller", plus `UnavailableNotStarted` on the two handlers. Doc comment on `not_started`: set only where the handler has not started, because the client sends such a write again.
- [ ] **Step 4: Write the failing client tests** in `tests/it/client.rs`. Their stubs send response headers, so they are axum `Router`s served with the existing `serve(Router)` helper (the `stub` helper's responder returns only `(StatusCode, String)`):

```rust
/// A 503 that says the request did not start is sent again, even for an edit (sent once
/// otherwise); a plain 503 is not.
#[tokio::test]
async fn a_not_started_edit_is_sent_again() {
    // stub: the first two answers are 503 with x-mindmount-not-started: true and an
    // `unavailable` body; the third is 200 with an EntryMeta → edit succeeds; 3 requests
    // a second stub: 503 without the header → edit fails with status 503; 1 request
}

/// An edit may wait on the server for a buffered-body slot and an upload slot.
#[tokio::test]
async fn edit_may_wait_longer_than_a_metadata_call() {
    // server answers after 300 ms; config request_timeout 100 ms, queued_timeout 1 s,
    // ..fast_config(1) (stat is Retry::Yes: with more attempts its Timeout would be retried)
    // edit succeeds; stat against the same server fails with Timeout
}
```

  Use `fast_config(3)` (1 ms delays) and send no `Retry-After` in the first stub, so the test stays fast. Add `a_not_started_retry_waits_for_retry_after`: an edit whose first answer is a not-started 503 with `Retry-After: 1` and second 200 takes at least 900 ms. Add `a_plain_retry_ignores_retry_after` (it guards the mount's retry timing): a read whose first answer is 503 with `Retry-After: 1` and second 200, under `fast_config(2)`, takes less than 500 ms.
- [ ] **Step 5: Run them.** `cargo test --locked -p mindmount-server --test it client::a_not_started`, then `client::edit_may_wait`, then `client::a_not_started_retry_waits`. Expected: FAIL (one request; a timeout; no pause). `client::a_plain_retry_ignores_retry_after` passes before and after.
- [ ] **Step 6: Implement the client half.** `Answer` gains `fn headers(&self) -> &HeaderMap`. `attempts`: retries are allowed for `Retry::Yes` and `Retry::NotStarted` when the request is replayable; for `NotStarted`, an outcome is retried only when it is `Ok` with status 503 and the header present, and its pause is `max(backoff, retry_after.min(MAX_RETRY_AFTER))`, where `retry_after` parses the answer's `Retry-After` as whole seconds (an HTTP date or garbage is ignored). `Retry::Yes` keeps today's backoff and ignores `Retry-After`. `Deadline::Queued` → `total_timeout` `Some(self.config.queued_timeout)`, no header deadline. `edit` and `write_batch` use `Call { retry: Retry::NotStarted, deadline: Deadline::Queued }` through a constructor `Call::queued(Retry)`; update their doc comments ("sent again only when the server says it did not start").
- [ ] **Step 7: Run** the tests, then `client::` (including `metadata_and_stall_calls_time_out_on_a_silent_server` with its new `queued_timeout`), `batch::` and the `openapi` binary. Expected: PASS.
- [ ] **Step 8: Docs and spec.** README ("Slow clients" cap item, `:285-288`): the cap's 503 carries `x-mindmount-not-started: true`, and the client sends such a request again after at least its `Retry-After` (up to 5 s); `edit` and `write-batch` wait up to 60 s for an answer. Other retries keep their backoff (the README "Mount" retries bullet and the mount spec's "Retries" row stay as they are). Server design spec, 503 row: "the buffered-body cap's 503 also carries `x-mindmount-not-started: true`". Open-bugs spec: the B-10 Status line gains `Client retry of this 503: wave 5 (this commit).`
- [ ] **Step 9: Checks.** fmt, clippy (also `--features mindmount-cli/mount`: a mount test file changed), `cargo test --locked -p mindmount-client`, `cargo test --locked -p mindmount-server`, `cargo test --locked -p mindmount-proto`, `cargo test --locked -p mindmount-cli` (the CLI's `edit` goes through the changed call), `cargo test --locked -p mindmount-mount`.
- [ ] **Step 10: Commit.** Message: `fix(client): send again a write the server says it did not start`.

---

### Task 8: full checks, the mount e2e, and the spec summary

**Files:**
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (intro line, Summary table, the `(this commit)` markers)

- [ ] **Step 1: Host checks**, one at a time: `cargo fmt --all --check`; `cargo clippy --locked --all-targets -- -D warnings`; `cargo clippy --locked --all-targets --features mindmount-cli/mount -- -D warnings`; `cargo test --locked --workspace` (background; wait for the notice).
- [ ] **Step 2: Linux checks.** `docker/dev/linux-check.sh` (background).
- [ ] **Step 3: Mount e2e.** `docker/mount-e2e/run.sh --bench` (background, about 15 min or more on this host). Expected: "e2e: all green". The mount's retry timing is unchanged by this wave (only not-started retries honour `Retry-After`); the sidecar death/restart checks confirm it. Bench rows over their time targets are informational on this 2-core host; report them.
- [ ] **Step 4: Spec summary.** Replace each `(this commit)` with its commit's short hash (`git log --oneline fix/open-bugs-wave-4..HEAD`). Intro line: add "wave 5 fixed B-01, B-02, B-18, B-19, B-21 and B-22". Summary table: move those six from Open to Fixed in their rows (B-01, B-02 medium; B-18, B-19, B-21, B-22 low) and recompute the totals.
- [ ] **Step 5: Commit.** Stage the spec only. Message: `docs(specs): open bugs summary after wave 5`.
- [ ] **Step 6: Report.** `git log --oneline fix/open-bugs-wave-4..HEAD` (the plan commit plus 8 task commits), the e2e summary, the bench rows, and any decision taken on the way. Do not push or open the PR; the controller does.
