# Who did what: design

**Status:** designed on 2026-11-19 by the tech lead with the owner proxy, from the scope the
owner agreed on 2026-11-19 in a grilling session (internal initiative note, nine decisions,
taken as given here). The owner asked to go from this spec straight to the plan, without
waiting for his review of it; his review comes on the issue and the PR. Code facts are from
`main` at `5c1cbdf`.

## Goal

Every change names two things:

- the **principal**: the identity whose permissions applied, the token's `sub`;
- the **actor**: who did the work. With no delegation the actor is the principal. With a
  signed `act` claim (RFC 8693 shape, `{"sub": "claude-code"}`) the actor is `act.sub`.

History then reads `alice via claude-code` when the two differ, and `alice` when they match.

The promise, stated here and in the authentication guide: **the log says whom the token was
made for, not which program used it.** The server never sees the calling program; it sees a
token. Keeping that token where only one agent can read it (its own mount, its own token
file, a sandbox) is what makes the name mean "this agent". If two agents share one token, the
log cannot tell them apart. An `act` claim never grants or limits anything.

## Why

- Today a change row holds one name, the token's `sub`. An employee's token used by an agent
  and by the employee looks the same in the log, and file history merges their saves made in
  the same minute into one version.
- An organisation that issues one token per employee, or a platform that issues one per run,
  cannot tell its agents apart in the log.
- A signed `act` claim is the common practice: RFC 8693 puts the subject in `sub` and the
  current actor in `act`; AWS CloudTrail (`sourceIdentity` and the role session), GCP audit
  logs (`principalEmail` and `serviceAccountDelegationInfo`) and Entra record both names too.
  Agent-specific drafts (on-behalf-of for AI agents, AAuth, attenuating agent tokens) are
  early and not used here.
- A name sent by the client, such as a header, can be set by anyone and would sit in the log
  looking like evidence. So there is none, and the free-form context header that exists today
  goes for the same reason.

This renames API fields and removes two request surfaces, which is free only before the first
release.

## Use case

Alice has two tokens, both signed by the tenant's issuer: one with `sub: alice`, one with
`sub: alice` and `act: {"sub": "claude-code"}`. She mounts the first at `/mnt/alice` and the
second at `/mnt/claude`, where Claude Code works. History shows `/work/a.md` as `alice` and
`/work/b.md` as `alice via claude-code`; `mindmount history -r / --actor claude-code` lists
everything the agent did. Both tokens carry Alice's permissions; the second one is not
narrower because of `act`.

Issuer patterns the guide describes:

- **Platform:** `sub` = the agent, `groups` = its role; `act` may name the run or the
  responsible service.
- **Organisation:** `sub` = the employee, narrower `paths`, `act` = the agent.

## Done when

- One mount core test follows the use case: two in-process mounts over one server, one per
  token, save `/work/a.md` and `/work/b.md`; then one more save of the same file from each
  mount in the same minute. The change log shows `alice`/`alice` and `alice`/`claude-code`,
  the `actor` filter returns only the agent's rows, and the two same-minute saves are two
  versions.
- A server test refuses, with `401` and a message that names the claim and the rule (never
  its value): an `act` of the wrong shape, a bad `act.sub`, and a bad `sub`.
- A server test shows open mode recording `root` as principal and actor.
- A CLI unit test prints `alice via claude-code` and `alice`.
- No `x-mindmount-principal`, `x-mindmount-groups`, `x-mindmount-scope` or
  `x-mindmount-context` is left in code, tests, OpenAPI or docs (exact names checked).

## Context (main, 5c1cbdf)

- **Authentication.** `auth/jwt.rs` decodes a serde `Claims` struct (`sub`, `exp`, `tenant`,
  `groups`, `scope`, `paths`); a type mismatch in any claim fails the decode and answers the
  generic `401 invalid or expired token`. `tenant` and `paths` are checked after the decode
  and refused with `token has an invalid tenant claim` / `… paths claim`. `sub` has no check.
  `auth/open.rs` (open mode, `auth.mode = "none"`) takes the tenant from
  `x-mindmount-tenant` and, optionally, a principal, groups and scope from
  `x-mindmount-principal`, `x-mindmount-groups` and `x-mindmount-scope`; with no principal
  the request runs as root (`Caller::root()`).
- **The caller.** `auth::Identity { tenant_external_id, caller, expires_at }`;
  `auth::Caller { principal, groups, scopes, paths }`. `Caller` derives `Hash`/`Eq`: the
  change feed groups subscriptions by equal callers and builds lines once per group
  (`feed/hub.rs`, `feed/lines.rs`). The `Tenant` extractor (`api/extract.rs`) hands
  handlers `{ id, caller }`; `Mutation` builds a `store::operation::Operation { tenant,
  caller, ctx }`, where `ctx` is `store::audit::RequestContext { operation_id, actor,
  context, idempotency_key }` and `actor` is `caller.principal`.
- **The context header.** `api/headers.rs::request_context` reads `x-mindmount-context`
  (base64 JSON, `limits.metadata.context_header_max_bytes`, 1 KiB) into
  `RequestContext.context`. `with_audit_fields` nests it as `caller_context` beside an
  operation's own fields in `changes.context`. The OpenAPI document lists it as the shared
  `ContextHeader` parameter (`openapi.rs`). No client of ours sends it, and the guide never
  described it.
- **Storage.** `0001_init.sql`: `changes.actor TEXT NOT NULL`, `changes.context JSONB`;
  `nodes.created_by`, `nodes.modified_by`, `acl_entries.granted_by` hold the principal.
  `0004_idempotency_keys.sql`: `idempotency_keys.actor TEXT NOT NULL`; a stored result
  answers a retry only when key, actor, operation and paths all match
  (`store/idempotency.rs`, `store/batch/bulk.rs`). Migrations `0005`–`0011` never name
  `changes.actor` or `idempotency_keys.actor` (the feed's definer function in `0010`/`0011`
  reads only routing columns of `changes`).
- **Writers of `actor`.** `store/audit.rs` (`record_change`, `INSERT_CHANGES_SQL`,
  `REMEMBER_KEYS_SQL`), `store/idempotency.rs`, `store/batch/{bulk,prefetch}.rs`. Server-made
  rows (`tenancy.rs`) use `SYSTEM_ACTOR = "system"`.
- **The merge rule.** `store/versions.rs`: `MERGE_SQL` and `MERGE_MANY_SQL` merge a save into
  the newest version when a save started it, by the same `c.actor`, in the same minute.
- **Readers.** `store/history.rs` (`CHANGES_SQL` with `($8::text IS NULL OR c.actor = $8)`,
  `VERSIONS_SQL`), `store/at.rs` (`FILE_AT_SQL` and the folder view). No index covers
  `changes.actor`; the change-log query runs under the search time budget, and its error
  text tells the caller to narrow by "since, until, actor, op or path".
- **Wire.** `proto/api.rs`: `ChangeEntry.actor`, `VersionEntry.actor`,
  `PastEntry.actor: Option<String>`. `proto/wire.rs`: `ChangesQuery.actor`, and the
  `PRINCIPAL_HEADER`, `GROUPS_HEADER`, `SCOPE_HEADER`, `CONTEXT_HEADER` constants.
- **Clients.** `mindmount-client`: `Auth::open_as` / `OpenIdentity.principal` /
  `OpenPrincipal` send the principal and groups headers; `Client::changes` sends no `actor`.
  The CLI's `history` lists a file's versions or a folder's change log, printing one
  who-column (`version.actor`, `change.actor`), with no filter flags.
- **Token command.** `mindmount-server token mint` (`bin/mindmount-server/token.rs`,
  `auth/dev.rs::TokenRequest`) takes `--sub`, `--groups`, `--scope`, `--paths`, `--ttl`.
- **Tests.** About 155 server `it` call sites act as a named user through `app.user(p)` and
  `.scope(s)` (open-mode headers in `tests/common/mod.rs::Actor`); mount core tests use
  `Harness::as_user` → `TestServer::client_as` → `Auth::open_as`. `TestServer::spawn_jwt`
  and `JwtIssuer` exist and some tests use them. The docker mount-e2e and mount-bench stacks
  run in open mode and send only the tenant header.
- **ACL entry names** are limited to 512 bytes (`store/acl.rs::MAX_PRINCIPAL_ID_BYTES`,
  part of the entries' primary key).

## Decisions

### Owner decisions (2026-11-19)

1. **Source:** only a signed `act` claim. No client-sent label: it would sit in the log
   looking like evidence and prove nothing.
2. **Model:** two fields, `principal` and `actor`, both always set. No display column: the
   CLI prints `alice via claude-code` when they differ and one name when they match.
3. **What the server reads:** only `act.sub`. Nested `act` values and other fields inside
   `act` are ignored and not stored. An `act.sub` equal to `sub` is allowed.
4. **Bad claim:** a validly signed token with a bad `sub` or `act.sub` is refused with `401`
   and a message that names the claim and the rule, never its value (as for `tenant` and
   `paths` today). A name must not be empty, must not start or end with a space, must hold
   no control characters and must be at most 512 bytes (the size of an ACL entry name).
   `sub` gets the same rule. Groups are not stored here and stay as they are.
5. **Storage:** `changes` gets `principal` (the old `actor`) and a new `actor`, both
   `NOT NULL`. `idempotency_keys.actor` becomes `principal`. File history merges saves only
   when principal, actor and minute are all the same. `nodes.created_by`,
   `nodes.modified_by` and `acl_entries.granted_by` stay as they are (they hold the
   principal): stat is the hot path, and the log is the record of who did it.
6. **API and CLI:** `ChangeEntry` and the history filter get `principal` and `actor`; the CLI
   gets `--principal` and `--actor`. A clean break, no aliases.
7. **Open mode:** the principal, groups and scope headers are removed. Open mode is always
   `root`, with `root` as principal and actor; the tenant header stays. The tests that act
   as named users move to signed tokens.
8. **Context header:** `x-mindmount-context` is removed, with its size limit, its OpenAPI
   parameter and the `caller_context` nesting in `changes.context`. The `context` column
   stays for the fields operations write themselves. Task context, if a product case
   appears, belongs in a signed claim.
9. **Making a token:** `mindmount-server token mint` gets `--act`, so the use case can be
   followed by hand.

The schema change is made in place in `0001_init.sql` and `0004_idempotency_keys.sql`, and
the migrations rule in `AGENTS.md` is reworded to apply from the first release (a default
from the scope session; the owner can ask for a new migration instead).

### Design session (owner proxy, 2026-11-19)

10. **Tests act through signed tokens.** The test harness runs in JWT mode by default:
    `TestServer` and `TestApp` make a signing key at spawn; `root()` mints `sub: root` with
    every scope, `user(p)` mints `fs:read fs:write`, `.scope(s)` changes the minted scope,
    and a new `.act(name)` adds the claim. Call sites barely change. Open mode keeps a few
    tests of its own. Rejected: switching each test to `spawn_jwt` by hand (touches every
    call site, two harness styles), and a test-only header authenticator (a second auth path
    the product does not have).
11. **A wrong-shaped `act` is refused.** Any `act` that is present and is not an object
    with a string `sub` passing the name rule is refused with `401` naming the claim;
    `act: null` included. A malformed `act` never falls back to the principal: the log
    would say `alice` for a token whose issuer meant `alice via X`.
12. **Filters select the change log.** `--principal` and `--actor` on `mindmount history`
    always list the change log (`GET /v1/changes`), also for a file path; `GET /v1/versions`
    gets no filter. `VersionEntry` and `PastEntry` carry `principal` and `actor` too, and
    the CLI prints one who-column for versions and changes alike.
13. **Where the use case is tested.** A mount core `it` test (two in-process mounts), two
    short server `it` tests and a CLI unit test (see "Done when"). The docker e2e stacks
    stay in open mode: this work changes no kernel path, the mount only sends its token.
14. **The actor travels beside the caller, not in it** (tech lead's call, approved by the
    proxy). `Caller` stays what permissions and the feed's grouping use, so "`act` never
    grants or limits anything" holds by construction, and feed groups do not split per
    agent.

## Approaches

The owner decisions fix the shape; the one build choice was where the actor lives inside the
server.

- **`actor` as a field of `Caller`.** One struct to pass. But `Caller` is the permission
  identity and the feed's grouping key: two tokens that differ only in `act` would form two
  feed groups and build every line twice, and any code that checks access would hold a field
  it must never read.
- **`actor` beside `Caller` (chosen).** `Identity`, the `Tenant` extractor and
  `RequestContext` carry it next to the caller. Nothing that decides access can see it.

## Design

### 1. The name rule and the token

One function in `auth` checks a name: not empty, no leading or trailing space (`trim() ==
self`, as `is_valid_tenant_id` does), no control character (`char::is_control`), at most
`MAX_NAME_BYTES` bytes. `MAX_NAME_BYTES` is the one 512-byte constant: the ACL entry limit
(`store/acl.rs::MAX_PRINCIPAL_ID_BYTES`) becomes a use of it, so the two cannot drift. The
ACL entry check itself does not change (its other rules stay as they are).

`Claims` gains `act: Option<serde_json::Value>` (`#[serde(default)]`), so a wrong type in
`act` reaches the check and is not swallowed by the decoder. After the decode, in
`JwtAuthenticator::authenticate`, next to the `tenant` and `paths` checks:

- `sub` fails the name rule → `401 token has an invalid sub claim: <rule>`.
- `act` absent → actor = `sub`.
- `act` present and an object whose `sub` is a string passing the name rule → actor =
  `act.sub`. Every other key in `act` (a nested `act` too) is ignored and stored nowhere.
- Any other `act` (null, a string, a number, an array, an object without `sub`, a non-string
  `sub`, a `sub` failing the rule) → `401 token has an invalid act claim: <rule>`.

`<rule>` is fixed text, for example "act must be an object with a string sub" or "sub must
be 1 to 512 bytes, with no control characters and no space at either end". The message never
contains the claim's value; the debug log line for a refusal does not either.

`Identity` gains `actor: String`. `Caller` does not change. Groups are not touched.

### 2. Open mode

`OpenAuthenticator` reads only `x-mindmount-tenant` (default `default`, same checks as
today). Every request is `Caller::root()` with actor `root`. The `PRINCIPAL_HEADER`,
`GROUPS_HEADER` and `SCOPE_HEADER` constants and their tests go. A request that still sends
one of those headers is served as root: unknown headers are ignored like any other. The
start-up warning keeps saying the API is fully open and every request runs as root.

`mindmount-client` loses `Auth::open_as`, `OpenIdentity.principal` and `OpenPrincipal`;
`Auth::open(tenant)` is the only open-mode constructor, and the transport sends only the
tenant header.

### 3. The context header goes

`CONTEXT_HEADER`, `api/headers.rs::request_context`'s header read,
`limits.metadata.context_header_max_bytes` (field, default, env key, the config test's key
list), the OpenAPI `ContextHeader` parameter and every `params(…, ContextHeader)` use, and
`AuditContext.caller_context` all go. `RequestContext` loses its caller context: an
operation's `changes.context` holds its own audit fields (`with_audit_fields`) or `NULL`.
`json_header` stays (the metadata header uses it).

### 4. Carrying the actor

- `auth::Identity { tenant_external_id, caller, actor, expires_at }`.
- The `Tenant` extractor's result gains `actor`; `Mutation` passes it into
  `RequestContext::new(caller, actor)`.
- `RequestContext { operation_id, principal, actor, idempotency_key }`: `principal` from
  `caller.principal`, `actor` from the identity. Every `op.ctx.actor` that today means "the
  principal" (merge items, idempotency checks, `created_by`/`modified_by`/`granted_by`
  binds) is renamed to what it is: `principal` for nodes, ACL entries and idempotency keys;
  both for change rows and the merge rule.
- Server-made rows (`tenancy.rs`) write `system` as principal and actor; `SYSTEM_ACTOR` is
  renamed `SYSTEM_PRINCIPAL` and used for both.
- The feed websocket authenticates like any request; it needs no actor (it writes nothing).

### 5. Storage (in place)

`0001_init.sql`, table `changes`:

```sql
    principal        TEXT NOT NULL,
    actor            TEXT NOT NULL,
    context          JSONB,
```

replacing `actor TEXT NOT NULL`. `0004_idempotency_keys.sql`: `actor` → `principal`, with
its comment. No index is added: no index covers `changes.actor` today, and the change-log
query stays under its time budget.

Every statement that names the columns follows: `record_change`, `INSERT_CHANGES_SQL`,
`REMEMBER_KEYS_SQL`, the idempotency upsert and lookup in `store/idempotency.rs`,
`store/batch/prefetch.rs`, `CHANGES_SQL`, `VERSIONS_SQL`, `FILE_AT_SQL` and the folder view
in `store/at.rs`, the bench seeding SQL in `tests/bench.rs`, and the playground's
`queries.sql` (`\set changes` shows both columns).

**The merge rule** (`MERGE_SQL`, `MERGE_MANY_SQL`, `try_merge`, `MergeItem`): a save merges
only when the version's start change has the same principal **and** the same actor, in the
same minute. Alice and Alice-via-agent saving one file in one minute make two versions.

**Idempotency keys** match on principal, key, operation and paths (owner decision 5): the
same key reused by two agents of one principal replays the first result, as the same key
reused by one agent does today.

Editing applied migrations means a database made before this change fails `migrate` (sqlx
refuses a changed checksum). Nothing is released or deployed, so the fix is to recreate dev
databases (`docker compose down -v` for the main stack and the playground). No compatibility
check is added. The PR and the playground README (where it gives start-up steps) say so once.

`AGENTS.md` "Server schema changes are new files in `migrations/`; never edit an applied
migration" becomes: from the first release on, schema changes are new files in
`migrations/` and applied migrations are never edited; before it, a change may edit them in
place.

### 6. API

- `ChangeEntry`: `principal: String`, `actor: String` (replacing `actor`).
- `VersionEntry`: `principal: String`, `actor: String` (the start change's).
- `PastEntry`: `principal: Option<String>`, `actor: Option<String>` (`None` for a folder).
- `ChangesQuery` and `GET /v1/changes`: `principal` and `actor` filters, both optional,
  exact match, combinable with each other and the others. `CHANGES_SQL` gets
  `($n::text IS NULL OR c.principal = $n)` beside the actor condition. The time-budget error
  text becomes "narrow it (since, until, principal, actor, op or path)".
- OpenAPI follows from the types and the `params(...)` of the changes route; the
  `x-mindmount-context` parameter disappears from every operation.
- No alias: a client sending `actor=` as a filter gets the new meaning (the actor), and a
  reader of `actor` in a response gets the actor. Our own clients change in this work.

### 7. CLI

- One helper formats who did it: `alice` when principal == actor, else
  `alice via claude-code`. `history` uses it in the who-column for versions and changes
  (both still one tab-separated column). `--json` output prints the API fields as they are.
- `mindmount history <path> [--principal NAME] [--actor NAME]`: either flag lists the change
  log (`GET /v1/changes`) for the path, also a file path; `-r` still makes it recursive. The
  help text says that a filter shows the change log, not versions. `Client::changes` takes
  the two filters.
- `mindmount history show --at` prints nothing about who today (kind, size, name) and does
  not change.

### 8. The token command and the playground

`mindmount-server token mint --act NAME` adds `"act": {"sub": NAME}` (`TokenRequest.act:
Option<String>`); without it, no `act` key is written. The name is not checked when minting:
the server's check is the one that counts, and a test may want a bad one. The playground's
`mint-token.sh` already passes extra flags through; its usage comment lists `--act`.

### 9. Tests

- **Harness** (`mindmount-testkit`, `mindmount-server/tests/common`, mount
  `tests/common`): JWT mode by default with one signing key per `TestServer` (decision 10).
  `TestApp::root()`, `user(p)`, `.scope(s)`, `.act(name)`, `TestServer::client()` and
  `client_as(p, groups)` mint tokens and send them as bearer tokens; `Actor` has one path, a
  bearer token. Tests that called `spawn_jwt` use the default spawn. A spawn helper for open
  mode stays for the open-mode tests.
- **New:** the mount core use-case test; the server `401` table test (wrong-shaped `act`,
  bad `act.sub`, bad `sub`; each message names the claim, none contains the value); the open
  mode test (principal and actor `root`); the
  merge-rule test (same principal, other actor → two versions) beside the existing merge
  tests; the `principal`/`actor` filter test on `/v1/changes`; unit tests for the name rule
  and the CLI formatter; the token command's `--act` parse test.
- **Changed:** tests asserting `actor` in responses or rows assert both fields; open-mode
  header tests in `auth/open.rs` go; the `caller_context` tests in `store/audit.rs` and
  `store/history.rs` go; the config key-list test drops `context_header_max_bytes`.
- `query_plans` runs because SQL changes.

### 10. Docs

- **Authentication guide:** the `act` claim (shape, only `act.sub` read, the name rule and
  the 401s), the promise ("the log says whom the token was made for, not which program used
  it"; one credential per agent), the two issuer patterns, why there is no client label,
  `token mint --act`, and open mode as always root with only the tenant header.
- **File history guide:** the merge rule names principal and actor; history output shows
  `alice via claude-code`; the filters show the change log.
- **API guide and concepts:** the `principal`/`actor` fields and filters.
- **CLI guide:** `--principal`, `--actor`, and the who-column.
- **Tutorial "two agents":** "The actor of each change is the `sub` …" becomes principal and
  actor, with one line on `--act`.
- **Glossary:** **Principal** (the token's `sub`, whose permissions applied) and **Actor**
  (who did the work: `act.sub`, else the principal) are added or rewritten; **Caller** ("from
  the JWT; in open mode always root") and **Open mode** (always root, only the tenant
  header) change because their meaning changes. The glossary's opening list of industry terms
  drops "principal", since it is now defined.
- **Server design spec** (`docs/specs/2026-10-23-mindmount-server-design.md`): the open-mode
  headers, the `changes` table, `X-Mindmount-Context`, the `/v1/changes` filters and the
  merge rule follow this design.
- **AGENTS.md:** the migrations rule (section 5).

## Error handling

| Case | Answer |
|---|---|
| `sub` empty, padded, with a control character, or over 512 bytes | `401 unauthenticated`, "token has an invalid sub claim: …" |
| `act` present and not an object with a valid string `sub` (null included) | `401 unauthenticated`, "token has an invalid act claim: …" |
| `act.sub` equal to `sub` | accepted; principal and actor are equal |
| Open mode request with the removed headers | served as root; the headers are ignored |
| `x-mindmount-context` sent | ignored like any unknown header |
| A database made before this change | `migrate` fails on the changed checksum; recreate it |

Every `401` carries `WWW-Authenticate: Bearer`, as today, and goes through the concealment
middleware like any refused token.

## Out of scope

- **Delegation:** a user deriving a narrower token for one agent. The server only verifies
  tokens; the owner of the private key issues them and manages users and scopes. A server
  that manages users and mints delegated tokens is a possible later EE or cloud feature.
- A client-sent label for the shared-token case.
- Logging reads or refused requests.
- A client or session name next to the actor (a second nullable column later, if asked for).
- `nodes.created_by`, `nodes.modified_by`, `acl_entries.granted_by`: they keep the principal.
- A filter on `GET /v1/versions` (additive later if asked for).
- A docker e2e test with JWT mounts.

## Left to the plan

- The order of the work so every commit builds: the harness move to tokens first (it does not
  depend on the removals), then the name rule and `act`, the storage and API rename, the
  removals, the CLI, the docs.
- How `TestServer` holds its signing key (generated per spawn, or one fixed test key in the
  testkit if generating costs anything visible).
- Exact `<rule>` texts.
