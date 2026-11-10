# Extension points for the paid edition: design

**Status:** draft, 2026-11-10, awaiting review.
**Work items:** `X1` (see `2026-11-10-v0.1-roadmap.md`).
**Depends on:** `M0`.

## Problem

The owner decided (roadmap, "Paid edition (EE)"): multi-tenancy stays in the open-source core;
the paid edition adds quotas and metering, a tenant provisioning API and SCIM, BYOK, SIEM export
and retention, SSO, and a console. Where EE code lives (an `ee/` folder or a private repo) is
decided later. The core gets extension points now so that EE needs no fork of the core.

Today the core has three places where EE would have to edit core code:

- **Which tenant a request belongs to.** `auth` produces `Identity { tenant_external_id, caller }`
  (the token's `tenant` claim, or `x-agent-fs-tenant` in open mode). `api/extract.rs`
  `Tenant::with_scope` calls `AppState::tenant_id`, which calls `TenantRegistry::resolve` in
  `tenancy.rs`. That function finds the tenant by `external_id` or creates it on first use
  (`find`, `create`). A provisioning API needs "unknown tenant is refused" instead of
  "unknown tenant is created".
- **Limits on writes.** `store/write.rs` `commit_write`, `store/batch/write.rs` `write_batch`,
  `store/edit.rs` `edit_file` and the folder and link creators add bytes and nodes with no hook.
  Quotas have nowhere to refuse.
- **Usage.** Nothing reports what a tenant did. Metering has nowhere to listen.

Two other EE needs are already served and need no new point: the authenticator is a trait
object (`AppState.auth: Arc<dyn Authenticate>`, `auth/mod.rs`), and SSO can be an identity
provider that issues the JWTs the core already trusts. SIEM export can read the audit log, see
below.

## Goals

- A crate outside this repository can build the server with its own tenant resolver, quota hook
  and metering hook, without editing or forking any core file.
- With none supplied (the open-source build), behaviour and cost are unchanged: no extra
  allocation, no extra await, no extra statement on any request path. The benchmark numbers in
  the roadmap do not move.
- The surface is small enough to keep stable: three traits, one struct, one entry point.

## Non-goals

- No EE code, no `ee/` folder, no EE feature flag, no licence check, no key or activation
  logic. The roadmap leaves the code location open.
- No audit sink hook. SIEM export and retention read the `changes` table, which is already
  durable, ordered (`id` is the cursor, as the roadmap's change feed uses) and written in the
  same transaction as the change. A sink hook would be a second, weaker copy of it.
- No hook on reads. Metering of reads and egress is not asked for; add it when a metering
  design needs it.
- No hook that can change a request's content, permissions or audit rows. Hooks refuse or
  observe; they do not rewrite.
- No plugin loading at runtime (no dynamic libraries, no scripting). Extensions are Rust code
  linked at build time.
- No changes to the HTTP API, the schema or the wire types.

## Design

### The three traits

All live in a new module `crates/agent-fs-server/src/extensions.rs`, exported as
`agent_fs_server::extensions`.

```rust
/// How a tenant claim becomes a tenant. Called only when the registry has not seen the
/// external id yet (the registry caches the answer).
#[async_trait::async_trait]
pub trait TenantResolver: Send + Sync {
    async fn resolve(&self, db: &Db, external_id: &str) -> AppResult<TenantId>;
}

/// Asked before a change that adds bytes or nodes. Refuse with an `AppError`.
#[async_trait::async_trait]
pub trait QuotaHook: Send + Sync {
    async fn check(&self, tenant: TenantId, charge: Charge) -> AppResult<()>;
}

/// Told after a change committed. Must not block or fail the request.
pub trait MeterHook: Send + Sync {
    fn record(&self, usage: Usage);
}

#[derive(Debug, Clone, Copy)]
pub struct Charge {
    /// Content bytes the request adds (the new content's size, not the change from the old).
    pub bytes: u64,
    /// Nodes the request may add: an upper bound (a write may overwrite instead of create).
    pub nodes: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct Usage {
    pub tenant: TenantId,
    pub operation_id: OperationId,
    pub kind: UsageKind,
    /// Bytes of content now stored or removed by this operation.
    pub bytes: u64,
    /// Nodes created or removed by this operation.
    pub nodes: u32,
}

pub enum UsageKind { Write, Delete, Move }   // `Write` covers create, edit, restore, append
```

Design choices, and why:

- **The resolver returns a `TenantId`, nothing more.** The tenant claim is still decided by
  authentication; the resolver cannot change who the caller is, their groups or their scopes.
  It only maps the external id to the internal row, and may refuse
  (`AppError::forbidden("tenant not provisioned")`, `404`, or a suspension message).
- **The default resolver is the registry's present behaviour** (find, else create), exposed as
  `pub async fn find_or_create_tenant(db, external_id)` in `tenancy.rs`. An EE resolver that
  wants "refuse unknown, provision through the API" calls a public `create_tenant` that the same
  change exposes (today `create` is private), so provisioning creates the root anchor and the
  `tenant:* read+write` entry exactly as the core does and EE does not copy that SQL.
- **The registry's cache stays in front.** `TenantRegistry::resolve` keeps its in-memory map; the
  resolver runs on a miss only, which already costs a database round trip. A resolver that later
  needs to evict a tenant (suspension, deletion) calls a new
  `TenantRegistry::forget(&self, external_id: &str)`, reachable through `AppState`. Without it a
  suspension would be invisible until restart.
- **Quota is asked before the locking transaction, not inside it.** The call sits at the start of
  each store entry point that adds data, after the upload has been ingested (so the size is
  known: `ingest.rs` knows the final size, and `commit_write` receives it) and before
  `with_locked_retry` takes advisory locks and a database transaction. A hook that talks to a
  billing service therefore never holds a tenant's locks while it waits. The price: `Charge`
  cannot know whether a write creates or overwrites, so `nodes` is an upper bound and the quota is
  a soft limit. Exact accounting is metering's job, from committed facts.
- **Delete and move are never refused.** A tenant over quota must be able to delete to get under
  it. Only entry points that add bytes or nodes call `check`: `commit_write` (single write, append
  and restore), `write_batch` (one call with the batch's total), `edit_file`, `create_link`, and
  folder creation. The plan lists the exact call sites by grep; the rule is "can it add bytes or
  nodes".
- **Metering is synchronous and infallible.** `record` returns nothing and must not wait: an EE
  implementation pushes into a channel or an atomic counter and aggregates elsewhere. It is
  called after `tx.commit()` of the operation, so only committed work is counted and a rolled-back
  write is not. A panic in a hook is the hook author's bug and is not caught.
- **`async_trait` for the two async traits**, as `Authenticate` already does, so the codebase has
  one style. The boxing cost is paid only when a hook is present (next section).

### Wiring

```rust
#[derive(Clone, Default)]
pub struct Extensions {
    pub resolver: Option<Arc<dyn TenantResolver>>,
    pub quota: Option<Arc<dyn QuotaHook>>,
    pub meter: Option<Arc<dyn MeterHook>>,
}

impl Extensions {
    pub fn with_resolver(self, resolver: Arc<dyn TenantResolver>) -> Self { /* ... */ }
    pub fn with_quota(self, quota: Arc<dyn QuotaHook>) -> Self { /* ... */ }
    pub fn with_meter(self, meter: Arc<dyn MeterHook>) -> Self { /* ... */ }
}
```

- `AppState` (`app.rs`) gets `pub extensions: Extensions`. It is `Clone` already (all `Arc`s).
- `TenantRegistry` gets the resolver at construction: `TenantRegistry::new(resolver)`. Its `resolve`
  calls it on a miss, or the built-in find-or-create when there is none.
- `build_state(config)` stays as it is and calls the new `build_state_with(config, extensions)`
  with `Extensions::default()`. Likewise `serve(config)` becomes
  `serve_with(config, Extensions::default())`. Existing callers (the CLI's `serve`, the tests)
  do not change.
- Store entry points call two small helpers on `AppState`:
  `async fn check_quota(&self, tenant, charge) -> AppResult<()>` and
  `fn meter(&self, usage)`.

### How an external crate uses it

An EE crate (in this repository or a private one; undecided) depends on `agent-fs-server` as a
library and ships its own binary:

```rust
use agent_fs_server::{app, config::Config, extensions::Extensions};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = Config::load(None)?;
    let extensions = Extensions::default()
        .with_resolver(Arc::new(ProvisionedTenants::new()))
        .with_quota(Arc::new(PlanQuotas::new()))
        .with_meter(Arc::new(UsageExporter::new()));
    app::serve_with(config, extensions).await
}
```

Nothing in the core changes when that crate appears. Routes EE adds (a tenant API, SCIM, the
console) are a second `axum::Router` that the EE binary merges with `app::router(state)`, which
is already public; X1 adds no router hook. For that, `app::build_state_with` returns the
`AppState` the EE routes need, so its handlers can use the same pool and tenant registry.

### Cost when nothing is supplied

- Every hook field is an `Option`. The open-source build has all `None`. `check_quota` is
  `match &self.extensions.quota { Some(hook) => hook.check(..).await, None => Ok(()) }`: one
  branch, no future is built, so `async_trait`'s boxed future is never allocated. `meter` is the
  same with a plain call. `Charge` and `Usage` are `Copy` structs of a few words, built on the
  stack.
- The resolver is on the cache-miss path only, which runs once per tenant per process.
- No new statement and no new lock: the hooks add nothing to any transaction.
- This is why the default is "absent" and not "a no-op implementation": a no-op `async_trait`
  object would still box a future per write.
- A benchmark guard: the `S1`/`S3` before-and-after numbers in the roadmap are measured with the
  harness from `B1`; the PR for `X1` states that single-write and `write-batch` numbers are
  within noise of `M0`.

### Failure behaviour

| Case | Result |
|---|---|
| Quota hook returns `Err` | The request fails with that error before any lock or row; the uploaded blob is cleaned by the existing orphan handling (`delete_orphaned_upload`), as for any refused write. A quota refusal should use `AppError` with the `forbidden`-style code and a clear message; a new `ErrorCode` is not added here. |
| Quota hook is slow | It delays only that request, outside any lock. The EE implementation owns its timeout. |
| Resolver returns `Err` | The request fails at tenant resolution, before any scoped query, like an authentication failure. |
| Meter hook is slow | Not allowed by contract; `record` is synchronous. |
| Operation replayed from an idempotency key | No new work happens, so no quota check and no metering for the replay. |

### Isolation

Tenant isolation is enforced by Postgres row-level security on the `TenantId` a request is scoped
to. A resolver chooses that id, so a wrong resolver can map a claim to another tenant, and RLS
would then faithfully serve that tenant. The resolver is trusted code at the same level as the
authenticator; this is documented on the trait. Quota and meter hooks receive a tenant id and
counts only: no paths, no names, no content, no principal. They cannot read tenant data, and the
`Db` handle given to the resolver is the application pool (the non-owner role), so the database
still enforces row-level security on whatever it runs.

## Testing

- `crates/agent-fs-server/src/extensions.rs` unit tests: `Extensions::default()` has no hooks;
  the `with_*` builders set one field each and keep the others.
- `crates/agent-fs-server/tests/it/extensions.rs` (a module of the `it` binary):
  - a resolver that refuses unknown tenants: a token for an unprovisioned tenant gets `403`, a
    provisioned one works, and `forget` makes a later request resolve again;
  - a quota hook that counts calls and refuses over a limit: a write, a batch write, an edit, a
    link and a folder create each call it once with the right `Charge`; a refused write leaves no
    node, no audit row and no blob; a delete and a move never call it;
  - a meter hook that records: it sees exactly the committed operations (a write that fails a
    precondition records nothing; an idempotent replay records nothing) with the right `kind`,
    `bytes` and `nodes`;
  - the hook is not called while a lock is held: the hook, called during a write to the same path
    from another task, lets that write complete (no deadlock, no contention).
- With `Extensions::default()` the whole existing suite passes unchanged. That is the proof that
  the open-source path is the same.
- The `bench` binary (`tests/bench.rs`): the single-write and `write-batch` scenarios are run
  before and after; the PR description quotes both.
- A doc test or a small example under `crates/agent-fs-server/examples/custom_extensions.rs` that
  compiles the usage shown above, so the entry point cannot rot. `cargo clippy --all-targets`
  builds it.

## Rollout and compatibility

- Purely additive for the core: no API, schema or config change. `build_state` and `serve` keep
  their signatures.
- `TenantRegistry::new()` gains an argument; it is constructed in one place (`app.rs`) and the
  tests, which are updated with it.
- The names `Extensions`, the three traits, `Charge`, `Usage`, `serve_with` and `build_state_with`
  become public API of `agent-fs-server` as a library. They are marked as extension API in the
  module docs. Because there is no user of them yet outside the tests, the first EE feature may
  change them; after the first release that has one, they follow normal versioning.
- README: a short "Extending the server" section under "Development" (what the three hooks are,
  the `serve_with` example, and that the open-source build runs without them). The server design
  spec (`2026-10-23-agent-fs-server-design.md`, "Tenants") gets a pointer to this one.

## Open questions

1. **Hook fields as `Option` versus no-op defaults.** Recommended: `Option`, for the
   no-allocation reason above. The cost is one `match` per call site, hidden in the two helpers.
2. **Should `Usage` carry the principal?** Recommended: no. Per-user metering is not asked for,
   and the tenant is the billing unit. Add a field later if a feature needs it; `Usage` is
   `Copy` and adding a field is source-compatible for readers.
3. **Should the quota check also run in the mount's cached-write path?** Recommended: not
   applicable. The mount writes through the same API, so the server's checks apply and the mount
   sees an error status.
4. **Whether an EE repository is allowed to depend on the server's internal modules** (such as
   `tenancy::create_tenant`). Recommended: expose only what this spec lists, as `pub`, and keep
   the rest `pub(crate)`; widen on demand.
