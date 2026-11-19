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
- `nodes.created_by`, `nodes.modified_by`, `acl_entries.granted_by` and idempotency keys hold
  the **principal**, never the actor.
- No aliases, no compatibility code, no fallback for old field names (pre-release clean break).
- Schema edits go in place in `migrations/0001_init.sql` and `migrations/0004_idempotency_keys.sql`;
  no new migration.
- Docs use `docs/glossary.md` terms; no item codes; no time estimates; no email addresses; no
  credentials in code or logs.
- Box: 2 vCPUs. One `cargo build`/`cargo test` at a time across all agents. Run a long test
  in the background and wait for its completion notice; never `until ! pgrep -f` loops.
- Several test filters go after `--` (`cargo test -p X --test it -- a:: b::`); cargo takes only
  one before it.
- Once per task, run the whole `it` binary of each crate the task changed (AGENTS.md); the
  focused runs in the steps come first.
- Commits: `type(scope): what changed`, staged by explicit path, ending with the
  `Co-Authored-By` line Claude Code provides. Never `git add -A`, never a bare `git stash`.
  Never push.

## Review Focus

1. **A token with `act` but the same permissions.** `alice` and `alice`+`act` must see and
   change exactly the same files. Task 4's `act_never_changes_access` pins it.
2. **The principal columns get the actor.** A save by an `act` token must leave
   `modified_by = alice` and an ACL change `granted_by = alice`. Task 6 renames the field
   first so the compiler finds every use, and its `act_tokens_record_the_principal_on_nodes`
   test pins it.
3. **A retry by another agent of the same principal.** Idempotency keys match on principal
   only (owner decision 5); a retry with the same key from an `act` token replays. Task 6
   adds that guard.
4. **`act.sub` equal to `sub`.** Accepted, printed as one name (`alice`). Task 4 (server)
   and Task 7 (CLI formatter) pin it.
5. **Saves merging across actors.** A, B, A saves in one minute make three versions, not
   two. Task 6's merge test asserts it.

---

## File map

| Area | Files |
|---|---|
| Token minting | `crates/mindmount-server/src/auth/dev.rs`, `src/bin/mindmount-server/token.rs` |
| Test harness | `crates/mindmount-testkit/src/lib.rs`, `crates/mindmount-server/tests/common/mod.rs`, `crates/mindmount-mount/tests/common/mod.rs`, `crates/mindmount-cli/tests/it/harness.rs`, test modules that call `spawn_jwt`, use `Auth::open` against a test app, or send open-mode headers |
| Open mode | `src/auth/{mod,open}.rs`, `crates/mindmount-proto/src/wire.rs`, `crates/mindmount-client/src/{auth,transport,lib}.rs` |
| Name rule and actor | `src/auth/{mod,jwt,open}.rs`, `src/store/acl.rs` (constant), `src/api/extract.rs` and every `Tenant { … }` pattern in `src/api/` |
| Context header | `src/api/headers.rs`, `src/config.rs`, `src/openapi.rs`, `src/api/{admin,tree_ops,files,batch,history,patch}.rs`, `src/store/{audit,history}.rs` |
| Storage | `migrations/0001_init.sql`, `migrations/0004_idempotency_keys.sql`, `src/store/{audit,idempotency,versions,write,edit,anchors,acl,moves,links,settings,history,at}.rs`, `src/store/batch/{bulk,prefetch}.rs`, `src/tenancy.rs`, `src/api/admin.rs`, test SQL, `AGENTS.md` |
| API and CLI | `crates/mindmount-proto/src/{api,wire}.rs`, `src/store/{history,at}.rs`, `src/api/history.rs`, `crates/mindmount-client/src/endpoints/history.rs`, `crates/mindmount-cli/src/commands/history.rs`, callers of `Client::changes` |
| Use-case test | `crates/mindmount-mount/tests/it/who_did_what.rs` (new), `crates/mindmount-mount/tests/it/main.rs` |
| Docs | `docs/guide/{authentication,file-history,api,concepts,cli,tutorial-two-agents}.md`, `README.md`, `docs/glossary.md`, `docs/specs/2026-10-23-mindmount-server-design.md`, `docker/playground/{scripts/mint-token.sh,queries.sql,README.md}` |

Paths are relative to the repo root; `src/` alone means `crates/mindmount-server/src/`.

---

### Task 1: `act` in minted tokens

**Files:**
- Modify: `src/auth/dev.rs` (`TokenRequest`, `mint_token`)
- Modify: `src/bin/mindmount-server/token.rs` (`MintArgs`)
- Modify: the other `TokenRequest { … }` literals: `src/auth/jwt.rs` tests, `crates/mindmount-testkit/src/lib.rs` (`token_expiring_at`), with `act: None`

**Interfaces:**
- Produces: `TokenRequest.act: Option<String>`; `mint_token` writes `"act": {"sub": <act>}`
  only when `Some`, no `act` key when `None`. `token mint --act NAME`.

- [ ] **Step 1: Write the failing test** in `auth/dev.rs` (add `#[cfg(test)] mod tests`):
  `mint_token_writes_act_only_when_given` — decode the payload part (base64url, no
  verification) of two minted tokens: one has `claims["act"] == json!({"sub": "claude-code"})`,
  the other has no `act` key.
- [ ] **Step 2: Run** `cargo test -p mindmount-server --lib auth::dev` → compile failure.
- [ ] **Step 3: Implement.** `MintArgs.act: Option<String>` (`#[arg(long)]`, doc: "The agent
  doing the work, written as `act.sub`; history shows `<sub> via <act>`."). No name check at
  mint time (spec §8).
- [ ] **Step 4: Run** `cargo test -p mindmount-server --lib auth::dev` and
  `cargo test -p mindmount-server --bin mindmount-server` → PASS.
- [ ] **Step 5: Commit** `feat(server): token mint --act writes a signed act claim`.

---

### Task 2: The test harness runs on signed tokens

No product code changes. After this task no test sends `x-mindmount-principal`,
`x-mindmount-groups` or `x-mindmount-scope`, and no test talks open mode to a JWT server, so
Task 3 can remove the headers.

**Files:**
- Modify: `crates/mindmount-testkit/src/lib.rs`
- Modify: `crates/mindmount-server/tests/common/mod.rs`
- Modify: `crates/mindmount-mount/tests/common/mod.rs`
- Modify: `crates/mindmount-cli/tests/it/harness.rs`
- Modify: every caller of `spawn_jwt`/`Fs::jwt` (`git grep -n "spawn_jwt\|Fs::jwt" crates`)
- Modify: `crates/mindmount-server/tests/bench.rs` (uses `TestApp::spawn_open()`)
- Modify: `crates/mindmount-server/tests/it/client.rs`: `client(app)` (line 34) and
  `through()` (line 1216) build a root bearer client; the open-mode half of
  `the_client_opens_a_feed_and_gets_hello_with_each_auth_mode` (around line 1614) uses
  `spawn_open()`. The fake servers at lines 421 and 1692–1808 stay as they are.
- Modify: `crates/mindmount-server/tests/it/client_routes.rs` (`root()` at line 16 → root bearer
  client; its `Auth::open_as` user → `client_as`)
- Modify: hand-built open-mode requests in `tests/it/feed/connection.rs` (websocket),
  `tests/it/scopes.rs`, `tests/it/isolation.rs`, `tests/it/files_patch.rs`, `tests/openapi.rs`
- Modify: `tests/it/scopes.rs`: delete `open_mode_identities_lacking_the_scope_are_forbidden`
  (it would repeat `jwt_tokens_lacking_the_scope_are_forbidden`); `open_mode_without_identity_is_root`
  uses `spawn_open()`; the module doc drops "in open mode with identity headers".

**Interfaces:**
- Consumes: `TokenRequest.act` (Task 1).
- Produces (testkit):
  - `TestServer::spawn()`, `spawn_with(customize)`, `spawn_with_state(customize)`: JWT mode
    (issuer `mindmount-test-issuer`, audience `mindmount-test`, a fresh Ed25519 key from
    `generate_keypair()` per spawn; an Ed25519 key costs microseconds).
  - `TestServer::spawn_open() -> TestServer`: open mode, as `spawn()` is today.
  - `TestServer` holds `issuer: Option<Arc<JwtIssuer>>` and the public-key file guard
    `Option<Arc<RemovedOnDrop>>`, so the key file lives as long as any clone;
    `spawn_instance` copies both, so it works in JWT mode (drop its "Not for a server from
    `spawn_jwt`" note).
  - `TestServer::issuer(&self) -> &JwtIssuer` (panics "open-mode server has no issuer").
  - `TestServer::client() -> Client`: JWT mode, a bearer token `sub: root`, scope
    `ADMIN_SCOPES`; open mode, `Auth::open(tenant)`.
  - `TestServer::client_as(principal: &str, groups: &[&str]) -> Client`: `READ_WRITE_SCOPES`.
  - `TestServer::client_acting(principal: &str, act: &str) -> Client`: `READ_WRITE_SCOPES`
    and `act`.
  - `pub struct TokenSpec<'a> { pub subject: &'a str, pub scope: &'a str, pub groups: &'a [&'a str], pub paths: Option<&'a [&'a str]>, pub act: Option<&'a str> }`
    and `JwtIssuer::token_for(&self, tenant: &str, spec: &TokenSpec<'_>) -> String`. The
    existing `token`, `expired_token`, `token_expiring_in`, `admin_token` keep their
    signatures and call through it.
  - `TestServer::spawn_jwt` is removed.
- Produces (server tests): `TestApp::spawn()` JWT; `TestApp::spawn_open()`;
  `TestApp::issuer()`; `TestApp::spawn_jwt` removed. `Actor { app, principal: String, scope: String, act: Option<String>, bearer: Option<String> }`;
  `root()` = principal `root`, scope `ADMIN_SCOPES`; `user(p)` = `READ_WRITE_SCOPES`;
  builders `.scope(s)` and new `.act(name)`; `with_token(token)` sets `bearer`.
  `Actor::request` sends `Authorization: Bearer` (the given token, or one minted per call);
  on an open-mode `TestApp` it sends only the tenant header, and `user()` panics "open mode
  is root only".
- Produces (mount tests): `Harness::as_user(p)` uses `client_as`; new
  `Harness::second_mount_with(&self, client: Client) -> Harness`; `second_mount()` calls it
  with `self.server.client()`; `behind_proxy_with` builds a root bearer client.
- Produces (CLI tests): `Fs::open()` uses `TestServer::spawn_open()` (it runs the binary as
  root with `--tenant`). `Fs::jwt()` becomes `Fs::signed() -> Fs` over `TestServer::spawn()`
  (`Fs::spawn` is taken by the private helper that runs the binary);
  its callers mint with `fs.server.issuer()`.

- [ ] **Step 1: Implement the testkit and harness changes above.**
- [ ] **Step 2: Move the call sites** listed under Files to the new helpers.
- [ ] **Step 3: Check no test talks open mode to a JWT server or sends the removed headers:**
  `git grep -n "PRINCIPAL_HEADER\|GROUPS_HEADER\|SCOPE_HEADER\|open_as\|spawn_jwt" -- 'crates/*/tests' crates/mindmount-testkit`
  → no output; and every remaining `Auth::open(` in `crates/*/tests` points at a
  `spawn_open()` server or a fake server.
- [ ] **Step 4: Run, one at a time:** `cargo test -p mindmount-server --test it`;
  `cargo test -p mindmount-server --test openapi`; `cargo test -p mindmount-mount --test it`;
  `cargo test -p mindmount-cli --test it` → all pass. Then
  `cargo test -p mindmount-server --test bench --test query_plans --no-run` and
  `cargo test -p mindmount-mount --test write_memory --no-run` → build.
- [ ] **Step 5: Commit** `test(testkit): the harness acts through signed tokens; open mode only for root`.

---

### Task 3: Open mode is root only

**Files:**
- Modify: `src/auth/open.rs` (read only `x-mindmount-tenant`; its tests)
- Modify: `src/auth/mod.rs` (warning: `"AUTH MODE IS NONE: the API is fully open; every request runs as root"`; `Identity` doc drops "the identity headers"; `Caller::root()` doc: "Open mode: every scope and no path restriction")
- Modify: `crates/mindmount-proto/src/wire.rs` (remove `PRINCIPAL_HEADER`, `GROUPS_HEADER`, `SCOPE_HEADER`)
- Modify: `crates/mindmount-client/src/auth.rs`, `transport.rs`, `lib.rs` (remove `Auth::open_as`, `OpenIdentity.principal`, `OpenPrincipal` and its re-export; the transport sends only the tenant header; its test)

**Interfaces:**
- Produces: `OpenIdentity { tenant }`; `Auth::open(tenant)` the only open constructor.

This is a removal. The open-mode unit tests that stay (no headers → root in `default`;
`x-mindmount-tenant: acme` → root in `acme`; the bad-tenant table) already pass and guard it;
the headers being ignored is not tested by name, so the exact-name check in Step 2 stays
meaningful.

- [ ] **Step 1: Implement** the removals; delete `identity_headers_behave_like_claims`,
  `principal_without_scope_header_gets_read_and_write`,
  `groups_or_scope_without_a_principal_are_rejected`; keep the rest.
- [ ] **Step 2: Check the names are gone:**
  `git grep -n -i -E "x-mindmount-(principal|groups|scope)|(PRINCIPAL|GROUPS|SCOPE)_HEADER|open_as|OpenPrincipal" crates docker`
  → no output.
- [ ] **Step 3: Run, one at a time:** `cargo test -p mindmount-server --lib auth::open`;
  `cargo test -p mindmount-client --lib`; `cargo test -p mindmount-server --test it`;
  `cargo test -p mindmount-mount --test it`; `cargo test -p mindmount-cli --test it` → PASS.
- [ ] **Step 4: Commit** `feat(server)!: open mode is always root; the principal, groups and scope headers are removed`.

---

### Task 4: The name rule and the actor from `act`

**Files:**
- Modify: `src/auth/mod.rs` (`MAX_NAME_BYTES`, `name_rule_violation`, `Identity.actor`)
- Modify: `src/auth/jwt.rs` (`Claims.act`, checks in `authenticate`, tests)
- Modify: `src/auth/open.rs` (`actor: ROOT_PRINCIPAL.to_owned()`)
- Modify: `src/store/acl.rs` (use `crate::auth::MAX_NAME_BYTES`)
- Modify: `src/api/extract.rs` (`Tenant.actor`) and every `Tenant { … }` pattern without `..`
  (`git grep -n "Tenant {" crates/mindmount-server/src`: `api/admin.rs`, `batch.rs`,
  `browse.rs`, `feed.rs`, `history.rs`, `search.rs`, `extract.rs`) → add `..`
- Test: `crates/mindmount-server/tests/it/scopes.rs`

**Interfaces:**
- Produces: `pub const MAX_NAME_BYTES: usize = 512;` in `auth`;
  `pub(crate) fn name_rule_violation(name: &str) -> Option<&'static str>` (the fixed rule
  text, `"must be 1 to 512 bytes, with no control characters and no whitespace at either end"`,
  or `None`); `Identity { tenant_external_id, caller, actor: String, expires_at }`;
  `api::extract::Tenant { id, caller, actor: String }`.

- [ ] **Step 1: Write the failing unit tests.**
  - `auth/mod.rs` `name_rule_cases`: `"alice"`, `"claude-code"`, `"a b"`, a 512-byte name →
    `None`; `""`, `" alice"`, `"alice "`, `"\u{a0}alice"`, `"al\u{7}ice"`, `"al\nice"`, a
    513-byte name → `Some(_)`.
  - `auth/jwt.rs` (signs raw claims with `jsonwebtoken::encode` over a `serde_json::Value`
    with the test key pair, like the existing tests) `act_and_sub_claims_are_checked`, one
    token per claim: `sub: ""` → `401`, message starts `token has an invalid sub claim: `;
    `act: {"sub": " x"}` → starts `token has an invalid act claim: `;
    `act: "claude-code"` → starts `token has an invalid act claim: `; no message contains the
    bad value. Accepted: no `act` and `act: null` → `identity.actor == sub`;
    `act: {"sub": "claude-code", "act": {"sub": "x"}, "iss": "y"}` → `claude-code`;
    `act: {"sub": "alice"}` with `sub: alice` → `alice`.
  - `auth/jwt.rs` `refused_act_is_not_logged`: with `capture_logs_async`, refuse
    `act: {"sub": "secret-name\u{7}"}`; the captured text does not contain `secret-name`.
- [ ] **Step 2: Run** `cargo test -p mindmount-server --lib auth::` → fail.
- [ ] **Step 3: Implement.** `Claims.act: Option<serde_json::Value>` with `#[serde(default)]`
  (serde reads `null` as `None`, which is wanted). In `authenticate`, after the `tenant`
  check: `sub` through `name_rule_violation`; `act`: `None` → actor = `sub`;
  `Some(Value::Object(map))` whose `"sub"` is a `Value::String` passing the rule → that
  string; anything else → `AppError::unauthenticated(format!("token has an invalid act claim: {rule}"))`,
  `rule` being the name-rule text or `"act must be an object with a string sub"`.
  `Tenant::with_scope` copies `identity.actor` into `Tenant.actor`.
- [ ] **Step 4: Write the integration test** `act_never_changes_access` in `tests/it/scopes.rs`:
  as root write `/r/f.md`, then `app.restrict("/r", "alice")`; `app.user("alice").act("claude-code")`
  reads `/r/f.md` → 200; `app.user("bob").act("alice")` → 404, the same as `app.user("bob")`.
- [ ] **Step 5: Run** `cargo test -p mindmount-server --lib auth::`;
  `cargo test -p mindmount-server --test it -- scopes::`; then
  `cargo test -p mindmount-server --test it` (every harness token now passes the rule) → PASS.
- [ ] **Step 6: Commit** `feat(server): check sub and act by one name rule; the actor comes from act.sub`.

---

### Task 5: The context header goes

**Files:**
- Modify: `crates/mindmount-proto/src/wire.rs` (remove `CONTEXT_HEADER`)
- Modify: `src/api/headers.rs` (remove `request_context`); `src/api/extract.rs` (`Mutation`
  calls `RequestContext::new(&caller)`)
- Modify: `src/config.rs`: remove `MetadataLimits.context_header_max_bytes`, its default and
  env key, and "and the audit context header" in the doc comment. In
  `every_limits_env_key_sets_its_field`: remove the key (array length 34 → 33) and its
  assertion (`== 110`, in the middle of the test), and lower every later expected value by
  one (`max_inline_setting` 111 → 110, and so on to the last key).
- Modify: `src/openapi.rs` (remove `params::ContextHeader`) and every `params(…, ContextHeader)`
  in `src/api/{admin,tree_ops,files,batch,history,patch}.rs`
- Modify: `src/store/audit.rs` (`RequestContext::new` takes no context; `with_audit_fields`
  stores the fields alone; `AuditContext` removed)
- Modify: `src/store/history.rs` (`conceal_link_target` reads `LinkAuditFields` directly; its test)
- Test changes: `tests/it/audit.rs`, `tests/it/anchors.rs` (stored JSON without
  `"caller_context"`), `tests/it/files_write.rs`, `tests/it/history/mod.rs` (stop sending the
  header; drop assertions on it)

**Interfaces:**
- Produces: `RequestContext::new(caller: &Caller) -> RequestContext` with `context: None`
  (Task 6 adds the actor). `with_audit_fields(&self, fields: &impl AuditFields) -> AppResult<Self>`
  sets `context = Some(serde_json::to_value(fields)?)`.

- [ ] **Step 1: Update the tests first:** the `store/audit.rs` unit test asserts an ACL row's
  context is exactly the fields (no `caller_context` key); the `store/history.rs` link
  concealment test reads a context without `caller_context`.
- [ ] **Step 2: Run** `cargo test -p mindmount-server --lib -- store::audit store::history` → fail.
- [ ] **Step 3: Implement** the removals.
- [ ] **Step 4: Check the names are gone:**
  `git grep -n -i -E "x-mindmount-context|CONTEXT_HEADER|caller_context|context_header_max_bytes|ContextHeader" crates docker`
  → no output.
- [ ] **Step 5: Run, one at a time:** `cargo test -p mindmount-server --lib`;
  `cargo test -p mindmount-server --test openapi`;
  `cargo test -p mindmount-server --test it` → PASS.
- [ ] **Step 6: Commit** `feat(server)!: remove the context header; changes.context holds only an operation's own fields`.

---

### Task 6: Principal and actor in storage, the merge rule and idempotency keys

**Files:**
- Modify: `migrations/0001_init.sql` (`changes`: `principal TEXT NOT NULL,` then `actor TEXT NOT NULL,`)
- Modify: `migrations/0004_idempotency_keys.sql` (`actor` → `principal`)
- Modify: `AGENTS.md` (the migrations rule, in this commit, since this commit edits applied
  migrations): "Server schema changes: from the first release on, a new file in
  `migrations/` (`000N_description.sql`), and an applied migration is never edited. Before
  the first release, a change may edit an applied migration in place; it then states that
  dev databases must be recreated."
- Modify: `src/store/audit.rs`: `RequestContext { operation_id, principal, actor, context, idempotency_key }`;
  `record_change`; `INSERT_CHANGES_SQL` (`$3` principal, a new parameter for the actor);
  `REMEMBER_KEYS_SQL` and `CHANGES_AND_KEYS_SQL` share that numbering, so renumber them and
  the bind lists of `record_changes` and `record_changes_and_keys`, and update the
  parameter doc comments
- Modify: `src/api/extract.rs` (`Mutation` passes `tenant.actor`)
- Modify: `src/store/idempotency.rs`, `src/store/batch/{bulk,prefetch}.rs` (`principal`)
- Modify: `src/store/versions.rs` (`try_merge(…, principal: &str, actor: &str)`,
  `MergeItem { node, newest, principal, actor }`, `MERGE_SQL` `c.principal = $3 AND c.actor = $5`,
  `MERGE_MANY_SQL` unnests both; the SQL-text tests `the_merge_rule_names_every_condition`
  and `the_batch_merge_rule_names_every_condition` list both conditions)
- Modify: `src/store/{write,edit,anchors,acl,moves,links}.rs`, `src/store/batch/bulk.rs`
  (`principal` for `created_by`/`modified_by`/`granted_by`)
- Modify: `src/tenancy.rs` (`SYSTEM_ACTOR` → `SYSTEM_PRINCIPAL`)
- Modify: `src/store/settings.rs`, `src/api/admin.rs` (`put_settings` binds `actor` from
  `Tenant` and logs `principal` and `actor`)
- Modify: `src/store/history.rs`, `src/store/at.rs` (select `c.principal, c.actor`; row
  structs gain `principal`; until Task 7 the wire's `actor` field is filled from the row's
  `actor`)
- Modify: every test SQL naming the columns (`git grep -n "actor" -- 'crates/*/tests'`; known:
  `tests/bench.rs`, `tests/query_plans.rs`, `tests/it/feed/{endings,lines,rows,connection}.rs`,
  `tests/it/history/{access,random,mod}.rs`, `tests/it/schema.rs`, `tests/it/batch.rs`)
- Modify: `docker/playground/queries.sql` (`\set changes` shows `c.principal, c.actor`)
- Modify: `crates/mindmount-proto/src/types.rs` doc comment on the merge ("by the same principal and actor")
- Test: `tests/it/history/write.rs`, `tests/it/idempotency.rs`, `tests/it/scopes.rs`

**Interfaces:**
- Consumes: `Tenant.actor` (Task 4), `RequestContext::new(&caller)` (Task 5).
- Produces: `RequestContext::new(caller: &Caller, actor: &str) -> RequestContext`
  (`principal = caller.principal.clone()`); `changes.principal`, `changes.actor`;
  `idempotency_keys.principal`.

- [ ] **Step 1: Write the tests.**
  - `tests/it/history/write.rs`, beside `saves_by_one_actor_in_one_minute_merge`:
    `saves_by_another_actor_of_the_same_principal_do_not_merge` — history on for `/w`;
    `same_minute(&app).await`; saves of `/w/f.md` by `user("alice")`, then
    `user("alice").act("claude-code")`, then `user("alice")` (each with the previous ETag);
    `GET /v1/versions?path=/w/f.md` has 3 versions. (Fails today.)
  - `tests/it/scopes.rs` `act_tokens_record_the_principal_on_nodes`: `user("alice").act("claude-code")`
    writes `/n.md` → `stat` shows `modified_by == "alice"` and `created_by == "alice"`; root
    sets an ACL with an admin token carrying `act` (`app.root().act("claude-code")`) → the
    `acl_entries.granted_by` row (read on `app.owner_pool().await`, `WHERE tenant_id = $1`
    with `app.tenant_id().await`) is `root`. (Fails once the actor is stored, if a bind is
    missed — that is its job.)
  - `tests/it/scopes.rs` `open_mode_records_root_as_principal_and_actor`:
    `TestApp::spawn_open()`, `app.root().put_text("/o.md", "x")`, then
    `SELECT principal, actor FROM changes WHERE tenant_id = $1 AND path = '/o.md'` on
    `app.owner_pool().await` → `("root", "root")`. (Fails until the column exists.)
  - `tests/it/idempotency.rs` `a_retry_by_another_actor_of_the_principal_replays`: a PUT with
    key K by `user("alice")`, the same PUT with K by `user("alice").act("claude-code")` gets
    the first result (status and body). A guard: it passes before and after.
- [ ] **Step 2: Run** `cargo test -p mindmount-server --test it -- history::write:: scopes::` → the
  merge and open-mode tests fail.
- [ ] **Step 3: Rename first, then add.** Rename `RequestContext.actor` to `principal` and
  `MergeItem.actor` to `principal`, and build: the compiler lists every use, and each one
  stays `principal`. Only then add the new `actor` field, used by the change-row inserts and
  the merge rule alone. Then the migrations and SQL.
- [ ] **Step 4: Check:** `git grep -n "SYSTEM_ACTOR" crates` → no output;
  `git grep -n "actor" migrations` → one line, `0001_init.sql` `actor TEXT NOT NULL`.
- [ ] **Step 5: Run, one at a time:** `cargo test -p mindmount-server --lib`;
  `cargo test -p mindmount-server --test it`; `cargo test -p mindmount-server --test query_plans`
  (SQL changed); `cargo test -p mindmount-server --test bench --no-run` → PASS / builds.
- [ ] **Step 6: Commit** `feat(server)!: changes record principal and actor; saves merge only for the same principal and actor`.
  The commit body says dev databases must be recreated (`down -v`).

---

### Task 7: Principal and actor in the API and the CLI

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (`ChangeEntry`, `VersionEntry`: `principal: String`, `actor: String`; `PastEntry`: `principal: Option<String>`, `actor: Option<String>`; `PastEntry::folder`; doc comments)
- Modify: `crates/mindmount-proto/src/wire.rs` (`ChangesQuery.principal: Option<String>` beside `actor`; the query-string test covers both)
- Modify: `src/store/history.rs` (`ChangesFilter.principal`; `CHANGES_SQL` `($n::text IS NULL OR c.principal = $n)`, renumber; time-budget text `"the change log query ran out of its time budget; narrow it (since, until, principal, actor, op or path) and retry"`)
- Modify: `src/store/at.rs` (`VersionRow.principal`, `to_entry`)
- Modify: `src/api/history.rs` (pass `query.principal`; OpenAPI `params` gains `("principal" = Option<String>, Query)`)
- Modify: `crates/mindmount-client/src/endpoints/history.rs` (`changes` gains the two filters)
  and its callers: `crates/mindmount-mount/tests/it/group_commit.rs:715`,
  `crates/mindmount-server/tests/it/client.rs:80,168`, `crates/mindmount-cli/src/commands/history.rs`
- Modify: `crates/mindmount-cli/src/commands/history.rs` (`--principal`, `--actor`; `who`; output)
- Test: `crates/mindmount-server/tests/it/history/mod.rs`, CLI unit tests in `history.rs`

**Interfaces:**
- Consumes: `changes.principal`/`changes.actor` (Task 6).
- Produces: `fn who<'a>(principal: &'a str, actor: &str) -> Cow<'a, str>` in
  `crates/mindmount-cli/src/commands/history.rs`: `principal` when equal, else
  `"{principal} via {actor}"`; printed through `Escaped` as today.
  `Client::changes(&self, path: &FsPath, recursive: bool, limit: Option<usize>, principal: Option<&str>, actor: Option<&str>) -> Result<ChangesResponse>`.
  CLI `History { path, recursive, limit, #[arg(long)] principal: Option<String>, #[arg(long)] actor: Option<String> }`;
  `fn lists_changes(recursive: bool, principal: Option<&str>, actor: Option<&str>) -> bool`
  (true when any is set; versions are tried only when it is false).

- [ ] **Step 1: Write the failing tests.**
  - CLI unit `who_prints_one_name_or_principal_via_actor`: `who("alice", "alice") == "alice"`,
    `who("alice", "claude-code") == "alice via claude-code"`.
  - CLI unit: update `history_prints_time_actor_op_and_path_or_redacted` (add a row printed
    `ann via bot`) and the changes fixture in `history_commands_keep_their_json_contract`
    (`"principal": "ann", "actor": "ann"`).
  - CLI unit `a_filter_lists_the_change_log`: `lists_changes(false, None, Some("bot"))`,
    `lists_changes(false, Some("ann"), None)`, `lists_changes(true, None, None)` → true;
    `lists_changes(false, None, None)` → false.
  - Server `it` `changes_filter_by_principal_and_actor` in `tests/it/history/mod.rs` (the
    one home of the filter combinations): saves under `/q` by `user("alice")`,
    `user("alice").act("claude-code")`, `user("bob")`; `?recursive=true&principal=alice` → 2
    rows; `&actor=claude-code` → 1; `&principal=alice&actor=alice` → 1; every row has both
    fields.
  - `proto/wire.rs`: the `ChangesQuery` round trip includes `principal=ann`.
- [ ] **Step 2: Run** `cargo test -p mindmount-cli --bin mindmount` and
  `cargo test -p mindmount-server --test it -- history::changes_filter` → fail.
- [ ] **Step 3: Implement.** Help text: `--principal` "Only changes made under this principal
  (a filter lists the change log, also for a file)"; `--actor` "Only changes done by this
  actor (a filter lists the change log, also for a file)".
- [ ] **Step 4: Run, one at a time:** `cargo test -p mindmount-proto`;
  `cargo test -p mindmount-cli --bin mindmount`; `cargo test -p mindmount-cli --test it`;
  `cargo test -p mindmount-server --test it`; `cargo test -p mindmount-server --test openapi`;
  `cargo test -p mindmount-server --test query_plans`; `cargo test -p mindmount-mount --test it`
  → PASS.
- [ ] **Step 5: Commit** `feat(api)!: change log and versions name the principal and the actor; history --principal and --actor`.

---

### Task 8: The use case through two mounts

**Files:**
- Create: `crates/mindmount-mount/tests/it/who_did_what.rs`
- Modify: `crates/mindmount-mount/tests/it/main.rs` (`mod who_did_what;`)

**Interfaces:**
- Consumes: `Harness::as_user`, `Harness::second_mount_with`, `TestServer::client_acting`
  (Task 2), `Client::changes(…, principal, actor)` (Task 7),
  `TestServer::anchor(path, Some(HistorySetting::On))`, `Harness::write_file`, `Harness::settle`.

- [ ] **Step 1: Write the test** `two_tokens_of_one_principal_show_both_names`:
  `let a = Harness::as_user("alice").await;` (the tenant's root grants `tenant:*` read and
  write, so no ACL is needed); `a.server.anchor("/work", Some(HistorySetting::On)).await`;
  `let b = a.second_mount_with(a.server.client_acting("alice", "claude-code"));`
  `a.write_file("/work/a.md", b"a")`, `a.settle()`; `b.write_file("/work/b.md", b"b")`,
  `b.settle()`. With `a.server.client()`: `changes(/work, true, None, None, None)` has `a.md`
  with principal `alice` and actor `alice`, and `b.md` with principal `alice` and actor
  `claude-code`; `changes(/work, true, None, None, Some("claude-code"))` → only `b.md` rows.
  (Filter combinations belong to Task 7's server test.)
- [ ] **Step 2: Run** `cargo test -p mindmount-mount --test it -- who_did_what::` → PASS
  (the code exists; a failure means an earlier task is wrong — fix it there).
- [ ] **Step 3: Run** `cargo test -p mindmount-mount --test it` → PASS.
- [ ] **Step 4: Commit** `test(mount): two mounts with two tokens of one principal record both names`.

---

### Task 9: Docs, glossary and playground

**Files:**
- Modify: `docs/glossary.md`, `docs/guide/authentication.md`, `docs/guide/file-history.md`,
  `docs/guide/api.md`, `docs/guide/concepts.md`, `docs/guide/cli.md`,
  `docs/guide/tutorial-two-agents.md`, `README.md`,
  `docs/specs/2026-10-23-mindmount-server-design.md`,
  `docker/playground/scripts/mint-token.sh`, `docker/playground/README.md`

- [ ] **Step 1: Glossary first.** Add **Principal**: "an identity that permissions are granted
  to: a user, a group, or everyone in the tenant (ACL entries name one). A request's
  principal is the token's `sub` (`root` in open mode); the audit log records it on every
  change." Rewrite **Actor**: "who did the work of a change: the token's `act.sub` (a signed
  claim the token issuer sets), else the principal. It never grants or limits anything."
  **Caller**: "… It comes from the JWT; in open mode it is always root." **Open mode**: "…
  The tenant comes from the `x-mindmount-tenant` header; every request runs as root (an
  admin that ACLs do not limit)." **Version**: "saves by one principal and actor in one
  minute merge". Remove "principal" from the opening industry-terms list.
- [ ] **Step 2: Authentication guide.** A section "Who did what": the claim shape
  (`"act": {"sub": "claude-code"}`); only `act.sub` is read; `act: null` is the same as no
  `act`; the name rule and the two 401 messages; the promise in these words: "The log says
  whom the token was made for, not which program used it." and one paragraph on one
  credential per agent (its own mount, token file or sandbox; two agents sharing a token
  look the same); the two issuer patterns (platform; organisation) from the spec's "Use
  case"; one line on why there is no client-sent label; `token mint --act claude-code` in the
  development tokens block. The open-mode bullet: only `x-mindmount-tenant`; every request
  runs as root.
- [ ] **Step 3: The other guides.** File history: the merge sentence says "by the same
  principal and actor"; `mindmount history` shows `alice via claude-code`; a filter lists the
  change log (`mindmount history -r / --actor claude-code`). Concepts and API: `since`,
  `until`, `principal`, `actor`, `op`. CLI guide: the two flags and the who-column. Tutorial
  line 66: "The principal of each change is the `sub` of the token that made it…; a token
  minted with `--act` adds the actor, shown as `<sub> via <agent>`." `README.md` line 86: in
  open mode every request runs as root.
- [ ] **Step 4: Server design spec.** The open-mode bullet (lines 183–185), the `changes`
  table (lines 419–420: `principal`, `actor`; drop "from X-Mindmount-Context"), the
  `X-Mindmount-Context` bullet (line 538: remove), the stat `at` and versions rows (lines
  560, 582: "principal, actor"), the `/v1/changes` row (filters `principal=&actor=`), and the
  merge rule (line 1062).
- [ ] **Step 5: Playground.** `mint-token.sh`: `token_file="/tokens/${PLAYGROUND_TOKEN_NAME:-$user}.jwt"`
  and its echo line; the usage comment lists `--act` and `PLAYGROUND_TOKEN_NAME`. README:
  the use case in five commands (mint `alice`; mint `alice` with
  `-e PLAYGROUND_TOKEN_NAME=claude` and `--act claude-code`; `mount.sh alice`;
  `mount.sh claude`; `as.sh admin history -r / --actor claude-code`), and one line that a
  playground made before this change needs
  `docker compose -f docker/playground/docker-compose.yaml down -v`.
- [ ] **Step 6: Check the exact old names in code and living docs:**
  `git grep -n -i -E "x-mindmount-(principal|groups|scope|context)|caller_context|context_header_max_bytes|(PRINCIPAL|GROUPS|SCOPE|CONTEXT)_HEADER" -- crates docker README.md docs/guide docs/glossary.md docs/specs/2026-10-23-mindmount-server-design.md docs/specs/2026-10-24-mindmount-mount-design.md`
  → no output. Dated plans and review specs are a record; leave them.
- [ ] **Step 7: Commit** `docs(guide): principal and actor, the act claim, open mode as root`.

---

### Task 10: Whole-branch verification

- [ ] **Step 1:** `cargo fmt --all --check` → no output.
- [ ] **Step 2:** `cargo clippy --all-targets -- -D warnings` → no warnings (on Linux this
  covers the mount adapter and runner).
- [ ] **Step 3:** the CLI dependency check from `AGENTS.md` → exits 0.
- [ ] **Step 4:** `cargo test --workspace` in the background; wait for its notice → all pass.
  Record the counts for the PR.
- [ ] **Step 5:** `cargo test -p mindmount-server --test query_plans` → pass.
- [ ] **Step 6:** No docker mount-e2e run: no kernel path changed and the e2e stack stays in
  open mode (spec, decision 13). The PR says so.
- [ ] **Step 7:** The PR says once that dev databases (main stack, playground) must be
  recreated with `down -v`, because `0001` and `0004` changed in place.
