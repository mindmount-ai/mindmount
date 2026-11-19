# Who did what Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Every change in the audit log and file history names the principal (the token's
`sub`) and the actor (`act.sub` when the token has a signed `act` claim, else the principal).

**Architecture:** The JWT authenticator checks `sub` and `act` by one name rule and puts the
actor in `Identity`, beside `Caller` (never in it). The actor travels through the `Tenant`
extractor into `RequestContext` and is written to `changes.actor`; the old column becomes
`changes.principal`. Open mode shrinks to root-only, and the context header goes. Tests move
to signed tokens first, so the removals break nothing.

**Tech Stack:** Rust (axum, sqlx, jsonwebtoken, serde_json, clap), Postgres, testcontainers.

**Spec:** `docs/specs/2026-11-19-who-did-what.md` (issue #66). Read it before any task; its
"Design" sections are referred to below as "spec §N".

## Global Constraints

- Name rule (spec §1): not empty; no whitespace at either end (`trim() == self`); no
  `char::is_control`; at most 512 bytes. A failing name is refused with `401`, never trimmed.
  The message names the claim and the rule, never the value.
- One 512-byte constant, `auth::MAX_NAME_BYTES`; `store/acl.rs::MAX_PRINCIPAL_ID_BYTES` is
  replaced by it.
- Refusal texts start `token has an invalid sub claim: ` and `token has an invalid act claim: `.
- `act` absent or `null` → actor = principal. Only `act.sub` is read; other keys ignored and
  never stored.
- `Caller` gets no new field. The actor never reaches access checks or the feed's grouping.
- No aliases, no compatibility code, no fallback for old field names (pre-release clean break).
- Schema edits go in place in `migrations/0001_init.sql` and `migrations/0004_idempotency_keys.sql`;
  no new migration.
- Docs use `docs/glossary.md` terms; no item codes; no time estimates; no email addresses; no
  credentials in code or logs.
- Box: 2 vCPUs. One `cargo build`/`cargo test` at a time across all agents. Run a background
  test and wait for its completion notice; never `until ! pgrep -f` loops.
- Commits: `type(scope): what changed`, staged by explicit path, ending with the
  `Co-Authored-By` line Claude Code provides. Never `git add -A`, never a bare `git stash`.
  Never push.

## Review Focus

1. **A token with `act` but the same permissions.** `alice` and `alice`+`act` must see and
   change exactly the same files, and share feed groups only when their `Caller`s match.
   Task 3 adds a test that the two tokens get the same ACL answer on a restricted path.
2. **A retry by another agent of the same principal.** Idempotency keys match on principal
   only (owner decision 5); a retry with the same key from an `act` token must replay, not
   conflict. Task 6 adds that case to the idempotency tests.
3. **`act.sub` equal to `sub`.** Must be accepted and print one name (`alice`), not
   `alice via alice`. Task 3 (server) and Task 7 (CLI formatter) pin it.
4. **A refused token's log line.** The debug log of a refused `act`/`sub` must not hold the
   value. Task 3 checks it with `log_capture::capture_logs_async`, as the existing
   token-rejection tests do.
5. **Saves merging across actors.** A third save by the first actor after the other actor's
   save in the same minute must not merge into the other actor's version. Task 6's merge
   test asserts three saves (A, B, A) make three versions.

---

## File map

| Area | Files |
|---|---|
| Token minting | `crates/mindmount-server/src/auth/dev.rs`, `src/bin/mindmount-server/token.rs` |
| Test harness | `crates/mindmount-testkit/src/lib.rs`, `crates/mindmount-server/tests/common/mod.rs`, `crates/mindmount-mount/tests/common/mod.rs`, `crates/mindmount-cli/tests/it/harness.rs`, test modules that call `spawn_jwt` or send open-mode headers by hand |
| Auth | `crates/mindmount-server/src/auth/{mod,jwt,open}.rs`, `src/app.rs` (warning text only if there), `src/store/acl.rs` (constant) |
| Client open mode | `crates/mindmount-client/src/{auth,transport}.rs`, `crates/mindmount-proto/src/wire.rs` |
| Context header | `src/api/headers.rs`, `src/config.rs`, `src/openapi.rs`, `src/api/{admin,tree_ops,files,batch,history,patch}.rs`, `src/store/{audit,history}.rs` |
| Storage and actor | `migrations/0001_init.sql`, `migrations/0004_idempotency_keys.sql`, `src/api/extract.rs`, `src/store/{audit,operation,idempotency,versions,write,edit,anchors,acl,moves,links,settings}.rs`, `src/store/batch/{bulk,prefetch}.rs`, `src/tenancy.rs`, `src/api/admin.rs` |
| API and CLI | `crates/mindmount-proto/src/{api,wire,types}.rs`, `src/store/{history,at}.rs`, `src/api/history.rs`, `crates/mindmount-client/src/endpoints/history.rs`, `crates/mindmount-cli/src/commands/history.rs` |
| Use-case test | `crates/mindmount-mount/tests/it/who_did_what.rs` (new module), `crates/mindmount-mount/tests/it/main.rs` |
| Docs | `docs/guide/{authentication,file-history,api,concepts,cli,tutorial-two-agents}.md`, `README.md`, `docs/glossary.md`, `docs/specs/2026-10-23-mindmount-server-design.md`, `AGENTS.md`, `docker/playground/{scripts/mint-token.sh,queries.sql,README.md}` |

Paths below are relative to the repo root; `src/` alone means `crates/mindmount-server/src/`.

---

### Task 1: `act` in minted tokens

**Files:**
- Modify: `src/auth/dev.rs` (`TokenRequest`, `mint_token`)
- Modify: `src/bin/mindmount-server/token.rs` (`MintArgs`, its tests)
- Modify: `crates/mindmount-testkit/src/lib.rs` (`JwtIssuer::token_expiring_at` fills `act: None`)
- Modify: every other `TokenRequest { … }` literal (find with `git grep -n "TokenRequest {"`)

**Interfaces:**
- Produces: `TokenRequest.act: Option<String>`; `mint_token` writes `"act": {"sub": <act>}`
  only when `Some`, no `act` key when `None`. `token mint --act NAME`.

- [ ] **Step 1: Write the failing tests**
  - In `auth/dev.rs` tests (add a `#[cfg(test)] mod tests` if none): `mint_token_writes_act_only_when_given`
    — decode the payload part (base64url, no verification) of two minted tokens and assert
    `claims["act"] == json!({"sub": "claude-code"})` for one and `claims.get("act").is_none()`
    for the other.
  - In `token.rs` tests, beside the existing parse tests: `mint_parses_act` — parsing
    `token mint --key k --tenant t --sub alice --act claude-code` gives `args.act ==
    Some("claude-code")`; without `--act`, `None`.
- [ ] **Step 2: Run them, expect compile failure** — `cargo test -p mindmount-server --lib auth::dev` and `cargo test -p mindmount-server --bin mindmount-server token`.
- [ ] **Step 3: Implement.** `MintArgs.act: Option<String>` (`#[arg(long)]`, doc: "The agent
  doing the work, written as `act.sub`; history shows `<sub> via <act>`."). No check of the
  name at mint time (spec §8).
- [ ] **Step 4: Run the same two commands, expect PASS.**
- [ ] **Step 5: Commit** `feat(server): token mint --act writes a signed act claim`.

---

### Task 2: The test harness runs on signed tokens

No product code changes in this task. After it, no test sends `x-mindmount-principal`,
`x-mindmount-groups` or `x-mindmount-scope`, so Task 4 can remove them.

**Files:**
- Modify: `crates/mindmount-testkit/src/lib.rs`
- Modify: `crates/mindmount-server/tests/common/mod.rs`
- Modify: `crates/mindmount-mount/tests/common/mod.rs`
- Modify: `crates/mindmount-cli/tests/it/harness.rs`
- Modify: every caller of `spawn_jwt`/`Fs::jwt` (list: `git grep -n "spawn_jwt\|Fs::jwt" crates`),
  `crates/mindmount-server/tests/bench.rs`, and the hand-built open-mode requests in
  `tests/it/feed/connection.rs`, `tests/it/scopes.rs`, `tests/it/isolation.rs`,
  `tests/it/files_patch.rs`, `tests/it/client_routes.rs`, `tests/openapi.rs`

**Interfaces:**
- Consumes: `TokenRequest.act` (Task 1).
- Produces (testkit):
  - `TestServer::spawn()`, `spawn_with(customize)`, `spawn_with_state(customize)`: JWT mode
    (issuer `mindmount-test-issuer`, audience `mindmount-test`, a fresh Ed25519 key).
  - `TestServer::spawn_open() -> TestServer`: open mode, as `spawn()` is today.
  - `TestServer::issuer(&self) -> &JwtIssuer` (panics with "open-mode server has no issuer"
    on an open-mode server).
  - `TestServer` holds the issuer and the public-key file guard in `Option<Arc<…>>` fields, so
    the key file lives as long as any clone of the server; `spawn_instance` reuses the config
    **and** these fields, so it works in JWT mode (drop its "Not for a server from
    `spawn_jwt`" note).
  - `TestServer::client() -> Client`: JWT mode, a bearer token `sub: root`, scope
    `ADMIN_SCOPES`; open mode, `Auth::open(tenant)`.
  - `TestServer::client_as(principal: &str, groups: &[&str]) -> Client`: a token with
    `READ_WRITE_SCOPES` and those groups (JWT mode only).
  - `TestServer::client_acting(principal: &str, act: &str) -> Client`: a token with
    `READ_WRITE_SCOPES` and `act`.
  - `JwtIssuer::token_for(&self, tenant: &str, spec: &TokenSpec<'_>) -> String`, where
    `pub struct TokenSpec<'a> { pub subject: &'a str, pub scope: &'a str, pub groups: &'a [&'a str], pub paths: Option<&'a [&'a str]>, pub act: Option<&'a str> }`.
    The existing `token`, `expired_token`, `token_expiring_in`, `admin_token` keep their
    signatures and call through it.
  - `TestServer::spawn_jwt` is removed; its callers use `spawn()` and `issuer()`.
- Produces (server tests): `TestApp::spawn()` JWT; `TestApp::spawn_open()`; `TestApp::issuer()`;
  `TestApp::spawn_jwt` removed. `Actor` fields `{ app, principal: String, scope: String, act: Option<String> }`;
  `root()` = principal `root`, scope `ADMIN_SCOPES`; `user(p)` = scope `READ_WRITE_SCOPES`;
  `.scope(s)` and new `.act(name)` builders; `with_token(token)` keeps sending a given token.
  `Actor::request` always sends `Authorization: Bearer` (minted per call, or the given token);
  on an open-mode `TestApp` it sends only the tenant header and `user()` panics with "open
  mode is root only".
- Produces (mount tests): `Harness::as_user(p)` uses `client_as`; new
  `Harness::second_mount_with(&self, client: Client) -> Harness`; `second_mount()` calls it
  with `self.server.client()`; `behind_proxy_with` builds its client with the root bearer
  token (`Auth::Bearer(server.issuer().token_for(…root…))`).
- Produces (CLI tests): `Fs::open()` uses `TestServer::spawn_open()` (it runs the binary as
  root with `--tenant`); `Fs::jwt()` uses `spawn()` and `issuer()`.
- `tests/bench.rs` uses `TestApp::spawn_open()` (it measures storage, not auth; numbers stay
  comparable).

- [ ] **Step 1: Write the failing harness test.** In `crates/mindmount-server/tests/it/` add to
  an existing module about auth (`scopes.rs`): `harness_users_are_signed_tokens` — spawn
  `TestApp::spawn()`, `app.user("ann").put_text("/x.md", "a")` succeeds, and the change row
  read with `app.root()` from `GET /v1/changes?path=/x.md` has `"actor": "ann"` (the field
  still holds the principal at this point).
- [ ] **Step 2: Run it, expect compile failure** — `cargo test -p mindmount-server --test it scopes::harness_users`.
- [ ] **Step 3: Implement the testkit and harness changes above.** Key generation:
  `generate_keypair()` per spawn (an Ed25519 key costs microseconds), its public key written
  to a temp file held by an `Arc<RemovedOnDrop>` in the server.
- [ ] **Step 4: Move the call sites** listed under Files. Hand-built requests that sent the
  removed headers or only the tenant header now use `app.root()`/`app.user(p)` builders or
  `issuer().token_for`. The websocket in `feed/connection.rs` sends the bearer token.
  `client_routes.rs` uses `client_as`.
- [ ] **Step 5: Run each touched binary, one at a time:**
  `cargo test -p mindmount-server --test it` → all pass;
  `cargo test -p mindmount-server --test openapi` → pass;
  `cargo test -p mindmount-mount --test it` → pass;
  `cargo test -p mindmount-cli --test it` → pass;
  `cargo test -p mindmount-server --test bench --no-run` → builds.
- [ ] **Step 6: Check no test still sends the removed headers:**
  `git grep -n "PRINCIPAL_HEADER\|GROUPS_HEADER\|SCOPE_HEADER\|open_as" -- 'crates/*/tests' crates/mindmount-testkit`
  → no output.
- [ ] **Step 7: Commit** `test: the harness acts through signed tokens, open mode only for root`.

---

### Task 3: The name rule and the actor from `act`

**Files:**
- Modify: `src/auth/mod.rs` (`MAX_NAME_BYTES`, `name_rule_violation`, `Identity.actor`, doc comment)
- Modify: `src/auth/jwt.rs` (`Claims.act`, checks in `authenticate`, tests)
- Modify: `src/auth/open.rs` (fills `actor: ROOT_PRINCIPAL` for root, `actor: principal` for a header principal until Task 4)
- Modify: `src/store/acl.rs` (use `MAX_NAME_BYTES`)
- Modify: `src/api/extract.rs` (`Tenant.actor`)
- Test: `crates/mindmount-server/tests/it/scopes.rs`

**Interfaces:**
- Produces: `pub const MAX_NAME_BYTES: usize = 512;` in `auth`;
  `pub(crate) fn name_rule_violation(name: &str) -> Option<&'static str>` returning the fixed
  rule text (for example `"must be 1 to 512 bytes, with no control characters and no whitespace at either end"`)
  or `None`; `Identity { tenant_external_id, caller, actor: String, expires_at }`;
  `api::extract::Tenant { id, caller, actor: String }`.

- [ ] **Step 1: Write the failing unit tests.**
  - `auth/mod.rs`: `name_rule_cases` — table: `"alice"`, `"claude-code"`, `"a b"`, a
    512-byte name → `None`; `""`, `" alice"`, `"alice "`, `"\u{a0}alice"`, `"al\u{7}ice"`,
    `"al\nice"`, a 513-byte name → `Some(_)`.
  - `auth/jwt.rs` (signs raw claims with `jsonwebtoken::encode` over a `serde_json::Value`
    and the test key pair, like the existing tests): `act_and_sub_claims_are_checked` —
    `sub: ""` → `401` with message starting `token has an invalid sub claim: `;
    `act: {"sub": " x"}` → starts `token has an invalid act claim: `;
    `act: "claude-code"` → starts `token has an invalid act claim: `; none of the three
    messages contains the bad value. `act: null` and no `act` → `identity.actor == sub`;
    `act: {"sub": "claude-code", "act": {"sub": "x"}, "iss": "y"}` → actor `claude-code`;
    `act: {"sub": "alice"}` with `sub: alice` → actor `alice`.
  - `auth/jwt.rs`: `refused_act_is_not_logged` — capture logs while refusing
    `act: {"sub": "secret-name\u{7}"}`; the captured text does not contain `secret-name`.
- [ ] **Step 2: Run, expect failures** — `cargo test -p mindmount-server --lib auth::`.
- [ ] **Step 3: Implement.** `Claims.act: Option<serde_json::Value>` with `#[serde(default)]`
  (serde reads `null` as `None`, which is wanted). In `authenticate`, after the `tenant`
  check: `sub` through `name_rule_violation`; then `act` → `None` gives actor = `sub`;
  `Some(Value::Object(map))` with `map["sub"]` a `Value::String` passing the rule gives that
  string; anything else is `AppError::unauthenticated(format!("token has an invalid act claim: {rule}"))`
  with `rule` either the name rule text or `"act must be an object with a string sub"`.
  `Tenant::with_scope` copies `identity.actor` into `Tenant.actor`. `store/acl.rs` uses
  `crate::auth::MAX_NAME_BYTES` in place of its own constant.
- [ ] **Step 4: Write the integration test** in `tests/it/scopes.rs`:
  `act_never_changes_access` — restrict `/r` to `alice` (`app.restrict`), then
  `app.user("alice").act("claude-code")` reads `/r/f.md` (200) and `app.user("bob").act("alice")`
  gets the same answer as `app.user("bob")` (404).
- [ ] **Step 5: Run** `cargo test -p mindmount-server --lib auth::` and
  `cargo test -p mindmount-server --test it scopes::` → PASS.
- [ ] **Step 6: Commit** `feat(server): check sub and act by one name rule; the actor comes from act.sub`.

---

### Task 4: Open mode is root only

**Files:**
- Modify: `src/auth/open.rs` (read only the tenant header; tests)
- Modify: `src/auth/mod.rs` (start-up warning: "AUTH MODE IS NONE: the API is fully open; every request runs as root"; `Identity` doc drops "the identity headers")
- Modify: `crates/mindmount-proto/src/wire.rs` (remove `PRINCIPAL_HEADER`, `GROUPS_HEADER`, `SCOPE_HEADER`)
- Modify: `crates/mindmount-client/src/auth.rs`, `src/transport.rs` (remove `Auth::open_as`, `OpenIdentity.principal`, `OpenPrincipal`; the transport sends only the tenant header; its test)
- Test: `crates/mindmount-server/tests/it/scopes.rs` (or the module holding open-mode tests)

**Interfaces:**
- Produces: `OpenIdentity { tenant }` only; `Auth::open(tenant)` the only open constructor.

- [ ] **Step 1: Write the failing test** `open_mode_records_root_as_principal_and_actor` —
  `TestApp::spawn_open()`, `app.root().put_text("/o.md", "x")`, then the row read straight
  from the database (`SELECT actor FROM changes WHERE path = '/o.md'` on
  `app.owner_pool().await`) is `root`. (Task 6 extends it to assert `principal` too.)
  Replace the open-mode unit tests in `auth/open.rs` with: no headers → root in `default`;
  `x-mindmount-tenant: acme` → root in `acme`; the bad-tenant table stays.
- [ ] **Step 2: Run** `cargo test -p mindmount-server --lib auth::open` → fails to compile
  until the headers are gone.
- [ ] **Step 3: Implement** the removals above. `Caller::root()` doc: "Open mode: every scope
  and no path restriction".
- [ ] **Step 4: Check exact names are gone:**
  `git grep -n "PRINCIPAL_HEADER\|GROUPS_HEADER\|SCOPE_HEADER\|x-mindmount-principal\|x-mindmount-groups\|x-mindmount-scope\|open_as\|OpenPrincipal" crates docker`
  → no output.
- [ ] **Step 5: Run** `cargo test -p mindmount-server --lib`, `cargo test -p mindmount-client --lib`,
  `cargo test -p mindmount-server --test it scopes::` → PASS.
- [ ] **Step 6: Commit** `feat!: open mode is always root; the principal, groups and scope headers are removed`.

---

### Task 5: The context header goes

**Files:**
- Modify: `crates/mindmount-proto/src/wire.rs` (remove `CONTEXT_HEADER`)
- Modify: `src/api/headers.rs` (remove `request_context`; `Mutation` in `src/api/extract.rs` calls `RequestContext::new(&caller)` directly)
- Modify: `src/config.rs` (remove `MetadataLimits.context_header_max_bytes`, its default, its env key, the doc comment's "and the audit context header", and the key in `every_limits_env_key_sets_its_field` (array length 34 → 33) and in the assertion at the test's end)
- Modify: `src/openapi.rs` (remove `params::ContextHeader`), and every `params(…, ContextHeader)` in `src/api/{admin,tree_ops,files,batch,history,patch}.rs`
- Modify: `src/store/audit.rs` (`RequestContext::new` takes no context; `with_audit_fields` stores the fields alone; `AuditContext` removed)
- Modify: `src/store/history.rs` (`conceal_link_target` reads `LinkAuditFields` directly; its test)
- Test changes: `tests/it/audit.rs`, `tests/it/anchors.rs` (stored JSON without `"caller_context"`), `tests/it/files_write.rs`, `tests/it/history/mod.rs` (stop sending the header; drop assertions on it)

**Interfaces:**
- Produces: `RequestContext::new(caller: &Caller) -> RequestContext` with `context: None`
  (Task 6 adds the `actor` argument).
  `with_audit_fields(&self, fields: &impl AuditFields) -> AppResult<Self>` sets
  `context = Some(serde_json::to_value(fields)?)`.

- [ ] **Step 1: Update the tests first:** `store/audit.rs` unit test asserts an ACL row's
  context is exactly the fields (`json!({"target": "/t"})` style, no `caller_context` key);
  `store/history.rs` link concealment test reads a context without `caller_context`.
- [ ] **Step 2: Run** `cargo test -p mindmount-server --lib store::audit store::history` → fail.
- [ ] **Step 3: Implement** the removals.
- [ ] **Step 4: Check names are gone:**
  `git grep -n "CONTEXT_HEADER\|x-mindmount-context\|caller_context\|context_header_max_bytes\|ContextHeader" crates docker`
  → no output.
- [ ] **Step 5: Run** `cargo test -p mindmount-server --lib`, then
  `cargo test -p mindmount-server --test openapi`, then
  `cargo test -p mindmount-server --test it audit:: anchors:: files_write:: history::` → PASS.
- [ ] **Step 6: Commit** `feat!: remove the context header; changes.context holds only an operation's own fields`.

---

### Task 6: Principal and actor in storage, the merge rule and idempotency keys

**Files:**
- Modify: `migrations/0001_init.sql` (`changes`: `principal TEXT NOT NULL, actor TEXT NOT NULL`)
- Modify: `migrations/0004_idempotency_keys.sql` (`actor` → `principal`)
- Modify: `src/store/audit.rs` (`RequestContext { operation_id, principal, actor, context, idempotency_key }`; `record_change`, `INSERT_CHANGES_SQL` (`$3` principal, new parameter for actor; renumber and update the parameter doc comments), `REMEMBER_KEYS_SQL`)
- Modify: `src/store/operation.rs` (doc only if it mentions actor)
- Modify: `src/api/extract.rs` (`Mutation` passes `tenant.actor`)
- Modify: `src/store/idempotency.rs`, `src/store/batch/{bulk,prefetch}.rs` (`principal`)
- Modify: `src/store/versions.rs` (`try_merge(…, principal: &str, actor: &str)`, `MergeItem { node, newest, principal, actor }`, `MERGE_SQL` `c.principal = $3 AND c.actor = $5`, `MERGE_MANY_SQL` unnest of both; the SQL-text unit tests `the_merge_rule_names_every_condition` and `the_batch_merge_rule_names_every_condition` list both conditions)
- Modify: `src/store/{write,edit,anchors,acl,moves,links}.rs` (`op.ctx.principal` for `created_by`/`modified_by`/`granted_by`)
- Modify: `src/tenancy.rs` (`SYSTEM_ACTOR` → `SYSTEM_PRINCIPAL`)
- Modify: `src/store/settings.rs`, `src/api/admin.rs` (log `principal` and `actor`)
- Modify: `src/store/history.rs`, `src/store/at.rs` (select `c.principal, c.actor`; row structs gain `principal`; the response still maps to today's wire fields until Task 7 — map `actor` from the row's `actor`)
- Modify: every test SQL naming the columns: `git grep -n "actor" -- 'crates/*/tests' | grep -i "insert\|select\|changes\|idempotency"` (known: `tests/bench.rs`, `tests/query_plans.rs`, `tests/it/feed/{endings,lines,rows,connection}.rs`, `tests/it/history/{access,random,mod}.rs`, `tests/it/schema.rs`, `tests/it/batch.rs`)
- Modify: `docker/playground/queries.sql` (`\set changes` shows `c.principal, c.actor`)
- Modify: `crates/mindmount-proto/src/types.rs` doc comment on the merge ("by the same principal and actor")
- Test: `crates/mindmount-server/tests/it/history/write.rs`, `tests/it/idempotency.rs`, `tests/it/scopes.rs`

**Interfaces:**
- Consumes: `Tenant.actor` (Task 3), `RequestContext::new` (Task 5).
- Produces: `RequestContext::new(caller: &Caller, actor: &str) -> RequestContext`
  (`principal = caller.principal.clone()`); fields `principal: String`, `actor: String`;
  `changes.principal`, `changes.actor`; `idempotency_keys.principal`.

- [ ] **Step 1: Write the failing tests.**
  - `tests/it/history/write.rs`, beside `saves_by_one_actor_in_one_minute_merge`:
    `saves_by_another_actor_of_the_same_principal_do_not_merge` — history on for `/w`;
    `same_minute(&app).await`; saves of `/w/f.md` by `app.user("alice")`, then
    `app.user("alice").act("claude-code")`, then `app.user("alice")` again (each with the
    previous ETag); `GET /v1/versions?path=/w/f.md` has 3 versions (Review Focus 5).
  - `tests/it/idempotency.rs`: `a_retry_by_another_actor_of_the_principal_replays` — a PUT
    with key K by `user("alice")`, the same PUT with K by `user("alice").act("claude-code")`
    gets the first result (same status and body), not a conflict (Review Focus 2).
  - Extend `open_mode_records_root_as_principal_and_actor` (Task 4) to select
    `principal, actor` → `("root", "root")`.
  - `tests/it/scopes.rs` `harness_users_are_signed_tokens` (Task 2): its row now selected
    from the database has `principal = 'ann'` and `actor = 'ann'`.
- [ ] **Step 2: Run** `cargo test -p mindmount-server --test it history::write:: idempotency:: scopes::` → fail.
- [ ] **Step 3: Implement** the storage and code changes above. Keep `Caller` untouched.
- [ ] **Step 4: Check old names are gone:**
  `git grep -n "SYSTEM_ACTOR\|ctx\.actor.*created_by\|c\.actor = \$3\b" crates` → no output, and
  `git grep -n "actor" migrations` shows only the two `changes` columns' context in `0001`.
- [ ] **Step 5: Run, one at a time:** `cargo test -p mindmount-server --lib`;
  `cargo test -p mindmount-server --test it`; `cargo test -p mindmount-server --test query_plans`
  (SQL changed); `cargo test -p mindmount-server --test bench --no-run`.
- [ ] **Step 6: Commit** `feat!: changes record principal and actor; saves merge only for the same principal and actor`.

---

### Task 7: Principal and actor in the API and the CLI

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (`ChangeEntry`, `VersionEntry`: `principal: String`, `actor: String`; `PastEntry`: `principal: Option<String>`, `actor: Option<String>`; `PastEntry::folder`; doc comments)
- Modify: `crates/mindmount-proto/src/wire.rs` (`ChangesQuery.principal: Option<String>` beside `actor`; the query-string test covers both)
- Modify: `src/store/history.rs` (`ChangesFilter.principal`; `CHANGES_SQL` `($n::text IS NULL OR c.principal = $n)`, renumber; time-budget text `"the change log query ran out of its time budget; narrow it (since, until, principal, actor, op or path) and retry"`)
- Modify: `src/store/at.rs` (`VersionRow.principal`, `to_entry`)
- Modify: `src/api/history.rs` (pass `query.principal`; OpenAPI `params` gains `("principal" = Option<String>, Query)`)
- Modify: `crates/mindmount-client/src/endpoints/history.rs` (`changes` gains `principal: Option<&str>, actor: Option<&str>`; update its callers)
- Modify: `crates/mindmount-cli/src/commands/history.rs` (`--principal`, `--actor`; formatter; output)
- Test: `crates/mindmount-server/tests/it/history/` (change-log filter test), CLI unit tests in `history.rs`

**Interfaces:**
- Consumes: `changes.principal`/`changes.actor` (Task 6).
- Produces: `pub(crate) fn who(principal: &str, actor: &str) -> Cow<'_, str>` in
  `crates/mindmount-cli/src/commands/history.rs`: `principal` when equal, else `format!("{principal} via {actor}")`.
  `Client::changes(&self, path: &FsPath, recursive: bool, limit: Option<usize>, principal: Option<&str>, actor: Option<&str>) -> Result<ChangesResponse>`.
  CLI: `History { path, recursive, limit, #[arg(long)] principal: Option<String>, #[arg(long)] actor: Option<String> }`.

- [ ] **Step 1: Write the failing tests.**
  - CLI unit: `who_prints_one_name_or_principal_via_actor` — `who("alice", "alice") == "alice"`,
    `who("alice", "claude-code") == "alice via claude-code"`. Update
    `history_prints_time_actor_op_and_path_or_redacted` and the versions JSON fixture
    (`"actor": "ann"` → `"principal": "ann", "actor": "ann"`) and add a row whose principal
    and actor differ, printed as `ann via bot`.
  - CLI unit: `a_filter_lists_the_change_log` — parsing `history /f.md --actor bot` gives
    `actor: Some("bot")`; the `history` function chooses the change log when either filter
    is set (test the choice through a small pure helper `fn lists_changes(recursive: bool, principal: &Option<String>, actor: &Option<String>) -> bool`
    if the async path is hard to unit-test; versions are still tried only when it is false).
  - Server `it`, in `tests/it/history/mod.rs`: `changes_filter_by_principal_and_actor` —
    three saves by `user("alice")`, `user("alice").act("claude-code")`, `user("bob")` under
    `/q`; `?recursive=true&principal=alice` → 2 rows; `&actor=claude-code` → 1 row;
    `&principal=alice&actor=alice` → 1 row; every row has both fields.
  - `proto/wire.rs`: the `ChangesQuery` round-trip test includes `principal=ann`.
- [ ] **Step 2: Run** `cargo test -p mindmount-cli --lib` and
  `cargo test -p mindmount-server --test it history::changes_filter` → fail.
- [ ] **Step 3: Implement.** Help text for the two flags: "Only changes by this principal
  (a filter lists the change log, also for a file)" and "Only changes by this actor (…)".
- [ ] **Step 4: Run, one at a time:** `cargo test -p mindmount-proto`; `cargo test -p mindmount-cli`;
  `cargo test -p mindmount-server --test it history::`; `cargo test -p mindmount-server --test openapi`;
  `cargo test -p mindmount-server --test query_plans` → PASS.
- [ ] **Step 5: Commit** `feat!: change log and versions name the principal and the actor; history --principal and --actor`.

---

### Task 8: The use case through two mounts

**Files:**
- Create: `crates/mindmount-mount/tests/it/who_did_what.rs`
- Modify: `crates/mindmount-mount/tests/it/main.rs` (`mod who_did_what;`)

**Interfaces:**
- Consumes: `TestServer::client_as`, `client_acting` (Task 2), `Harness::as_user`,
  `Harness::second_mount_with` (Task 2), `Client::changes(…, principal, actor)` (Task 7),
  `TestServer::anchor(path, Some(HistorySetting::On))` (exists in the testkit).

- [ ] **Step 1: Write the test** `two_tokens_of_one_principal_show_both_names` —
  `let a = Harness::as_user("alice").await;` grant `alice` on `/work` (or use the default
  `tenant:*` root grant, which already allows read and write); turn history on for `/work`;
  `let b = a.second_mount_with(a.server.client_acting("alice", "claude-code"));`
  mount A writes and releases `/work/a.md`, mount B writes and releases `/work/b.md`, through
  the harness's create/write/release helpers. Then with `a.server.client()`:
  `changes(/work, recursive, None, None, None)` has `a.md` with principal `alice`, actor
  `alice`, and `b.md` with principal `alice`, actor `claude-code`;
  `changes(…, None, Some("claude-code"))` → only `b.md` rows;
  `changes(…, Some("alice"), None)` → rows for both files.
- [ ] **Step 2: Run** `cargo test -p mindmount-mount --test it who_did_what::` → PASS (all
  code exists; if it fails, the earlier task that broke it is fixed, not this test).
- [ ] **Step 3: Commit** `test(mount): two mounts with two tokens of one principal record both names`.

---

### Task 9: Docs, glossary, playground and the migrations rule

**Files:**
- Modify: `docs/guide/authentication.md`, `docs/guide/file-history.md`, `docs/guide/api.md`,
  `docs/guide/concepts.md`, `docs/guide/cli.md`, `docs/guide/tutorial-two-agents.md`,
  `README.md`, `docs/glossary.md`, `docs/specs/2026-10-23-mindmount-server-design.md`,
  `AGENTS.md`, `docker/playground/scripts/mint-token.sh`, `docker/playground/README.md`

- [ ] **Step 1: Glossary first.** Add **Principal**: "the identity whose permissions apply to a
  request: the token's `sub` (`root` in open mode). The audit log records it on every
  change." Rewrite **Actor**: "who did the work of a change: the token's `act.sub` (a signed
  claim the token issuer sets), else the principal. It never grants or limits anything."
  **Caller**: "… It comes from the JWT; in open mode it is always root." **Open mode**: "…
  The tenant comes from the `x-mindmount-tenant` header; every request runs as root (an
  admin that ACLs do not limit)." **Version**: "saves by one principal and actor in one
  minute merge". Remove "principal" from the opening industry-terms list.
- [ ] **Step 2: Authentication guide.** A section "Who did what" with: the claim shape
  (`"act": {"sub": "claude-code"}`), only `act.sub` is read, `act: null` is the same as no
  `act`, the name rule and the two 401 messages; the promise in these words: "The log says
  whom the token was made for, not which program used it." and one paragraph on one
  credential per agent; the two issuer patterns (platform; organisation) from the spec's
  "Use case"; one line on why there is no client-sent label; `token mint --act claude-code`
  in the development tokens block. Open mode bullet: only `x-mindmount-tenant`; every request
  runs as root.
- [ ] **Step 3: The other guides.** File history: the merge sentence says "by the same
  principal and actor"; `mindmount history` shows `alice via claude-code`; a filter lists
  the change log. Concepts and API: `since`, `until`, `principal`, `actor`, `op`. CLI guide:
  the two flags and the who-column. Tutorial: line 66 becomes "The principal of each change
  is the `sub` of the token that made it…; a token with `--act` adds the actor, shown as
  `admin via <agent>`." `README.md` line 86: every request in open mode runs as root.
- [ ] **Step 4: Server design spec.** Update the open-mode bullet (around line 184), the
  `changes` table (around line 419: `principal`, `actor`; drop "from X-Mindmount-Context"),
  the `X-Mindmount-Context` bullet (around line 538: remove), the stat `at` and versions
  rows (lines 560, 582: "principal, actor"), the `/v1/changes` row (filters
  `principal=&actor=`), and the merge rule (around line 1062).
- [ ] **Step 5: AGENTS.md** Conventions bullet becomes: "Server schema changes: from the first
  release on, a new file in `migrations/` (`000N_description.sql`), and an applied migration
  is never edited. Before the first release, a change may edit an applied migration in
  place; it then states that dev databases must be recreated."
- [ ] **Step 6: Playground.** `mint-token.sh`: `token_file="/tokens/${PLAYGROUND_TOKEN_NAME:-$user}.jwt"`
  and the echo line; the usage comment lists `--act` and `PLAYGROUND_TOKEN_NAME`. README: the
  use case in four commands (mint `alice`, mint `alice` with `PLAYGROUND_TOKEN_NAME=claude`
  and `--act claude-code`, `mount.sh alice`, `mount.sh claude`, then
  `as.sh admin history -r / --actor claude-code`), and one line that a playground made before
  this change needs `docker compose -f docker/playground/docker-compose.yaml down -v`.
- [ ] **Step 7: Check the exact old names** in the living docs:
  `git grep -n "x-mindmount-principal\|x-mindmount-groups\|x-mindmount-scope\|x-mindmount-context\|X-Mindmount-Context\|X-Mindmount-Principal\|caller_context\|context_header_max_bytes" -- crates docker README.md docs/guide docs/glossary.md docs/specs/2026-10-23-mindmount-server-design.md docs/specs/2026-10-24-mindmount-mount-design.md`
  → no output. Dated plans and review specs are a record; leave them.
- [ ] **Step 8: Commit** `docs: principal and actor, the act claim, open mode as root`.

---

### Task 10: Whole-branch verification

- [ ] **Step 1:** `cargo fmt --all --check` → no output.
- [ ] **Step 2:** `cargo clippy --all-targets -- -D warnings` → no warnings (Linux host: this
  covers the mount adapter and runner).
- [ ] **Step 3:** the CLI dependency check from `AGENTS.md` → exits 0.
- [ ] **Step 4:** `cargo test --workspace` in the background; wait for its notice → all pass.
  Record the counts for the PR.
- [ ] **Step 5:** `cargo test -p mindmount-server --test query_plans` → pass (SQL changed).
- [ ] **Step 6:** No docker mount-e2e run is required: no kernel path changed and the e2e
  stack stays in open mode (spec, decision 13). Say so in the PR.
- [ ] **Step 7:** The PR states once that dev databases (main stack, playground) must be
  recreated with `down -v`, because `0001` and `0004` changed in place.
