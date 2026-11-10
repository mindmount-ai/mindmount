# Acting agent claim: design

**Status:** draft, 2026-11-10, awaiting review.
**Work items:** `A1` (see `2026-11-10-v0.1-roadmap.md`).
**Depends on:** `M0`.

## Problem

Identity in agent-fs is neutral: the token issuer decides what `sub` means. A platform that
embeds agent-fs may make each agent its own `sub`. An organisation whose employees run agents
usually makes the employee the `sub`, so that the agent inherits the employee's folders. In the
second case the audit log says `alice` for every change, whether Alice or her coding agent made
it. The release gate "Attribution" (roadmap, `G1`) asks that every change name a principal "and
an acting agent when the token has `act`".

Today the server has no way to carry this:

- `crates/agent-fs-server/src/auth/jwt.rs`: `struct Claims` reads `sub`, `tenant`, `groups`,
  `scope` and `paths`. Every other claim is dropped.
- `store/audit.rs`: `RequestContext` holds `actor` (the principal) and `context`. `context`
  comes from the unsigned `x-agent-fs-context` header (`CONTEXT_HEADER` in
  `crates/agent-fs-proto/src/wire.rs`, read by `api/headers.rs` `fn request_context`). Any caller
  can write anything there, so it cannot be trusted to say who acted.
- `migrations/0001_init.sql`: the `changes` table has `actor TEXT NOT NULL` and
  `context JSONB`, nothing for an acting agent.
- `store/history.rs`: `CHANGES_SQL` filters on `c.actor` only; `ChangeEntry` has no agent.

## Goals

- A token may carry a signed `act` claim. Every audit row written under that token records it.
- History shows it (API, client, CLI `via ...`) and can be filtered by it.
- `act` never changes what a caller may do. Permissions use `sub`, `groups`, `scope` and `paths`
  exactly as today.
- Roadmap gate "Attribution" holds: a change names its principal, and its acting agent when the
  token had `act`.

## Non-goals

- Authorization by agent. No ACL, scope or path rule reads `act`.
- Delegation chains. RFC 8693 lets `act` nest; agent-fs reads the outermost object only.
- Changing `nodes.created_by` and `nodes.modified_by`; they stay principals. The audit log is
  the record of who acted.
- Client or mount options that send the claim. The token carries it; the mount and CLI already
  forward the token unchanged.
- Verifying that the agent exists anywhere. The issuer vouches for the claim by signing it.

## Design

### The claim

`act` follows the shape of the RFC 8693 actor claim: a JSON object whose `sub` identifies the
acting party.

```json
{ "sub": "alice", "tenant": "acme", "scope": "fs:read fs:write",
  "act": { "sub": "claude-code", "client": "alice-mbp" } }
```

| Key | Type | Meaning |
|---|---|---|
| `sub` | string, required | The agent's name. |
| `client` | string, optional | Where it runs (a machine, a sandbox). |
| `run` | string, optional | One run or session, for platforms that start many. |
| `responsible_user` | string, optional | The human behind the agent, for platforms whose `sub` is the agent. |

Rules, and why:

- Each value is a non-empty string of at most 128 bytes without control characters. The raw `act`
  value is at most 1,024 bytes serialized (constant `MAX_ACT_BYTES`). It is copied into every
  audit row, so it must stay small; the limit also bounds what an issuer bug can write.
- Other keys inside `act` are ignored and not stored. A future version can add keys without
  breaking old servers, and the stored form stays bounded.
- A nested `act` inside `act` is one of those ignored keys.
- A token whose `act` is present but invalid (not an object, no `sub`, a value of the wrong
  type or size, over the byte limit) is refused with `401` and the message `token has an invalid
  act claim`, the way an invalid `paths` claim is today. Dropping the claim silently would leave
  rows unattributed with no sign that the issuer is wrong.
- A token without `act` is valid and records no agent.

### Types

`agent-fs-proto` gets the shared type, because the API returns it and the client and CLI print
it:

```rust
pub struct ActingAgent {
    pub sub: String,
    pub client: Option<String>,
    pub run: Option<String>,
    pub responsible_user: Option<String>,
}
```

`impl Display` writes the canonical string: `sub`, or `sub@client` when there is a client.
`run` and `responsible_user` are not part of it: they are detail, and a run id in every line
would drown the log. The canonical string is for display and for the history filter; it is not an
identifier. A `sub` that itself contains `@` is allowed and is not parsed back.

The parser lives in the server (`auth/act.rs`, `fn parse_act(&serde_json::Value)`), because the
limits are a server rule. `Claims` gets `act: Option<serde_json::Value>`; it is a `Value` so that
an invalid shape is the server's `401` and not a serde failure that reads as a bad token.

`Caller` (`auth/mod.rs`) gets `acting_agent: Option<ActingAgent>`. Nothing in `Access`,
`require_*` or `paths_allow` reads it. A unit test builds two callers that differ only in
`acting_agent` and asserts identical `Access` results and identical `require_read`, `require_write`
and `require_admin` outcomes, so the rule "never used for authorization" is enforced by a test and
not by comment.

### Open mode

Open mode has no token, so it gets a development header, `x-agent-fs-act`
(`ACT_HEADER` in `wire.rs`, next to the identity headers). Its value is the same JSON object as
the claim, parsed by the same `parse_act` with the same limits, so one parser has one set of
bugs. A bad value is `400 invalid_request`. In `jwt` mode the header is ignored, as the identity
headers are. In open mode it works with or without `x-agent-fs-principal` (a root caller may act
through an agent).

This is the contrast with `x-agent-fs-context`: that header is unsigned and free-form, in both
modes, and is stored as the caller's own `context`, which history redacts with a hidden row. The
`act` claim is signed in `jwt` mode, validated, structured and stored in its own column. The
dev header exists so that open-mode tests and demos can exercise the same path.

### Schema

A new migration (next free number, `000N_acting_agent.sql`):

```sql
ALTER TABLE changes
    ADD COLUMN acting_agent        TEXT,
    ADD COLUMN acting_agent_detail JSONB;
```

Both nullable, no default, no backfill: old rows have no agent, and adding a nullable column
without a default is a metadata-only change on every partition (no rewrite).

| Column | Holds |
|---|---|
| `acting_agent` | The canonical string (`claude-code@alice-mbp`). Plain text so that `psql`, exports and SIEM readers need no JSON. |
| `acting_agent_detail` | The sanitised object: the four known keys that were present. Holds `run` and `responsible_user`, which the canonical string omits. |

Why two columns and not one: the string alone loses `run` and `responsible_user`; the JSON alone
makes every reader extract the display form and gives the filter nothing plain to compare. The
detail is derivable from the string only in part, so both are stored. The unsigned `context`
column is not reused: mixing signed and caller-controlled data in one field would let a caller
forge the signed part.

No new index. History reads are bounded by path and tenant first (`changes_path`,
`changes_node`), and the agent filter is applied to those rows, like `actor` today.

The `agent_fs_app` grants are per table (`0001_init.sql` grants `SELECT, INSERT` on each
partition); a new column needs none.

### Writing it

`RequestContext::new(caller, context)` copies `caller.acting_agent` into a new field
`acting_agent: Option<ActingAgent>`; it computes the canonical string once. `record_change` and
`record_changes` in `store/audit.rs` are the only writers of `changes` (checked by grep); both
bind the two new values. In `record_changes` they are scalars shared by all rows, like `actor`,
so the `unnest` arrays do not change.

Every operation that writes audit rows goes through those two functions, so every row of a
request carries the agent: writes, edits, moves, deletes, links, ACL and policy changes,
restores and metadata changes. Jobs and system actions (`SYSTEM_ACTOR`) have no caller and
record none.

An idempotent replay (`store/idempotency.rs`) writes no new row, so it records nothing new.

### Reading it

`ChangeEntry` and `VersionEntry` (`agent-fs-proto/src/api.rs`) gain
`acting_agent: Option<ActingAgent>`, `#[serde(default, skip_serializing_if = "Option::is_none")]`
so that older clients read new responses and the JSON contract for tokens without `act` does not
change. `ChangeRow` and the `VERSIONS_SQL` row read `acting_agent_detail` (the structured form is
what the API returns; the text column is for people and tools that query the database).

Redaction (`store/history.rs`, the block that builds `ChangeEntry`): the actor stays visible on
a row whose path is hidden, so `acting_agent` stays visible too. They have the same sensitivity:
both name who acted, and a reader may see who acted without seeing what. `context` remains the
field that redaction clears.

History filter:

- `GET /v1/changes?agent=<value>`: `ChangesQuery` gets `agent: Option<String>`. `CHANGES_SQL`
  gets one more condition:
  `AND ($13::text IS NULL OR c.acting_agent = $13 OR c.acting_agent_detail->>'sub' = $13)`.
  `claude-code@alice-mbp` matches that agent on that client; `claude-code` matches every client
  of that agent.
- `agent` and `actor` combine with AND: "changes by Alice made by her coding agent".
- An empty `agent` is `400`, like an empty `actor`. The OpenAPI params list gains `agent`.

The client (`agent-fs-client/src/endpoints/history.rs`, `fn changes`) gains an `agent` argument
in `ChangesQuery`. The CLI (`commands/history.rs`):

- `agent-fs history log <path> --agent claude-code` filters.
- The text line is `time`, actor, then `via <canonical>` when present, then op and path:

  ```
  2026-11-10T09:12:03+00:00	alice via claude-code@alice-mbp	write	/notes/plan.md
  ```

  Rows without an agent print as today, so scripts that parse old output keep working. `Escaped`
  wraps the value like the actor. `history versions` prints the same `actor via agent` cell.
- `--json` returns the server's shape, so `acting_agent` appears as an object.

### Dev tokens

`TokenRequest` (`auth/dev.rs`) gets `act: Option<ActingAgent>`; `mint_token` writes the claim.
`agent-fs token mint` gets `--act-sub` (required to set an agent), `--act-client`, `--act-run`
and `--act-responsible-user`. These are development tools; production issuers add the claim in
their own code.

### README: issuer patterns

The README "Authentication" section gets a subsection "Who is `sub`?" with two patterns. The
launch-readiness spec (`D1`) links to it.

| | Platform pattern | Organisation pattern |
|---|---|---|
| Who embeds agent-fs | A product that runs sandboxed agents | A company whose employees run agents |
| `sub` | The agent (`agent-7f3`) | The employee (`alice`) |
| `groups` | Role groups the platform defines (`reviewers`, `support`) | The employee's groups |
| `paths` | The agent's working folders | Narrower than the employee's: only what this agent needs |
| `act` | Optional: `run`, `responsible_user` for the audit | The agent: `{"sub": "claude-code", "client": "alice-mbp"}` |
| History reads as | `agent-7f3 via ...` only when `act` is set | `alice via claude-code@alice-mbp` |

The text states the rule in one sentence: agent-fs grants access to `sub`, `groups`, `scope` and
`paths`; `act` only labels the audit trail. To limit an agent, narrow `paths` or `scope` in its
token; do not rely on `act`.

## Testing

- `crates/agent-fs-server/src/auth/act.rs` unit tests: a valid object; `sub` only; extra keys
  dropped; nested `act` dropped; each invalid shape (array, string, missing `sub`, empty value,
  129-byte value, control character, over 1,024 bytes) fails.
- `auth/jwt.rs` unit tests: a token with `act` yields `caller.acting_agent`; an invalid `act` is
  `401 unauthenticated` with the message above; no `act` is `None`.
- `auth/open.rs` unit tests: the header parses; a bad value is `400`; it is ignored in `jwt` mode
  (an integration test).
- `auth` unit test: two callers differing only in `acting_agent` get identical access results.
- `crates/agent-fs-server/tests/it/audit.rs`: a write, a move, a delete and an ACL change under
  a token with `act` record `acting_agent` and `acting_agent_detail` on every row; a request
  without `act` records NULL; a batch request records the agent on all its rows.
- `tests/it/history.rs`: `agent=claude-code` and `agent=claude-code@alice-mbp` filter; a
  different client does not match the full form; `agent` combined with `actor`; an old row (no
  agent) is not returned by an agent filter; redacted rows keep `acting_agent`.
- `tests/it/scopes.rs` or `access.rs`: a token with `act` and a read-only scope cannot write;
  adding `act` to a token never widens what it can read (the isolation gate's review of new
  claims).
- `tests/it/schema.rs`: the new columns exist and are nullable.
- `tests/it/openapi.rs` (the separate `openapi` binary): the `agent` parameter and the new
  response field are in the document.
- CLI unit tests in `commands/history.rs`: the `via` text with and without an agent; the JSON
  contract test gains a case with `acting_agent`.

## Rollout and compatibility

- The migration only adds nullable columns; the server before and after it can share the
  database during a rolling deploy. The old server ignores the columns and the claim.
- Old clients ignore the new response field (serde ignores unknown fields; the field is skipped
  when absent). New clients against an old server get `acting_agent: None` through
  `#[serde(default)]`.
- Existing tokens keep working: no `act` is valid.
- Existing history output is unchanged for rows without an agent.
- The mount needs no change: it forwards its token. Its README "Mount" section needs no entry.

## Open questions

1. **Invalid `act`: reject or drop?** Recommended: reject with `401`, as `paths` does, so an
   issuer bug shows at once. The cost is that a bad issuer locks its agents out until fixed.
2. **Should the history filter also match `responsible_user` or `run`?** Recommended: not now.
   Add a second filter when a platform asks; the detail column already holds the values.
3. **Should `agent-fs-client` and the mount send `x-agent-fs-act` in open mode?** Recommended:
   no. Open mode is for development; `curl` and the raw test client cover it.
