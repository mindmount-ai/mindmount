# Open bugs, wave 3 (server request hardening, HTTP, JWT) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fix the nine wave 3 items of the open-bugs spec: JSON errors for extractor rejections (B-09), a body idle timeout and a bounded upload-slot wait (B-08), a cap on buffered-body requests (B-10), unknown fields in request bodies (B-03), conditional headers (B-31), the Bearer scheme and `WWW-Authenticate` (B-32), the ES256 curve check (B-35), one token verification per request (B-36) and `/metrics` on its own listener (B-33).

**This wave changes the API.** Every change is listed under "API changes" below; the PR says so. The project is not live, so behaviour changes are allowed. Every API change updates the OpenAPI document (where it can express it) and the README in the same commit.

**Architecture:**
- One task per bug, in the spec's fix-group order: B-09 first (it maps every extractor rejection to `AppError`, which B-08's and B-10's errors and B-03's 400 rely on), then B-08, B-10, B-03; then B-31, B-32; then B-35, B-36 (both `auth/jwt.rs`); then B-33 (it changes `serve`, the testkit and the metrics tests). The last task runs every check, the mount e2e once, and updates the spec summary.
- All code is in `mindmount-server` and `mindmount-proto`, plus the testkit for B-33. No mount, client or CLI code changes: the client already sends only `If-None-Match: *` on writes and one exact tag on reads, known fields only, and `Bearer` with a capital B.

**Tech Stack:** Rust 2024, axum 0.8.9, tower-http 0.7.1 (new `timeout` feature: the package is locked, but the feature's `tokio` dependency edge is not, so Task 2 updates `Cargo.lock`), tokio semaphores, jsonwebtoken 11, serde, utoipa, testcontainers through `mindmount-testkit`.

**Spec:** `docs/specs/2026-11-08-mindmount-open-bugs.md` (sections "Owner decisions", "Waves", "Rules for every fix", "Fix groups", and the evidence sections of B-03, B-08, B-09, B-10, B-31, B-32, B-33, B-35, B-36)

## API changes

| Bug | Change on the wire |
|---|---|
| B-09 | A malformed or unparsable JSON body or query string answers `400 invalid_request` (was 422/415/400 plain text). A body over a route's limit answers `413 too_large` (was a plain-text 413). Every such error is the JSON `ApiError` with `request_id`. |
| B-08 | A request body that sends nothing for `limits.body_idle_timeout_secs` (default 60) fails with `400 invalid_request` ("upload interrupted: ..."). A large upload that waits more than `limits.upload_slot_wait_secs` (default 30) for an upload slot answers `503 unavailable` with `Retry-After`. Two new config keys. |
| B-10 | At most `limits.buffered_body_concurrency` (default 8) `write-batch` and `edit` requests run at once per server. The next one waits up to `limits.buffered_body_wait_secs` (default 10) for a slot, then answers `503 unavailable` with `Retry-After`. Two new config keys. |
| B-03 | The 14 request bodies reject unknown fields: `400 invalid_request` naming the field. Responses stay lenient. The OpenAPI schemas of those bodies get `additionalProperties: false`. |
| B-31 | `If-None-Match` on a read accepts a list, `*` and weak tags (`W/"…"`), and answers 304 when any of them names the current version. On a write, `If-None-Match` other than `*`, or together with `If-Match`, answers `400 invalid_request`. |
| B-32 | The `Authorization` scheme is case-insensitive (`bearer x` works). Every 401 carries `WWW-Authenticate: Bearer`. |
| B-35 | An EC public key on a curve other than P-256 fails at startup (PEM file) or is skipped (JWKS). Nothing changes on the wire for a valid P-256 key. |
| B-36 | None on the wire: a rejected token is verified fewer times. |
| B-33 | `/metrics` leaves the API port. It is served on `metrics_listen_addr` (default `0.0.0.0:9464`); `GET /metrics` on the API port answers 404. New config key and env var `MINDMOUNT_METRICS_LISTEN_ADDR`. |

## Global Constraints

- **Owner decision B-33:** `/metrics` moves to its own listener, `metrics_listen_addr`, and leaves the API port.
- **Every fix starts with a test that fails before it and passes after it** (spec, "Rules for every fix"). A compile error ("function not defined", a missing config field) never counts as the red step: when a test needs a new name, first add the name with today's behaviour (a field the code ignores, a function with the old logic), see the test fail on an assertion, then change the behaviour.
- **An API change updates the OpenAPI document and the README in the same commit** (spec, "Rules for every fix"). Everything else keeps the wire, config keys and CLI output unchanged.
- **No status codes or error codes beyond the existing ones.** New failures use `invalid_request` (400), `too_large` (413) or `unavailable` (503 with `Retry-After`).
- **Config keys:** every new key gets a named default, is validated positive like its neighbours (`positive_limits`), and is added to both config tests in `crates/mindmount-server/src/config.rs` (`every_limits_env_key_sets_its_field`'s `KEYS` with its own assert, and `limits_that_must_be_positive_are_validated`'s `POSITIVE`).
- **Every task leaves the workspace green:**
  - `cargo fmt --all --check`;
  - `cargo clippy --locked --all-targets -- -D warnings` (workspace lints, including the cast lints, are on);
  - the task's own test filters while working;
  - before the commit, `cargo test --locked -p mindmount-server` (the server lib, `it`, `openapi`, `query_plans` and `bench` binaries; about 10 min here). Task 9 (B-33) changes the testkit, so it runs `cargo test --locked --workspace` (about 20 min).
- **Valid cargo commands only.** `cargo test` takes one test-name filter. To run two filters, run two commands. Example: `cargo test --locked -p mindmount-server --lib auth::jwt` and, separately, `cargo test --locked -p mindmount-server --test it errors::`.
- **One heavy command at a time.** The host is Linux aarch64 with 2 cores and 3 GB RAM. Never overlap `cargo test`, `cargo clippy`, `docker/dev/linux-check.sh`, a Docker build or the mount e2e. Run long commands in the background (`run_in_background`) and wait for the completion notice (or `kill -0 <pid>`); never `until ! pgrep -f ...`.
- **The host is Linux.** `cargo clippy --locked --all-targets --features mindmount-cli/mount -- -D warnings` lints the Linux-only mount code natively. No wave 3 task touches it; Task 10 runs it once.
- **Known flake:** a test can fail with "test environment did not start" (testkit container start under load). Rerun that test alone; if it passes, note it in the report and go on.
- **Never mount on the host.** Mount code runs only in `linux-check.sh`, `docker/mount-e2e/run.sh` and the playground.
- **Docker hygiene:** throwaway compose projects (`-p <name>`), each ended with `down -v`. Never a global `docker system prune` or `volume prune`.
- **No new dependencies.** The only manifest change is the `timeout` feature on the server's existing `tower-http` (B-08). `Cargo.lock` gains no package; Task 2 updates it once (tower-http's dependency list gains `tokio`) and commits it, so every later `--locked` command works.
- **Spec tables:** each fix task marks its bug in the table row of `docs/specs/2026-11-08-mindmount-open-bugs.md` in the same commit: the "Bug" cell starts with `**Fixed** (wave 3). ` and the evidence section gets a `**Status:**` line right under its heading:

  ```markdown
  **Status:** fixed in wave 3 (this commit): <one sentence>; <test names>.
  ```

  Task 10 replaces each `(this commit)` with the short hash.
- **House style:** match the surrounding code; comments only for a non-obvious why; named constants; doc comments state the rule and its reason (see `crates/mindmount-mount/src/core/write/`).
- **Commits:**
  - message `<type>(<scope>): <what changed>` in plain words, ending with the `Co-Authored-By` line your harness provides;
  - stage files by explicit path, never `git add -A` (the tree has untracked `.agents/`, `TASK.md`, `skills-lock.json` that are not ours);
  - commit on branch `fix/open-bugs-wave-3`, which starts from the head of `fix/open-bugs-wave-2` once all of wave 2 is committed (its Task 9 also edits `Dockerfile`). The PR is stacked on wave 2. If wave 2 is squash-merged into `main` first, the controller rebases with `git rebase --onto main fix/open-bugs-wave-2 fix/open-bugs-wave-3`;
  - never push, merge or open a PR; the controller does that.
- **Line numbers** below are those of `fix/open-bugs-wave-2` at `10dd7ac`. A later task that edits a file an earlier task changed finds the code by its text.

## Review Focus

Inputs the spec implies but no single fix covers. Each has its test in the owning task.

1. **A slow but live upload** (a pipe that pauses for less than the idle timeout, many times) must never be cut: the idle timeout resets on every frame. Task 2 checks a stream that pauses below the timeout twice and still succeeds.
2. **A token whose kid is new** (key rotation) must still be accepted after B-36 removes the second verification of known kids. Task 8 keeps `concurrent_requests_with_a_new_kid_share_one_fetch` and `an_unknown_kid_refetches_the_jwks_at_most_once_per_interval` green and adds the known-kid count.
3. **A snapshot ETag on a read** (`If-None-Match` with a snapshot's tag) must keep answering 304 after `client_holds` parses lists. Task 5 keeps `history::snapshot_reads_honour_if_none_match_and_ranges` green and its new test includes an exact single tag.
4. **The edit route under the body cap** (B-10) shares the semaphore with `write-batch`; an edit body over the route's limit must still answer 413 `too_large`, not 503, while the cap is free. Task 1's test has that case; Task 3 Step 4 runs it again behind the new middleware.
5. **A scraper still pointed at `/metrics` on the API port** gets a plain 404 that carries the request id, so the move is visible in its logs: Task 9's test asserts both.

---

## Task order

| Task | Item | Area | Red test |
|---|---|---|---|
| 1 | B-09 | `api/extract.rs` `ApiJson`/`ApiQuery`, all handlers, OpenAPI 400s | `it::errors::rejected_bodies_and_queries_are_json_errors`, `openapi::every_operation_with_a_body_or_query_documents_400` |
| 2 | B-08 | body idle timeout, upload-slot wait, two config keys | `it::ingest::a_full_upload_queue_answers_unavailable_after_the_slot_wait`, `it::files_write::a_stalled_upload_body_is_cut_after_the_idle_timeout` |
| 3 | B-10 | buffered-body cap with a bounded wait on `write-batch` and `edit`, two config keys | `it::batch::buffered_body_requests_wait_for_a_slot_then_are_unavailable` |
| 4 | B-03 | `deny_unknown_fields` on 14 request bodies | `api::tests::request_bodies_reject_unknown_fields`, `it::errors::unknown_fields_in_request_bodies_are_rejected` (every route), `openapi::request_body_schemas_forbid_unknown_fields` |
| 5 | B-31 | `If-None-Match` lists, weak tags, `*`; write preconditions; OpenAPI header docs | `it::files_read::if_none_match_lists_weak_tags_and_any_answer_304`, `it::files_write::a_write_with_an_if_none_match_tag_or_both_conditions_is_refused`, `openapi::conditional_file_operations_document_if_none_match_and_400` |
| 6 | B-32 | Bearer scheme, `WWW-Authenticate` | `auth::jwt::tests::the_bearer_scheme_is_case_insensitive`, `error::tests::unauthenticated_answers_carry_www_authenticate` |
| 7 | B-35 | P-256 only for ES256 (PEM and JWK) | `auth::jwt::tests::an_ec_pem_on_another_curve_is_refused`, `auth::jwt::tests::a_jwk_on_another_curve_is_skipped` |
| 8 | B-36 | verify a known-kid token once; keep the failed authentication for the extractor | `auth::jwt::tests::a_rejected_token_with_a_known_kid_is_verified_once`, `it::scopes::a_rejected_token_is_verified_once_per_request` |
| 9 | B-33 | metrics listener, testkit, metrics tests, README, server spec | `it::health::metrics_are_served_on_their_own_listener_only` |
| 10 | all | full checks, mount e2e, `app::serve` check in the playground, spec summary | none |

## Decisions for the controller

- **B-09 without `axum-macros`.** `#[derive(FromRequest)]` needs axum's `macros` feature, which adds the `axum-macros` package. `ApiJson<T>` and `ApiQuery<T>` implement `FromRequest`/`FromRequestParts` by hand (a few lines each), delegating to `Json<T>`/`Query<T>`. The mapping: a rejection whose `status()` is `413` becomes `AppError::too_large`, every other one `AppError::invalid_request`, both with `rejection.body_text()` as the message (it names the field serde complained about, which B-03 relies on). `put_settings` drops its own `Result<Json<_>, JsonRejection>` special case and uses `ApiJson`. Side effect, accepted: today that wrapper never fails, so `check_whole_tenant` answers 403 before the body is judged; with `ApiJson` a path-limited admin who sends a malformed body gets 400 before 403. Nothing tests the old order.
- **B-08 values.** `body_idle_timeout_secs` 60 (the spec's "about 60 s"; `some_slow_cmd | mindmount put` can pause). `upload_slot_wait_secs` 30: a client that waited half a minute for a slot is better told to retry than held. The idle timeout is `tower_http::timeout::RequestBodyTimeoutLayer` on the whole router: it resets on every frame (`TimeoutBody::poll_frame`), so a long upload that keeps sending is never cut, and time the server spends not polling (waiting for a slot, writing to S3) does not count. Its error reaches ingest through `interrupted` (400) and `Json` routes through B-09 (400).
- **B-10 as middleware with a bounded wait, not `tower::limit`.** `tower` is not a direct dependency and `ConcurrencyLimitLayer` queues without bound (the B-08 problem again). A `from_fn_with_state` middleware waits at most `buffered_body_wait` (key `limits.buffered_body_wait_secs`, default 10 s, a named constant) for `acquire_owned` on `AppState::buffered_bodies` (an `Arc<Semaphore>` of `buffered_body_concurrency`, default 8), before the body is read, and holds the permit until the response. A short burst of edits waits its turn; a wait that runs out answers `503 unavailable` with `Retry-After`. `api::routes` takes `&AppState` instead of `&Limits` to build it. The middleware wraps the `write-batch` and `edit` method routers only.
- **B-03 scope:** the 14 types the spec lists (`PutAnchorRequest`, `CreateLinkRequest`, `SetAclRequest`, `SetMetadataRequest`, `EditRequest`, `MoveRequest`, `DeleteFolderRequest`, `WriteBatchItem`, `WriteBatchRequest`, `ReadBatchRequest`, `LookupRequest`, `GlobRequest`, `GrepRequest`, `RestoreRequest`). None uses `flatten` or `untagged` (checked: the only `untagged` in `api.rs` is the response `ReadBatchLine`). `AclEntry` is left lenient: `AclResponse` returns it too, and a newer server's extra field must not break an older client. Query-string types stay lenient (the spec fixes request bodies only).
- **B-31 rule.** Writes (`PUT`, `DELETE`, append; all go through `headers::precondition`): `If-None-Match` other than `*` is `400 invalid_request` ("If-None-Match on a write must be *"); both headers together are `400 invalid_request` ("If-Match and If-None-Match together"). Reads (`client_holds`): split the header on `,`, trim each entry, `*` matches any current version, `W/` is stripped before comparing (RFC 9110 uses the weak comparison for `If-None-Match`).
- **B-32:** `WWW-Authenticate: Bearer` on every `Unauthenticated` answer, in open mode too (the header is harmless there and one rule is simpler). No `error="invalid_token"` parameter: it would need a flag on `AppError` (YAGNI). The OpenAPI document has no 401 response today; adding a security scheme is out of scope.
- **B-35 without a new crate.** A PEM is checked for P-256 by decoding its base64 body (the `base64` crate the server already uses) and looking for the DER encoding of the prime256v1 OID, `06 08 2A 86 48 CE 3D 03 01 07`, which every P-256 SubjectPublicKeyInfo carries. Another EC curve bails at startup: `unsupported EC public key: only P-256 (ES256) is accepted`. A JWK is ES256 only with `EllipticCurve` parameters on `EllipticCurve::P256`; an EC JWK on another curve, with or without `alg: ES256`, is skipped like any unsupported key. The EdDSA and RS256 arms of `jwks_keys` stay as they are (out of B-35's scope).
- **B-36 test seam.** The known-kid rule cannot be observed from outside: one or two verifications give the same answer. `jwt.rs` gets a `#[cfg(test)]` thread-local counter of `verify` calls (zero cost in the build; `#[tokio::test]` runs on one thread). The middleware/extractor half is observed through the existing `token rejected` debug line in an integration test.
- **B-36 rule.** `verify_with_refresh` notes, before the first verification, which JWKS issuers do not know the token's kid. After a failed verification it asks only those issuers to obtain the kid and verifies again only if one of them now has it. A kid that was already known never triggers a second verification. The `conceal_obstructions` middleware keeps a failed authentication in the request extensions (`AuthFailure(AppError)`), and the `Identity` extractor answers with it instead of authenticating again.
- **B-33 values and shape.** `metrics_listen_addr` default `0.0.0.0:9464` (the usual Prometheus exporter port; `9090` is the example S3 endpoint and `7071` is the playground's documented host mapping for the API). `app::router` no longer has `/metrics`; a new `app::metrics_router()` serves it with the `request_id` layer. `app::serve` binds both listeners before serving (a taken port fails startup), spawns `serve_metrics_on(metrics_listener)` and aborts it after the API server's graceful shutdown. `serve_on(listener, state)` keeps its signature. The testkit's `TestServer` gets a `metrics_base_url` and starts the metrics server on its own `127.0.0.1:0` listener. `/health` stays on the API port. The spec also says "update the playground compose": nothing there scrapes metrics and the playground publishes no server port, so the compose file is unchanged; `docker/playground/README.md` gets one line saying metrics are on `mindmount:9464` inside the compose network. `app::serve` itself (both binds, the spawned metrics server) has no in-process test; Task 10 checks it once in the playground.
- **Server design spec.** The tasks that change behaviour it describes update it in the same commit: the error table (`docs/specs/2026-10-23-mindmount-server-design.md:762-770`; Tasks 1, 2, 3, 4), the version-tag rules (`:389-391`; Task 5), the token rules (`:157-160`; Tasks 6 and 7) and `/metrics` (`:102`, `:399`; Task 9).
- **Per-task test scope.** Tasks 1-8 change only server and proto code, so each runs the server crate's tests, not the whole workspace; Task 9 (testkit) and Task 10 run everything.

## Flagged as dangerous

Nothing in wave 3 is skipped. Each change is covered by a test that fails before it, and the e2e run in Task 10 exercises the mount against the changed server. The risks, all accepted because the project is not live:
- **B-08** cuts a body that sends nothing for 60 s. A pipe into `mindmount put` that stalls longer now fails with 400; the key is configurable. Covered by Task 2's tests (cut after the timeout, kept while it keeps sending).
- **B-33** breaks any scraper that reads `/metrics` on the API port. No compose file, test stack or the e2e scrapes it (checked with `git grep -n metrics docker`).
- **B-10** caps `write-batch` and `edit` per server instance, shared by all tenants, and `edit` is included as the spec asks. Agents call `edit` often, so a burst of more than 8 at once now waits up to 10 s, and past that gets 503. The client sends both with `Retry::No` (`client/src/endpoints/files.rs:239-240`, `batch.rs:50-51`), so that 503 reaches the user as a failure. An `edit` also holds its permit while it waits up to 30 s for an upload slot (`store/edit.rs:100-107`), so under upload pressure edits can hold every permit and starve `write-batch`. Accepted (not live, and both limits are configurable). Follow-up for wave 5 (client): retrying a 503 that carries `Retry-After` from this cap is safe, because the request never ran.
- **B-03/B-31/B-09** turn silently ignored input into 400s. The client, CLI and mount send none of it (checked: client `endpoints/files.rs` sends `If-None-Match: *` only on writes, one exact tag on reads; all bodies are proto types).

---

### Task 1: B-09, extractor rejections become JSON `ApiError`s

**Files:**
- Modify: `crates/mindmount-server/src/api/extract.rs` (new `ApiJson<T>`, `ApiQuery<T>`)
- Modify: every handler with `Json(..)`/`Query(..)` arguments: `api/batch.rs:27,47,61`, `api/tree_ops.rs:49,78,94,111`, `api/search.rs:26,41,55`, `api/admin.rs:54,74,89,107,130,148,165,182`, `api/history.rs:30,54,72`, `api/browse.rs:26,42`, `api/files.rs:533,558,697`
- Modify: the `#[utoipa::path]` `responses(..)` of every handler that takes `ApiJson` or `ApiQuery` and lacks `BadRequest`
- Test: `crates/mindmount-server/tests/it/errors.rs`, `crates/mindmount-server/tests/openapi.rs`
- Modify: `README.md` ("API" section), `docs/specs/2026-10-23-mindmount-server-design.md` (error table), the open-bugs spec (B-09 row line 72, section line 419)

**Interfaces:**
- Produces: `pub struct ApiJson<T>(pub T);` implementing `FromRequest<S>` with `Rejection = AppError`; `pub struct ApiQuery<T>(pub T);` implementing `FromRequestParts<S>` with `Rejection = AppError`. Tasks 2, 3 and 4 rely on a stalled `Json` body, an oversize body and an unknown field all reaching the caller as `ApiError` through these.

- [ ] **Step 1: Write the failing integration test** in `tests/it/errors.rs`:

```rust
/// axum's own rejections answer in plain text with their own statuses; every one must be
/// the API's JSON error with the request id, 400 or 413 as the OpenAPI document says.
#[tokio::test]
async fn rejected_bodies_and_queries_are_json_errors() {
    let app = TestApp::spawn_with(|config| {
        config.limits.batch.write_batch_max_bytes = 1_000;
        // The edit route's body limit is twice this plus 64 KiB of JSON room (`api::edit_body_limit`).
        config.limits.upload.edit_blob_max_bytes = 1_000;
    })
    .await;
    let over_the_edit_limit = "x".repeat(70_000);
    let cases = [
        // a body missing a required field (axum: 422)
        (app.root().request(Method::POST, "/v1/move").json(&serde_json::json!({"from": "/a"})), 400, ErrorCode::InvalidRequest),
        // no content type (axum: 415)
        (app.root().request(Method::POST, "/v1/move").body(r#"{"from":"/a","to":"/b"}"#), 400, ErrorCode::InvalidRequest),
        // a query value of the wrong type (axum: plain-text 400)
        (app.root().request(Method::GET, "/v1/list?path=/&limit=abc"), 400, ErrorCode::InvalidRequest),
        // a body over the route's limit (axum: plain-text 413)
        (app.root().request(Method::POST, "/v1/write-batch").json(&serde_json::json!({"items": [{"path": "/a", "content": "x".repeat(2_000)}]})), 413, ErrorCode::TooLarge),
        // an edit body over the edit route's limit (axum: plain-text 413)
        (app.root().request(Method::POST, "/v1/edit").json(&serde_json::json!({"path": "/a.md", "old": over_the_edit_limit, "new": ""})), 413, ErrorCode::TooLarge),
    ];
    for (request, status, code) in cases {
        let response = request.send().await.unwrap();
        let error = common::assert_refused(response, status, code).await;
        assert!(!error.request_id.is_empty(), "{error:?}");
    }
}
```

(Format with `cargo fmt`; check `assert_refused`'s signature in `tests/common/mod.rs:565` and adapt the call if it differs.)

- [ ] **Step 2: Run it.** `cargo test --locked -p mindmount-server --test it errors::rejected_bodies_and_queries_are_json_errors`. Expected: FAIL on the first case (status 422, or a body that is not JSON).

- [ ] **Step 3: Write the failing OpenAPI test** in `tests/openapi.rs`:

```rust
/// Every operation that parses a JSON body or a query string can answer 400 for a
/// malformed one, so the document must say so.
#[tokio::test]
async fn every_operation_with_a_body_or_query_documents_400() {
    let app = common::TestApp::spawn().await;
    let document = openapi_document(&app).await;
    let mut missing = Vec::new();
    const METHODS: [&str; 6] = ["get", "head", "put", "post", "delete", "patch"];
    for (path, operations) in document["paths"].as_object().unwrap() {
        for (method, operation) in operations.as_object().unwrap() {
            if !METHODS.contains(&method.as_str()) {
                continue;
            }
            let json_body = operation["requestBody"]["content"].get("application/json").is_some();
            let query = operation["parameters"].as_array().is_some_and(|parameters| {
                parameters.iter().any(|parameter| parameter["in"] == "query")
            });
            if (json_body || query) && operation["responses"].get("400").is_none() {
                missing.push(format!("{method} {path}"));
            }
        }
    }
    assert!(missing.is_empty(), "no 400 documented: {missing:?}");
}
```

Run `cargo test --locked -p mindmount-server --test openapi every_operation_with_a_body_or_query_documents_400`. Expected: FAIL listing at least `get /v1/stat`.

- [ ] **Step 4: Implement** `ApiJson<T>` and `ApiQuery<T>` in `api/extract.rs` (see "Decisions for the controller": hand-written impls, `413` → `too_large`, else `invalid_request`, message `rejection.body_text()`; a doc comment stating the rule and why: clients read `code` and `request_id` from every error). Replace every `Json(x): Json<T>` argument with `ApiJson(x): ApiJson<T>` and every `Query(x): Query<T>` with `ApiQuery(x): ApiQuery<T>`; response `Json(..)` values stay. Replace `put_settings`'s `Result<Json<TenantSettings>, JsonRejection>` with `ApiJson<TenantSettings>` and drop the `JsonRejection` import. Add `BadRequest` to the `responses(..)` of each handler the OpenAPI test names.

- [ ] **Step 5: Run both tests.** Same two commands. Expected: PASS.

- [ ] **Step 6: Docs.** README "API" section, after the "Conditional and retried requests" list, add:

  ```markdown
  Errors: every error an operation returns is a JSON `ApiError` (`code`, `message`,
  `request_id`, ...), including a malformed body or query string (`400 invalid_request`) and
  a body over a route's limit (`413 too_large`).
  ```

  Server design spec, error table (`docs/specs/2026-10-23-mindmount-server-design.md:762-770`): the 400 row's "When" adds `a malformed JSON body or query string`; the 413 row adds `including a request body over its route's limit`.

  Spec: row line 72 starts `**Fixed** (wave 3). `; section B-09 gets `**Status:** fixed in wave 3 (this commit): `ApiJson`/`ApiQuery` map every extractor rejection to `invalid_request` or `too_large`; every operation with a body or query documents 400; `it::errors::rejected_bodies_and_queries_are_json_errors`, `openapi::every_operation_with_a_body_or_query_documents_400`.`

- [ ] **Step 7: Checks.** fmt, clippy, then `cargo test --locked -p mindmount-server` (background; wait for the notice). Expected: all pass.

- [ ] **Step 8: Commit.** Stage the changed `src/api/*.rs`, `tests/it/errors.rs`, `tests/openapi.rs`, `README.md`, both specs. Message: `fix(server): answer extractor rejections with the JSON error body`.

---

### Task 2: B-08, a body idle timeout and a bounded wait for an upload slot

**Files:**
- Modify: `crates/mindmount-server/Cargo.toml` (`tower-http` features `["trace", "timeout"]`), `Cargo.lock` (tower-http's dependency list gains `tokio`)
- Modify: `crates/mindmount-server/src/config.rs` (`UploadLimits`: `body_idle_timeout`, `upload_slot_wait`; defaults; `positive_limits`; both config tests)
- Modify: `crates/mindmount-server/src/ingest.rs` (`IngestLimits::slot_wait`, the `acquire` at `:134`)
- Modify: `crates/mindmount-server/src/app.rs` (`router`: `RequestBodyTimeoutLayer`)
- Modify: `crates/mindmount-server/src/openapi.rs` (`error_responses::Unavailable`, status 503), `api/files.rs` (`put_file`, `append_file` responses)
- Test: `crates/mindmount-server/tests/it/ingest.rs` (the `limits` helper gets the new field), `crates/mindmount-server/tests/it/files_write.rs`
- Modify: `README.md`, `docs/specs/2026-10-23-mindmount-server-design.md` (error table, 503 row), the open-bugs spec (B-08 row line 71, section line 386)

**Interfaces:**
- Consumes: Task 1's `ApiJson` (a stalled JSON body ends as `400 invalid_request`).
- Produces: `UploadLimits { body_idle_timeout: Duration /* key body_idle_timeout_secs, default 60 s */, upload_slot_wait: Duration /* key upload_slot_wait_secs, default 30 s */, .. }`; `IngestLimits { slot_wait: Duration, .. }`; `openapi::error_responses::Unavailable` (Task 3 uses it).

- [ ] **Step 1: Add the config fields with no effect.** `UploadLimits` gets `#[serde(rename = "body_idle_timeout_secs", deserialize_with = "duration_from_secs")] pub body_idle_timeout: Duration` and `#[serde(rename = "upload_slot_wait_secs", deserialize_with = "duration_from_secs")] pub upload_slot_wait: Duration`, defaults `Duration::from_secs(60)` and `Duration::from_secs(30)` as named constants, both in `positive_limits` (as secs, like `presign_ttl_secs`), and both config tests extended. `IngestLimits` gets `pub slot_wait: Duration` set in `IngestLimits::new`; the test helper `limits(..)` in `tests/it/ingest.rs` sets it to `SLOT_WAIT` (a new const, 50 ms). Nothing reads either value yet.

- [ ] **Step 2: Write the failing ingest test** in `tests/it/ingest.rs`:

```rust
/// Every slot is held: the upload waits at most the slot wait, then is told to retry.
#[tokio::test]
async fn a_full_upload_queue_answers_unavailable_after_the_slot_wait() {
    let store = RecordingStore::new();
    let no_slots = Semaphore::new(0);
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        ingest(chunks(&[b'x'; 2_000], 500), &store, TenantId::new_v4(), &limits(100, 1 << 20), None, &no_slots),
    )
    .await
    .expect("the slot wait is bounded");
    let error = outcome.unwrap_err();
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert!(error.retry_after_secs.is_some());
}
```

Run `cargo test --locked -p mindmount-server --test it ingest::a_full_upload_queue`. Expected: FAIL with "the slot wait is bounded" (the acquire waits forever).

- [ ] **Step 3: Write the failing HTTP test** in `tests/it/files_write.rs`:

```rust
const IDLE_TIMEOUT: Duration = Duration::from_secs(1);

/// A body that stops sending is cut after the idle timeout; one that pauses for less, more
/// than once, is stored.
#[tokio::test]
async fn a_stalled_upload_body_is_cut_after_the_idle_timeout() {
    let app = TestApp::spawn_with(|config| config.limits.upload.body_idle_timeout = IDLE_TIMEOUT).await;
    let first = futures::stream::once(async { Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"start")) });
    let stalled = first.chain(futures::stream::pending());
    let request = app.root().request(Method::PUT, &Actor::file_url("/stalled.md")).body(reqwest::Body::wrap_stream(stalled));
    let response = tokio::time::timeout(Duration::from_secs(10), request.send())
        .await
        .expect("the server ends a stalled upload");
    let error = common::assert_refused(response.unwrap(), 400, ErrorCode::InvalidRequest).await;
    assert!(error.message.contains("upload interrupted"), "{error:?}");

    let pause = IDLE_TIMEOUT / 2;
    let slow = futures::stream::iter(["a", "b", "c"]).then(move |part| async move {
        tokio::time::sleep(pause).await;
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(part.as_bytes()))
    });
    let response = app.root().request(Method::PUT, &Actor::file_url("/slow.md")).body(reqwest::Body::wrap_stream(slow)).send().await.unwrap();
    assert_eq!(response.status(), 201);
}
```

Imports `files_write.rs` needs beyond today's: `futures::StreamExt`, `std::time::Duration` (and `common::etag_of` for Task 5). If reqwest reports the early 400 as a send error (the server closes the connection while the client still has a body to send) instead of returning the response, keep the bound (`expect("the server ends a stalled upload")`), assert `send()` failed or answered 400, and say so in the report.

Run `cargo test --locked -p mindmount-server --test it files_write::a_stalled_upload`. Expected: FAIL with "the server ends a stalled upload".

- [ ] **Step 4: Implement.**
  - `tower-http` features `["trace", "timeout"]`. Then update the lock file once, without `--locked`: `cargo metadata --format-version 1 > /dev/null`. Check `git diff Cargo.lock`: it only adds `"tokio"` to tower-http 0.7.1's dependency list and adds no `[[package]]`. Every later `--locked` command needs this. (Steps 2 and 3 ran before this edit, so their `--locked` commands work.)
  - `app::router`: `.layer(RequestBodyTimeoutLayer::new(state.config.limits.upload.body_idle_timeout))` on the merged router, inside `TraceLayer` and `request_id`, with a comment: the timeout resets on every frame, so it is an idle timeout, not a deadline.
  - `ingest`: `tokio::time::timeout(limits.slot_wait, upload_slots.acquire())`; elapsed → `AppError::unavailable("all upload slots are busy")`; a closed semaphore keeps its current error.

- [ ] **Step 5: Run both tests.** `cargo test --locked -p mindmount-server --test it ingest::a_full_upload_queue` and, separately, `cargo test --locked -p mindmount-server --test it files_write::a_stalled_upload`. Expected: PASS.

- [ ] **Step 6: OpenAPI.** Add to `openapi::error_responses`: `#[derive(IntoResponses)] #[response(status = 503)] pub struct Unavailable(pub ApiError);` with a one-line doc. Add `Unavailable` to `put_file`'s and `append_file`'s `responses(..)`.

- [ ] **Step 7: Docs.** README "Production setup": a new item after "Background jobs":

  ```markdown
  5. **Slow clients.** A request body that sends nothing for `limits.body_idle_timeout_secs`
     (60) fails with 400; a long upload that keeps sending is never cut. A large upload waits
     at most `limits.upload_slot_wait_secs` (30) for one of `limits.large_upload_concurrency`
     slots, then gets 503 with `Retry-After`.
  ```

  and renumber "Observability" to 6. Server design spec, error table: the 400 row adds `a request body idle past limits.body_idle_timeout_secs`; the 503 row adds `no upload slot within limits.upload_slot_wait_secs`. Spec: row line 71 `**Fixed** (wave 3). `; section B-08 Status: `fixed in wave 3 (this commit): `RequestBodyTimeoutLayer` (idle, reset per frame; `limits.body_idle_timeout_secs`, 60) and a bounded slot wait (`limits.upload_slot_wait_secs`, 30, then 503); `it::ingest::a_full_upload_queue_answers_unavailable_after_the_slot_wait`, `it::files_write::a_stalled_upload_body_is_cut_after_the_idle_timeout`.`

- [ ] **Step 8: Checks.** fmt, clippy, `cargo test --locked -p mindmount-server --lib config` (the two config tests), then `cargo test --locked -p mindmount-server` (background).

- [ ] **Step 9: Commit.** Stage `Cargo.lock`, `crates/mindmount-server/Cargo.toml`, the changed `src/` and `tests/it/` files, `README.md` and both specs. Message: `fix(server): cut idle request bodies and bound the wait for an upload slot`.

---

### Task 3: B-10, a cap on requests that buffer their whole body

**Files:**
- Modify: `crates/mindmount-server/src/config.rs` (`BatchLimits::buffered_body_concurrency`, default 8, and `BatchLimits::buffered_body_wait`, key `buffered_body_wait_secs`, default 10 s; both positive, both config tests)
- Modify: `crates/mindmount-server/src/app.rs` (`AppState::buffered_bodies`, `build_state`, `router` calls `api::routes(&state)`)
- Create: `crates/mindmount-server/src/api/buffered.rs` (`limit_buffered_bodies` middleware)
- Modify: `crates/mindmount-server/src/api/mod.rs` (`pub fn routes(state: &AppState) -> Router<AppState>`; the middleware on `EDIT` and `WRITE_BATCH`)
- Modify: `api/batch.rs` (`write_batch_handler`), `api/tree_ops.rs` (`edit_handler`): `Unavailable` in `responses(..)`
- Test: `crates/mindmount-server/tests/it/batch.rs`
- Modify: `README.md`, `docs/specs/2026-10-23-mindmount-server-design.md` (error table, 503 row), the open-bugs spec (B-10 row line 73, section line 453)

**Interfaces:**
- Consumes: Task 2's `openapi::error_responses::Unavailable`.
- Produces: `AppState { buffered_bodies: Arc<Semaphore>, .. }`; `pub async fn limit_buffered_bodies(State(state): State<AppState>, request: Request, next: Next) -> Response`; `api::routes(state: &AppState)`. The route source must keep one `.route(routes::NAME, ...)` per registration: `tests/common/mod.rs:route_blocks` parses it.

- [ ] **Step 1: Add the config fields with no effect**: `buffered_body_concurrency: usize` (named default constant 8) and `#[serde(rename = "buffered_body_wait_secs", deserialize_with = "duration_from_secs")] buffered_body_wait: Duration` (named default constant 10 s), both in `positive_limits`, both config tests extended.

- [ ] **Step 2: Write the failing test** in `tests/it/batch.rs`:

```rust
/// The wait for a buffered-body slot in this test: long enough for the "waits, then runs"
/// half, short enough that each refused attempt costs little.
const BUFFERED_BODY_WAIT: Duration = Duration::from_secs(2);
/// How long the waiting request waits before the slot frees, well inside the wait.
const HOLD_BEFORE_RELEASE: Duration = Duration::from_millis(300);

/// With the cap at one, a write-batch whose body is still arriving holds the only slot.
/// Another buffered-body request waits for it: it runs when the slot frees within the wait,
/// and is told to retry when the wait runs out.
#[tokio::test]
async fn buffered_body_requests_wait_for_a_slot_then_are_unavailable() {
    let app = TestApp::spawn_with(|config| {
        config.limits.batch.buffered_body_concurrency = 1;
        config.limits.batch.buffered_body_wait = BUFFERED_BODY_WAIT;
    })
    .await;
    let (sender, body) = futures::channel::mpsc::unbounded::<Result<bytes::Bytes, std::io::Error>>();
    sender.unbounded_send(Ok(bytes::Bytes::from_static(br#"{"items":["#))).unwrap();
    let holding = tokio::spawn(
        app.root().request(Method::POST, "/v1/write-batch").header("content-type", "application/json").body(reqwest::Body::wrap_stream(body)).send(),
    );
    let small_batch = serde_json::json!({"items": [{"path": "/small.md", "content": "x"}]});

    // The wait runs out: 503 with Retry-After (this also proves the holder has the slot).
    let refused = common::wait_until("a second write-batch is refused", async || {
        let response = app.root().request(Method::POST, "/v1/write-batch").json(&small_batch).send().await.unwrap();
        (response.status() == 503).then_some(response)
    })
    .await;
    assert!(refused.headers().contains_key("retry-after"));
    common::assert_refused(refused, 503, ErrorCode::Unavailable).await;

    // The slot frees within the wait: the waiting request runs.
    let waiting = tokio::spawn(app.root().request(Method::POST, "/v1/write-batch").json(&small_batch).send());
    tokio::time::sleep(HOLD_BEFORE_RELEASE).await;
    drop(sender);
    let _ = holding.await;
    let response = waiting.await.unwrap().unwrap();
    assert_eq!(response.status(), 200);
}
```

(`batch.rs` may need `std::time::Duration` imported.) Run `cargo test --locked -p mindmount-server --test it batch::buffered_body_requests_wait`. Expected: FAIL: `wait_until` times out after 20 s naming "a second write-batch is refused" (there is no cap yet).

- [ ] **Step 3: Implement** per "Decisions for the controller" (B-10): `AppState::buffered_bodies` built in `build_state` from `buffered_body_concurrency`; `api/buffered.rs` with `limit_buffered_bodies` (`tokio::time::timeout(limits.batch.buffered_body_wait, Arc::clone(&state.buffered_bodies).acquire_owned())`; elapsed → `AppError::unavailable("too many requests are buffering a body; retry")`; a closed semaphore → `AppError::unavailable("server shutting down")` as in ingest; the permit lives until `next.run(request).await` returns); doc comment: a buffered body costs about twice its size in memory until the handler ends, so only a few run at once, and a request waits a short, bounded time for its turn rather than in an unbounded queue. In `api::routes`, layer `middleware::from_fn_with_state(state.clone(), buffered::limit_buffered_bodies)` on the `edit` and `write_batch` method routers, next to their `DefaultBodyLimit` (the order between the two does not matter: `DefaultBodyLimit` only sets an extension, and the body is read later by the handler's `ApiJson`, after the middleware holds its permit). Add `Unavailable` to both handlers' `responses(..)`.

- [ ] **Step 4: Run the test.** Same command. Expected: PASS. Then `cargo test --locked -p mindmount-server --test it errors::rejected_bodies_and_queries_are_json_errors` (an edit body over the route limit still answers 413 behind the middleware) and `cargo test --locked -p mindmount-server --test it edit::`.

- [ ] **Step 5: Docs.** README "Slow clients" item from Task 2, add: `` `write-batch` and `edit` read their whole body before they run; at most `limits.buffered_body_concurrency` (8) of them run at once per server, and the next waits up to `limits.buffered_body_wait_secs` (10) for its turn, then gets 503 with `Retry-After`. `` Server design spec, error table: the 503 row adds `no buffered-body slot within limits.buffered_body_wait_secs`. Spec: row line 73, section B-10 Status: `fixed in wave 3 (this commit): a semaphore middleware on `write-batch` and `edit` (`limits.buffered_body_concurrency`, 8) with a bounded wait (`limits.buffered_body_wait_secs`, 10 s, then 503); `it::batch::buffered_body_requests_wait_for_a_slot_then_are_unavailable`.`

- [ ] **Step 6: Checks.** fmt, clippy, `cargo test --locked -p mindmount-server` (background).

- [ ] **Step 7: Commit.** Stage the changed `src/` files, `src/api/buffered.rs`, `tests/it/batch.rs`, `README.md` and both specs. Message: `fix(server): cap the requests that buffer their whole body`.

---

### Task 4: B-03, request bodies reject unknown fields

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (`#[serde(deny_unknown_fields)]` on the 14 types listed in "Decisions for the controller")
- Test: `crates/mindmount-proto/src/api.rs` (`mod tests`), `crates/mindmount-server/tests/it/errors.rs`, `crates/mindmount-server/tests/openapi.rs`
- Modify: `README.md`, `docs/specs/2026-10-23-mindmount-server-design.md` (error table), the open-bugs spec (B-03 row line 66, section line 212)

**Interfaces:**
- Consumes: Task 1 (`ApiJson` answers `400 invalid_request` with serde's message, which names the field).

- [ ] **Step 1: Write the failing proto test** in `api.rs`'s `mod tests`:

```rust
/// The parse error of `body` (a minimal valid body of `T`) plus a misspelled field.
fn misspelled_field_error<T: serde::de::DeserializeOwned>(mut body: serde_json::Value) -> String {
    body["ifVersion"] = json!(3);
    match serde_json::from_value::<T>(body) {
        Ok(_) => "parsed".to_owned(),
        Err(error) => error.to_string(),
    }
}

/// A misspelled optional field (here the concurrency guard) must not be dropped silently.
#[test]
fn request_bodies_reject_unknown_fields() {
    let errors = [
        ("PutAnchorRequest", misspelled_field_error::<PutAnchorRequest>(json!({"path": "/a"}))),
        ("CreateLinkRequest", misspelled_field_error::<CreateLinkRequest>(json!({"path": "/a", "target": "/b"}))),
        ("SetAclRequest", misspelled_field_error::<SetAclRequest>(json!({"path": "/a", "entries": []}))),
        ("SetMetadataRequest", misspelled_field_error::<SetMetadataRequest>(json!({"path": "/a", "metadata": {}}))),
        ("EditRequest", misspelled_field_error::<EditRequest>(json!({"path": "/a", "old": "x", "new": "y"}))),
        ("MoveRequest", misspelled_field_error::<MoveRequest>(json!({"from": "/a", "to": "/b"}))),
        ("DeleteFolderRequest", misspelled_field_error::<DeleteFolderRequest>(json!({"path": "/a"}))),
        ("WriteBatchItem", misspelled_field_error::<WriteBatchItem>(json!({"path": "/a", "content": "x"}))),
        ("WriteBatchRequest", misspelled_field_error::<WriteBatchRequest>(json!({"items": []}))),
        ("ReadBatchRequest", misspelled_field_error::<ReadBatchRequest>(json!({}))),
        ("LookupRequest", misspelled_field_error::<LookupRequest>(json!({}))),
        ("GlobRequest", misspelled_field_error::<GlobRequest>(json!({"path": "/a", "pattern": "*"}))),
        ("GrepRequest", misspelled_field_error::<GrepRequest>(json!({"path": "/a", "pattern": "x"}))),
        ("RestoreRequest", misspelled_field_error::<RestoreRequest>(json!({"change_id": 1}))),
    ];
    for (name, error) in errors {
        assert!(error.contains("unknown field `ifVersion`"), "{name}: {error}");
    }
}
```

Each body is minimal but valid, so the only possible error is the unknown field. Run `cargo test --locked -p mindmount-proto request_bodies_reject_unknown_fields`. Expected: FAIL on the first type (it parses).

- [ ] **Step 2: Write the failing server test** in `tests/it/errors.rs`:

```rust
/// Every route that takes one of the strict request bodies refuses a misspelled field with
/// 400 naming it, before it runs. The bodies are the minimal valid ones of
/// `scopes.rs:102-147`, plus the misspelling.
#[tokio::test]
async fn unknown_fields_in_request_bodies_are_rejected() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "x").await;
    let misspelled = |mut body: serde_json::Value| {
        body["if_verison"] = serde_json::json!(1);
        body
    };
    let item = misspelled(serde_json::json!({"path": "/a.md", "content": "x"}));
    let cases = [
        (Method::POST, "/v1/edit", misspelled(serde_json::json!({"path": "/a.md", "old": "x", "new": "y"}))),
        (Method::PATCH, "/v1/metadata", misspelled(serde_json::json!({"path": "/a.md", "metadata": {}}))),
        (Method::POST, "/v1/move", misspelled(serde_json::json!({"from": "/a.md", "to": "/b.md"}))),
        (Method::POST, "/v1/delete-folder", misspelled(serde_json::json!({"path": "/a"}))),
        (Method::POST, "/v1/restore", misspelled(serde_json::json!({"change_id": 1}))),
        (Method::POST, "/v1/write-batch", misspelled(serde_json::json!({"items": [{"path": "/a.md", "content": "x"}]}))),
        (Method::POST, "/v1/write-batch", serde_json::json!({"items": [item]})),
        (Method::POST, "/v1/read-batch", misspelled(serde_json::json!({"paths": ["/a.md"]}))),
        (Method::POST, "/v1/lookup", misspelled(serde_json::json!({"node_ids": []}))),
        (Method::POST, "/v1/glob", misspelled(serde_json::json!({"path": "/", "pattern": "*"}))),
        (Method::POST, "/v1/grep", misspelled(serde_json::json!({"path": "/", "pattern": "x"}))),
        (Method::PUT, "/v1/acl", misspelled(serde_json::json!({"path": "/a", "entries": []}))),
        (Method::PUT, "/v1/anchors", misspelled(serde_json::json!({"path": "/a"}))),
        (Method::POST, "/v1/links", misspelled(serde_json::json!({"path": "/l", "target": "/a.md"}))),
    ];
    for (method, route, body) in cases {
        let response = app.root().request(method.clone(), route).json(&body).send().await.unwrap();
        let error = common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;
        assert!(error.message.contains("if_verison"), "{method} {route}: {error:?}");
    }
    assert_eq!(app.root().get_file("/a.md").await.text().await.unwrap(), "x", "no write ran");
}
```

The second `write-batch` case puts the misspelling inside `items[0]` (`WriteBatchItem`). Run `cargo test --locked -p mindmount-server --test it errors::unknown_fields_in_request_bodies_are_rejected`. Expected: FAIL on the first case (200: the edit ran unconditionally).

- [ ] **Step 3: Write the failing OpenAPI test** in `tests/openapi.rs`: `request_body_schemas_forbid_unknown_fields` asserts `document["components"]["schemas"]["EditRequest"]["additionalProperties"] == false` and the same for `WriteBatchItem` and `MoveRequest`. Run `cargo test --locked -p mindmount-server --test openapi request_body_schemas_forbid_unknown_fields`. Expected: FAIL (utoipa-gen 6.0.1 emits `additionalProperties: false` for `#[serde(deny_unknown_fields)]`, so it passes after Step 4).

- [ ] **Step 4: Implement.** `#[serde(deny_unknown_fields)]` on the 14 types; doc comment on the first one stating the rule once: request bodies are strict so that a misspelled optional field (a concurrency guard) is refused, responses stay lenient so that an older client reads a newer server.

- [ ] **Step 5: Run the three tests** (the three commands of Steps 1-3). Expected: PASS.

- [ ] **Step 6: Docs.** README "Errors" paragraph from Task 1, add: `A request body with a field the API does not know is refused with 400 naming it, so that a misspelled option (such as `if_version`) never runs unconditionally.` Server design spec, error table: the 400 row adds `an unknown field in a request body`. Spec: row line 66, section B-03 Status: `fixed in wave 3 (this commit): `deny_unknown_fields` on the 14 request bodies (`AclEntry` and responses stay lenient); `api::tests::request_bodies_reject_unknown_fields`, `it::errors::unknown_fields_in_request_bodies_are_rejected`, `openapi::request_body_schemas_forbid_unknown_fields`.`

- [ ] **Step 7: Checks.** fmt, clippy, `cargo test --locked -p mindmount-proto`, then `cargo test --locked -p mindmount-server` (background).

- [ ] **Step 8: Commit.** Stage `crates/mindmount-proto/src/api.rs`, the two test files, `README.md` and both specs. Message: `fix(proto): reject unknown fields in request bodies`.

---

### Task 5: B-31, conditional headers

**Files:**
- Modify: `crates/mindmount-server/src/api/headers.rs` (`client_holds` `:88-94`, `precondition` `:96-106`)
- Modify: `crates/mindmount-server/src/api/files.rs` (`#[utoipa::path]` of `get_file` `:525`, `head_file` `:550`, `put_file` `:182`, `delete_file_handler` `:576`)
- Test: `crates/mindmount-server/tests/it/files_read.rs`, `crates/mindmount-server/tests/it/files_write.rs`, `crates/mindmount-server/tests/openapi.rs`
- Modify: `README.md` ("Conditional and retried requests"), `docs/specs/2026-10-23-mindmount-server-design.md` (`:389-391`), the open-bugs spec (B-31 row line 94, section line 934)

- [ ] **Step 1: Write the failing read test** in `tests/it/files_read.rs`:

```rust
#[tokio::test]
async fn if_none_match_lists_weak_tags_and_any_answer_304() {
    let app = TestApp::spawn().await;
    let etag = etag_of(&app.root().put_text("/a.md", "x").await);
    for header in [
        etag.as_str().to_owned(),
        format!("W/{}", etag.as_str()),
        format!(r#""other", {}"#, etag.as_str()),
        "*".to_owned(),
    ] {
        let response = app.root().request(Method::GET, &Actor::file_url("/a.md"))
            .header("if-none-match", &header).send().await.unwrap();
        assert_eq!(response.status(), 304, "If-None-Match: {header}");
    }
    let other = app.root().request(Method::GET, &Actor::file_url("/a.md"))
        .header("if-none-match", r#""other""#).send().await.unwrap();
    assert_eq!(other.status(), 200);
}
```

Run `cargo test --locked -p mindmount-server --test it files_read::if_none_match_lists`. Expected: FAIL on `W/…` (200).

- [ ] **Step 2: Write the failing write test** in `tests/it/files_write.rs`:

```rust
#[tokio::test]
async fn a_write_with_an_if_none_match_tag_or_both_conditions_is_refused() {
    let app = TestApp::spawn().await;
    let etag = etag_of(&app.root().put_text("/a.md", "x").await);
    let tagged = app.root().request(Method::PUT, &Actor::file_url("/a.md"))
        .header("if-none-match", etag.as_str()).body("y").send().await.unwrap();
    common::assert_refused(tagged, 400, ErrorCode::InvalidRequest).await;
    let both = app.root().request(Method::PUT, &Actor::file_url("/a.md"))
        .header("if-none-match", "*").header("if-match", etag.as_str()).body("y").send().await.unwrap();
    common::assert_refused(both, 400, ErrorCode::InvalidRequest).await;
    assert_eq!(app.root().get_file("/a.md").await.text().await.unwrap(), "x");
}
```

Run `cargo test --locked -p mindmount-server --test it files_write::a_write_with_an_if_none_match`. Expected: FAIL (the tagged PUT answers 200).

- [ ] **Step 3: Write the failing OpenAPI test** in `tests/openapi.rs`:

```rust
/// The document says which conditional headers each file operation takes, and that a
/// write can refuse a malformed condition.
#[tokio::test]
async fn conditional_file_operations_document_if_none_match_and_400() {
    let app = common::TestApp::spawn().await;
    let document = openapi_document(&app).await;
    let file = &document["paths"]["/v1/files/{path}"];
    for method in ["get", "head", "put", "delete"] {
        let documents_header = file[method]["parameters"].as_array().unwrap().iter()
            .any(|parameter| parameter["in"] == "header" && parameter["name"] == "if-none-match");
        assert!(documents_header, "{method} documents If-None-Match");
    }
    for method in ["put", "delete"] {
        assert!(file[method]["responses"].get("400").is_some(), "{method} documents 400");
    }
}
```

Run `cargo test --locked -p mindmount-server --test openapi conditional_file_operations`. Expected: FAIL (`get documents If-None-Match`).

- [ ] **Step 4: Implement** the B-31 rule from "Decisions for the controller". `client_holds` parses the list (a small private helper next to `IfMatch::parse`, named for what it returns, for example `fn none_match_tags(headers) -> Vec<&str>`); `precondition` checks `If-None-Match` first: absent → `If-Match` as today; `*` without `If-Match` → `CreateOnly`; `*` with `If-Match` → 400; anything else → 400. In `files.rs`, add an `("if-none-match" = Option<String>, Header, description = ...)` param to `get_file` and `head_file` ("one tag, a list, weak tags or `*`; 304 when any names the current version") and to `put_file` and `delete_file_handler` ("only `*`: create only; never with `If-Match`"), and `BadRequest` to the `responses(..)` of `put_file` and `delete_file_handler`.

- [ ] **Step 5: Run the three tests** (the commands of Steps 1-3), then `cargo test --locked -p mindmount-server --test it history::snapshot_reads_honour_if_none_match_and_ranges` and `cargo test --locked -p mindmount-server --test it append::`. Expected: PASS.

- [ ] **Step 6: Docs.** README "Conditional and retried requests", after the `If-Match` line:

  ```markdown
  - `If-None-Match` on `GET`/`HEAD`: one tag, a list, weak tags (`W/"…"`) or `*`; `304` when
    any names the current version. On `PUT`, `DELETE` and appends only `If-None-Match: *`
    (create only) is accepted, and never together with `If-Match`: `400` otherwise.
  ```

  Server design spec `:389-391` ("Version tags"): writes accept `If-Match` or `If-None-Match: *` (create only), never both, and any other `If-None-Match` is 400; reads accept `If-None-Match` with one tag, a list, weak tags or `*`, and return `304` when any names the current version. Spec: row line 94, section B-31 Status: `fixed in wave 3 (this commit): reads parse `If-None-Match` lists, `W/` and `*`; writes accept only `*` and not with `If-Match`; the OpenAPI document lists `If-None-Match` and the write 400; `it::files_read::if_none_match_lists_weak_tags_and_any_answer_304`, `it::files_write::a_write_with_an_if_none_match_tag_or_both_conditions_is_refused`, `openapi::conditional_file_operations_document_if_none_match_and_400`.`

- [ ] **Step 7: Checks.** fmt, clippy, `cargo test --locked -p mindmount-server` (background).

- [ ] **Step 8: Commit.** Stage `src/api/headers.rs`, `src/api/files.rs`, the three test files, `README.md` and both specs. Message: `fix(server): follow RFC 9110 for If-None-Match on reads and writes`.

---

### Task 6: B-32, a case-insensitive Bearer scheme and `WWW-Authenticate`

**Files:**
- Modify: `crates/mindmount-server/src/auth/jwt.rs` (`bearer_token`, `:430-436`)
- Modify: `crates/mindmount-server/src/error.rs` (`IntoResponse for AppError`, `:252-277`)
- Test: `jwt.rs` `mod tests`, `error.rs` `mod tests` (`:377`)
- Modify: `README.md` ("Authentication"), `docs/specs/2026-10-23-mindmount-server-design.md` (`:157-160`), the open-bugs spec (B-32 row line 95, section line 965)

- [ ] **Step 1: Write the failing tests.**

```rust
// jwt.rs mod tests
#[tokio::test]
async fn the_bearer_scheme_is_case_insensitive() {
    let keys = generate_keypair();
    let token = mint_token(&keys.private_pem, &request(now() + 300)).unwrap();
    let auth = authenticator(&keys.public_pem, AUDIENCE);
    for scheme in ["bearer", "BEARER", "Bearer"] {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, HeaderValue::from_str(&format!("{scheme} {token}")).unwrap());
        assert!(auth.authenticate(&headers).await.is_ok(), "{scheme}");
    }
    for refused in [format!("Basic {token}"), "Bearer".to_owned(), "Bearer ".to_owned()] {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, HeaderValue::from_str(&refused).unwrap());
        assert!(auth.authenticate(&headers).await.is_err(), "{refused}");
    }
}

// error.rs mod tests
#[test]
fn unauthenticated_answers_carry_www_authenticate() {
    let response = AppError::unauthenticated("missing bearer token").into_response();
    assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
    let response = AppError::invalid_request("x").into_response();
    assert!(!response.headers().contains_key(header::WWW_AUTHENTICATE));
}
```

(`generate_keypair`, `mint_token`, `request`, `now` and `authenticator` are the module's existing test fixtures; `error.rs` already has a `mod tests` at `:377`.) Run `cargo test --locked -p mindmount-server --lib the_bearer_scheme_is_case_insensitive` and, separately, `... --lib unauthenticated_answers_carry_www_authenticate`. Expected: both FAIL (`bearer` refused; header missing).

- [ ] **Step 2: Implement.** `bearer_token`: split the header value on the first space; the scheme must equal `Bearer` ignoring ASCII case; the rest, with leading spaces trimmed, must be non-empty; else `unauthenticated("missing bearer token")`. `IntoResponse`: when `self.code == ErrorCode::Unauthenticated`, insert `WWW-Authenticate: Bearer` (a named constant), next to the `Retry-After` insertion.

- [ ] **Step 3: Run both tests** (the two commands of Step 1). Expected: PASS.

- [ ] **Step 4: Docs.** README "Authentication", after the allowed-algorithms sentence: `The `Authorization` scheme is matched case-insensitively (`Bearer`, `bearer`), and a 401 carries `WWW-Authenticate: Bearer`.` Server design spec, validation rules (`:157-160`): add `The `Authorization` scheme is matched ignoring case; a 401 carries `WWW-Authenticate: Bearer`.` Spec: row line 95, section B-32 Status: `fixed in wave 3 (this commit): the scheme is compared ignoring case; every `unauthenticated` answer carries `WWW-Authenticate: Bearer`; `auth::jwt::tests::the_bearer_scheme_is_case_insensitive`, `error::tests::unauthenticated_answers_carry_www_authenticate`.`

- [ ] **Step 5: Checks.** fmt, clippy, `cargo test --locked -p mindmount-server` (background).

- [ ] **Step 6: Commit.** Stage `src/auth/jwt.rs`, `src/error.rs`, `README.md` and both specs. Message: `fix(server): accept any case of the Bearer scheme and send WWW-Authenticate on 401`.

---

### Task 7: B-35, ES256 keys must be P-256

**Files:**
- Modify: `crates/mindmount-server/src/auth/jwt.rs` (`pem_key` `:197-221`, `jwks_keys` `:223-246`)
- Test: `jwt.rs` `mod tests`
- Modify: `README.md` ("Authentication"), `docs/specs/2026-10-23-mindmount-server-design.md` (`:157-160`), the open-bugs spec (B-35 row line 98, section line 1031)

- [ ] **Step 1: Write the failing tests** with these fixtures (generated with `openssl ecparam -name <curve> -genkey -noout | openssl ec -pubout`; public keys, not secrets):

```rust
const P256_PUBLIC_PEM: &str = "-----BEGIN PUBLIC KEY-----
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEK0xOVLAw7bUs4Cy3fyK5bNcQxoJ2
QPLLAkzK0Zpr7sHVzNIJwv5zRpaKjp802/tqpgLq1KRbY/d5aahN4breTA==
-----END PUBLIC KEY-----
";
const P384_PUBLIC_PEM: &str = "-----BEGIN PUBLIC KEY-----
MHYwEAYHKoZIzj0CAQYFK4EEACIDYgAElYbk18bIZARYeUlSOnOyTWGqtXJVOASv
odixQKJMkYci0+TRt1s4CHH0g8Z6h/+34dNYzDKc5Z9YerqJEZBtbMSrWNCg3r51
8sWoAkN4yjZOEcamMKdtuIHo0Cs+6eyB
-----END PUBLIC KEY-----
";
/// The P-384 key above as JWK coordinates.
const P384_X: &str = "lYbk18bIZARYeUlSOnOyTWGqtXJVOASvodixQKJMkYci0-TRt1s4CHH0g8Z6h_-3";
const P384_Y: &str = "4dNYzDKc5Z9YerqJEZBtbMSrWNCg3r518sWoAkN4yjZOEcamMKdtuIHo0Cs-6eyB";

#[test]
fn an_ec_pem_on_another_curve_is_refused() {
    assert_eq!(pem_key(P256_PUBLIC_PEM).unwrap().algorithm, Algorithm::ES256);
    let error = pem_key(P384_PUBLIC_PEM).err().expect("a P-384 key is refused");
    assert!(format!("{error:#}").contains("P-256"), "{error:#}");
}

#[test]
fn a_jwk_on_another_curve_is_skipped() {
    for alg in [None, Some("ES256")] {
        let mut jwk = serde_json::json!({"kty": "EC", "crv": "P-384", "kid": "p384", "x": P384_X, "y": P384_Y});
        if let Some(alg) = alg {
            jwk["alg"] = alg.into();
        }
        let set: JwkSet = serde_json::from_value(serde_json::json!({"keys": [jwk]})).unwrap();
        assert!(jwks_keys(&set).is_empty(), "alg {alg:?}");
    }
}
```

Run `cargo test --locked -p mindmount-server --lib an_ec_pem_on_another_curve_is_refused` and, separately, `cargo test --locked -p mindmount-server --lib a_jwk_on_another_curve_is_skipped`. Expected: both FAIL (the P-384 key loads as ES256). If `DecodingKey::from_ec_pem` refuses the P-384 PEM outright on this jsonwebtoken version, the PEM half is already safe: keep the test (it then passes), and say so in the report and the Status line.

- [ ] **Step 2: Implement** per "Decisions for the controller" (B-35): a private `fn is_p256_spki(pem: &str) -> bool` (base64 body → DER → contains the prime256v1 OID bytes, a named constant) checked after `from_ec_pem` succeeds; another curve bails with `unsupported EC public key: only P-256 (ES256) is accepted`. In `jwks_keys`, an EC JWK (`AlgorithmParameters::EllipticCurve(params)`) is ES256 only when `params.curve == EllipticCurve::P256`, with or without `alg: ES256`; on another curve it is skipped. Leave the EdDSA and RS256 arms as they are.

- [ ] **Step 3: Run both tests and `cargo test --locked -p mindmount-server --lib auth::jwt`.** Expected: PASS.

- [ ] **Step 4: Docs.** README "Authentication": `ES256 keys must be on P-256: another curve fails at startup (a key file) or is skipped (a JWKS).` Server design spec, validation rules (`:157-160`): after "Allowed algorithms", add `ES256 keys must be on P-256.` Spec: row line 98: the Bug cell starts `**Fixed** (wave 3). ` and its `**Half fixed:** the key-file read error now names the issuer and the file (0e55cae)` becomes `The key-file half was fixed in 0e55cae: the read error names the issuer and the file.`; section B-35 Status: `fixed in wave 3 (this commit): a PEM must carry the P-256 OID and a JWK must be EC P-256 to be ES256; `auth::jwt::tests::an_ec_pem_on_another_curve_is_refused`, `auth::jwt::tests::a_jwk_on_another_curve_is_skipped`.`

- [ ] **Step 5: Checks.** fmt, clippy, `cargo test --locked -p mindmount-server` (background).

- [ ] **Step 6: Commit.** Stage `src/auth/jwt.rs`, `README.md` and both specs. Message: `fix(server): accept only P-256 keys for ES256`.

---

### Task 8: B-36, a rejected token is verified once

**Files:**
- Modify: `crates/mindmount-server/src/auth/jwt.rs` (`verify`, `verify_with_refresh` `:321-341`; `#[cfg(test)]` counter)
- Modify: `crates/mindmount-server/src/app.rs` (`AuthFailure`, `conceal_obstructions` `:130-156`, `Identity::from_request_parts` `:52-67`, their doc comments)
- Test: `jwt.rs` `mod tests`, `crates/mindmount-server/tests/it/scopes.rs`
- Modify: the spec (B-36 row line 99, section line 1056)

**Interfaces:**
- Produces: `#[derive(Clone)] struct AuthFailure(AppError)` (private to `app.rs`), a request extension.

- [ ] **Step 1: Add the counter with no other change.** In `jwt.rs`:

```rust
#[cfg(test)]
thread_local! {
    /// `verify` calls on this thread; `#[tokio::test]` runs a test on one thread.
    static VERIFICATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
```

and as the first statement of `verify`: `#[cfg(test)] VERIFICATIONS.with(|count| count.set(count.get() + 1));`.

- [ ] **Step 2: Write the failing unit test** in `jwt.rs`:

```rust
/// A token whose key is already known failed on its claims (here the audience), not for a
/// missing key: verifying it again cannot change the answer.
#[tokio::test]
async fn a_rejected_token_with_a_known_kid_is_verified_once() {
    let key = KidKey::new("a");
    let server = JwksServer::start(key_set(&[&key])).await;
    let mut config = jwks_config(&server.url);
    config.issuers[0].audience = "someone-else".into();
    let authenticator = JwtAuthenticator::from_config(&config).await.unwrap();
    let before = VERIFICATIONS.with(std::cell::Cell::get);
    assert!(authenticator.authenticate(&bearer(&key.token())).await.is_err());
    assert_eq!(VERIFICATIONS.with(std::cell::Cell::get) - before, 1);
    assert_eq!(server.fetches(), 1, "only the startup fetch");
}
```

Run `cargo test --locked -p mindmount-server --lib a_rejected_token_with_a_known_kid`. Expected: FAIL (`left: 2`).

- [ ] **Step 3: Write the failing integration test** in `tests/it/scopes.rs`:

```rust
/// The concealment middleware authenticates every request; the route's extractor must use
/// that outcome, a failure included, instead of verifying the token again.
#[tokio::test]
async fn a_rejected_token_is_verified_once_per_request() {
    let (_guard, logs) = common::logs::capture();
    let (app, issuer) = common::TestApp::spawn_jwt().await;
    let expired = issuer.expired_token(&app.tenant, "alice", common::ADMIN_SCOPES);
    let response = app.bearer(&expired, Method::GET, "/v1/tenant/settings").send().await.unwrap();
    common::assert_refused(response, 401, ErrorCode::Unauthenticated).await;
    assert_eq!(logs.text().matches("token rejected").count(), 1, "{}", logs.text());
}
```

`scopes.rs` needs `mindmount_proto::error::ErrorCode` imported; for `common::logs`, follow `it/jobs.rs:411`. Run `cargo test --locked -p mindmount-server --test it scopes::a_rejected_token_is_verified_once`. Expected: FAIL (`left: 2`).

- [ ] **Step 4: Implement** the B-36 rule from "Decisions for the controller". In `verify_with_refresh`, decode the header once up front for the kid (an undecodable header goes straight to `verify`'s rejection), collect the JWKS issuers that do not know the kid before verifying, and after a failure call `obtain_kid` only on those. Update its doc comment. In `app.rs`, `conceal_obstructions` inserts `AuthFailure(error.clone())` on a failed authentication; `Identity::from_request_parts` returns `Err(failure.0.clone())` when it finds one. Rewrite the doc comment of `conceal_obstructions` (`app.rs:130-132`, "A failed authentication is not kept: the extractor repeats it") and the plain comment in `Identity::from_request_parts` (`app.rs:59-60`, "a token is verified once") so that both state the new rule.

- [ ] **Step 5: Run both new tests and the existing JWKS tests** (`cargo test --locked -p mindmount-server --lib auth::jwt`; `cargo test --locked -p mindmount-server --test it scopes::`; `cargo test --locked -p mindmount-server --test it health::`). Expected: PASS, including `concurrent_requests_with_a_new_kid_share_one_fetch` and `public_routes_ignore_a_bad_bearer_token_in_jwt_mode`.

- [ ] **Step 6: Spec.** Row line 99, section B-36 Status: `fixed in wave 3 (this commit): a kid known before the first verification never triggers a second one, and the middleware's failed authentication is reused by the extractor; `auth::jwt::tests::a_rejected_token_with_a_known_kid_is_verified_once`, `it::scopes::a_rejected_token_is_verified_once_per_request`.` No README or OpenAPI change (nothing on the wire changes).

- [ ] **Step 7: Checks.** fmt, clippy, `cargo test --locked -p mindmount-server` (background).

- [ ] **Step 8: Commit.** Stage `src/auth/jwt.rs`, `src/app.rs`, `tests/it/scopes.rs` and the open-bugs spec. Message: `perf(server): verify a rejected token once per request`.

---

### Task 9: B-33, `/metrics` on its own listener

**Files:**
- Modify: `crates/mindmount-server/src/config.rs` (`Config::metrics_listen_addr`, default `0.0.0.0:9464`, `Debug` impl, a load test)
- Modify: `crates/mindmount-server/src/app.rs` (`router` without `/metrics`; new `metrics_router()`, `serve_metrics_on(listener)`; `serve` binds both)
- Modify: `crates/mindmount-testkit/src/lib.rs` (`TestServer::metrics_base_url`, `TestServer::metrics_url(path)`; `test_config` sets `metrics_listen_addr` to `127.0.0.1:0`)
- Modify: `crates/mindmount-server/tests/it/health.rs:44-53`, `crates/mindmount-server/tests/openapi.rs:193-290` (metrics requests go to `metrics_url`)
- Modify: `crates/mindmount-server/tests/it/concealment.rs:351-355` (the hand-built `TestServer { base_url, tenant, state }` literal in `with_counting_authenticator` gets `metrics_base_url: base_url.clone()`; that server never serves metrics, which its one test does not need)
- Test: `crates/mindmount-server/tests/it/health.rs`
- Modify: `README.md` (`:198`, the config table, "Observability"), `mindmount.example.toml`, `Dockerfile` (`EXPOSE 9464` next to `EXPOSE 7070`), `docker/playground/README.md` (one line), `docs/specs/2026-10-23-mindmount-server-design.md` (`:102`, `:399`), the open-bugs spec (B-33 row line 96, section line 985)

**Interfaces:**
- Produces: `pub fn metrics_router() -> Router`; `pub async fn serve_metrics_on(listener: TcpListener) -> anyhow::Result<()>`; `Config { metrics_listen_addr: SocketAddr, .. }`; `TestServer { metrics_base_url: String, .. }` and `pub fn metrics_url(&self, path: &str) -> String`.

- [ ] **Step 1: Add the config field and the testkit URL with no effect.** `metrics_listen_addr` (named default fn) and its `Debug` field; nothing reads it yet. `Config` is built by a struct literal in the testkit's `test_config()` (`testkit/src/lib.rs:208`), which sets `metrics_listen_addr: "127.0.0.1:0"` (the testkit serves on listeners it binds itself, so the value is never bound). The testkit's `TestServer` gets `metrics_base_url`, set to the API's `base_url` for now (today's behaviour: metrics are on the API port), and `metrics_url(path) -> String`, which returns `format!("{}{path}", self.metrics_base_url)` (the same join `TestApp::url` does at `tests/common/mod.rs:75`; `url` lives on `TestApp`, `metrics_url` on `TestServer`, reached through `Deref`). Add `metrics_base_url: base_url.clone()` to the `TestServer` literal in `tests/it/concealment.rs:351-355`, or the `it` binary stops compiling.

- [ ] **Step 2: Write the failing test** in `tests/it/health.rs`:

```rust
/// Metrics are operational data: they are served on their own listener, which a deployment
/// keeps off the public network, and never on the API port.
#[tokio::test]
async fn metrics_are_served_on_their_own_listener_only() {
    let app = common::TestApp::spawn().await;
    assert_ne!(app.metrics_base_url, app.base_url);
    let metrics = app.client.get(app.metrics_url("/metrics")).send().await.unwrap();
    assert_eq!(metrics.status(), 200);
    assert!(metrics.text().await.unwrap().contains("mindmount_http_requests_total"));
    let on_api_port = app.client.get(app.url("/metrics")).send().await.unwrap();
    assert_eq!(on_api_port.status(), 404);
    assert!(on_api_port.headers().contains_key("x-request-id"));
}
```

Run `cargo test --locked -p mindmount-server --test it health::metrics_are_served`. Expected: FAIL on `assert_ne!`.

- [ ] **Step 3: Implement** per "Decisions for the controller" (B-33): `/metrics` leaves `router`'s `operations` router; `metrics_router()` serves `GET /metrics` behind `request_id`; `serve_metrics_on` runs `axum::serve` on it; `serve` binds `listen_addr` and `metrics_listen_addr` first, logs both addresses, spawns the metrics server, runs `serve_on`, then aborts the metrics task. The testkit spawns `serve_metrics_on` on its second listener and sets `metrics_base_url` from it. Point every existing `/metrics` request in `tests/it/health.rs` and `tests/openapi.rs` at `app.metrics_url("/metrics")`; `metrics_and_openapi_carry_the_request_id` keeps both checks, each on its own listener. Add a config test: `metrics_listen_addr` defaults to port 9464 and `MINDMOUNT_METRICS_LISTEN_ADDR` overrides it (extend `loads_file_with_defaults` and the env test next to it).

- [ ] **Step 4: Run the test**, then `cargo test --locked -p mindmount-server --test openapi metrics`. Expected: PASS.

- [ ] **Step 5: Docs.**
  - README `:198`: `Outside `/v1`: `/health` on the API port, and `/metrics` on its own listener (`metrics_listen_addr`).`
  - README config table, after `MINDMOUNT_LISTEN_ADDR`: `| `MINDMOUNT_METRICS_LISTEN_ADDR` | `metrics_listen_addr` | Prometheus `/metrics`. Default `0.0.0.0:9464`; keep it off the public network. |`
  - README "Observability": `Prometheus metrics at `/metrics` on `metrics_listen_addr` (default `0.0.0.0:9464`), not on the API port. The endpoint is unauthenticated: expose that port only to your scraper.`
  - `mindmount.example.toml`: `metrics_listen_addr = "0.0.0.0:9464"` after `listen_addr`.
  - `Dockerfile`: `EXPOSE 9464` in the server stage.
  - `docker/playground/README.md`: one line where it explains the server's ports: `Metrics are at `http://mindmount:9464/metrics` inside the compose network; no port is published.` The compose file itself does not change (nothing scrapes metrics, and the server publishes no port).
  - Server design spec `:102` and `:399`: say `/metrics` is on its own listener.
  - Open-bugs spec: row line 96 (drop its closing "Needs a decision: ..." sentence, the owner decided), section B-33 Status: `fixed in wave 3 (this commit): `/metrics` is served only on `metrics_listen_addr` (default `0.0.0.0:9464`); `it::health::metrics_are_served_on_their_own_listener_only`.`

- [ ] **Step 6: Checks.** fmt, clippy, then `cargo test --locked --workspace` (background; the testkit changed, so every crate's tests run).

- [ ] **Step 7: Commit.** Stage `src/config.rs`, `src/app.rs`, `crates/mindmount-testkit/src/lib.rs`, the changed test files (`health.rs`, `concealment.rs`, `openapi.rs`), `README.md`, `mindmount.example.toml`, `Dockerfile`, `docker/playground/README.md` and both specs. Message: `fix(server): serve /metrics on its own listener`.

---

### Task 10: full checks, the mount e2e, the `serve` check, and the spec summary

**Files:**
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (intro line 3, Summary table, the `(this commit)` markers)

Run the steps one at a time: each waits for the previous one's completion notice.

- [ ] **Step 1: Host checks.** `cargo fmt --all --check`; `cargo clippy --locked --all-targets -- -D warnings`; `cargo clippy --locked --all-targets --features mindmount-cli/mount -- -D warnings`; `cargo test --locked --workspace` (background).
- [ ] **Step 2: Linux checks.** `docker/dev/linux-check.sh` (after Step 1).
- [ ] **Step 3: Mount e2e, once.** The mount talks to the changed server (B-09 errors, B-31 conditions, B-03 strict bodies, B-08 idle timeout). In the background, nothing else running:

```bash
docker/mount-e2e/run.sh > target/wave3-e2e.log 2>&1
```

Expected: exit 0. If it fails, read the log, fix it in a new commit attributed to the task that caused it, and run this step again.

- [ ] **Step 4: `app::serve` with both listeners, once.** No in-process test covers `serve` (the testkit uses `serve_on`). Start the playground after Step 3 has finished, with the port guard first: if `ss -ltn | grep -q ':5555 '` finds the port taken (the user's own playground), stop and report; never touch that project. Otherwise:

```bash
P="docker compose -p mindmount-wave3-check -f docker/playground/docker-compose.yaml"
$P up -d --build --wait
$P exec -T box bash -c 'exec 3<>/dev/tcp/mindmount/9464; printf "GET /metrics HTTP/1.0\r\nHost: mindmount\r\n\r\n" >&3; head -1 <&3'
$P exec -T box bash -c 'exec 3<>/dev/tcp/mindmount/7070; printf "GET /metrics HTTP/1.0\r\nHost: mindmount\r\n\r\n" >&3; head -1 <&3'
$P logs mindmount | grep -i listening
$P down -v
```

Expected: the first request prints `HTTP/1.0 200 OK` (or `HTTP/1.1 200 OK`), the second a `404` status line, and the log names both addresses. On failure, collect `$P logs mindmount` before `down -v`, fix in a commit attributed to Task 9, and rerun this step.

- [ ] **Step 5: Fill in the hashes.** Replace each `(this commit)` in the spec with the short hash of the task commit that wrote it (`git log --oneline fix/open-bugs-wave-2..HEAD -- docs/specs/2026-11-08-mindmount-open-bugs.md`). `grep -c '(this commit)' docs/specs/2026-11-08-mindmount-open-bugs.md` prints `0`.
- [ ] **Step 6: Summary.** In the open-bugs spec:
  - line 3: after the wave 2 clause, add `wave 3 fixed B-03, B-08, B-09, B-10, B-31, B-32, B-33, B-35 and B-36,` before `and two are closed by owner decision`.
  - Summary table (starting from wave 2's):

```markdown
| Group | Count | Open | Fixed | Closed (decision) |
|---|---|---|---|---|
| B: first-pass bugs, medium | 15 | 10 | 5 (B-13, B-03, B-08, B-09, B-10) | 0 |
| B: first-pass bugs, low | 36 | 15 | 19 (B-24, B-17, B-23, B-29, B-30, B-39, B-42, B-20, B-45, B-46, B-47, B-48, B-49, B-50, B-31, B-32, B-33, B-35, B-36) | 2 (B-34, B-51) |
| H: held fixes | 2 | 2 | 0 | 0 |
| X: other known bugs | 8 | 5 | 3 (X-4, X-1, X-3) | 0 |
| Total | 61 | 32 | 27 | 2 |
```

  If wave 2's final table differs from the one its plan gives (for example a bug ended "closed", not "fixed"), carry that difference over and say so in the report.
- [ ] **Step 7: Commit.** Stage `docs/specs/2026-11-08-mindmount-open-bugs.md`. Message: `docs(specs): open bugs summary after wave 3`.
- [ ] **Step 8: Report.** `git log --oneline fix/open-bugs-wave-2..HEAD` (the plan commit plus 10 task commits), the e2e result, and every decision taken on the way. Do not push or open the PR.
