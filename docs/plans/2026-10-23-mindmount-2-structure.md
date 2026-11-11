# mindmount Server, Plan 2 of 3: Structure and Permissions — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add everything that changes the tree's shape or permissions: tenant settings, ACL changes with propagation, anchors, links, move, delete-folder, edit, metadata, and batch read/write/lookup.

**Architecture:** Every new mutation follows Plan 1's pattern, inside one tenant-scoped transaction that also writes the audit rows:
1. `resolve_and_lock` on the physical paths, then re-resolve and retry if anything moved;
2. `check` access;
3. mutate.

ACL changes and moves repoint `acl_node_id` with single range updates, so invariant 6 (every node points at its nearest carrier) always holds.

**Tech Stack:** As Plan 1: Rust, axum, sqlx, object_store, testcontainers.

**Spec:** `docs/specs/2026-10-23-mindmount-server-design.md`

**Prerequisite:** Plan 1 (`docs/plans/2026-10-23-mindmount-1-foundation.md`) is complete. This plan relies on:
- `FsPath`, `EntryMeta`, `etag`;
- `AppError`, `AppState`, `Caller`;
- `resolve`, `resolve_and_lock`, `lock_paths`, `check`, `check_traversed_links`, `carrier_perm`, `paths_allow`, `readable_carrier_ids`;
- `Db::tenant_tx` and `Db::tenant_read_tx` (`REPEATABLE READ READ ONLY`, for multi-query reads);
- `record_change`, `record_snapshot`, `RequestContext`, `ChangeOp`, `claim_blob`;
- `ingest`, `commit_write`, `fetch_node`, `has_descendants`, `list_children`;
- the test harness `TestApp` / `Actor` / `make_carrier` / `owner_sql`.

## Global Constraints

The constraints in Plan 1 apply unchanged. One rule matters especially in this plan: an indexed column may only be compared to a literal, a `$n` parameter, or a column. A computed value such as a `p || '/'` bound must be computed in Rust and passed in, or materialized as a CTE column, never written inline in the comparison. Plan 1's other constraints, in particular:
- `apps/mindmount` is self-contained;
- Postgres 16 with no extensions;
- S3 via `BlobStore` only;
- row-level security with a non-owner role;
- `tenant_id` leads every index;
- the ACL filter is `acl_node_id = ANY($n::uuid[])`;
- add dependencies with `cargo add`;
- run commands from `apps/mindmount`;
- commit after every task, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

Spec rules this plan must keep, verbatim:
- "Links, anchors, ACL entries, and snapshot settings require `fs:admin`."
- "`fs:admin` … Bypasses the ACL, but not the token's `paths` restriction."
- "Every node's `acl_node_id` is its nearest carrier: itself if it is a carrier, otherwise the deepest carrier among its ancestors."
- "No link targets another link. Creating a link to a link resolves to the final target."
- "No file is an ancestor of another node."
- "A link cannot target one of its own ancestors."
- "`write-batch` is all or nothing … the error names the failing item's index."
- "`external_key` upserts at the same path only … `external_key_conflict`."
- "The root anchor `/` is always a carrier. Its entries can be replaced but it cannot be removed."

Decisions this plan applies on top of those rules:
- Invariant 4 guards *creating or changing* links, anchors, ACL entries and snapshot policy. Ordinary writers may move or delete subtrees that contain links and anchors, provided every carrier in the subtree is writable: relocating or removing them never widens access.
- `PATCH /v1/metadata` follows links like a write does.
- An overwrite move replaces the destination like a Unix rename: the moved file inherits from the destination folder.
- Multi-query reads (`read-batch`) run in `Db::tenant_read_tx`, so metadata and content come from one snapshot.

## New defaults

| Setting | Default |
|---|---|
| `snapshot_retention_days` | 90 |
| `snapshot_keep_last` | 20 |
| Max per-tenant inline limit | 1 MiB |
| `metadata_max_bytes` (`PATCH /v1/metadata` body) | 64 KiB |
| `edit` on a blob-stored text file | 5 MB (already in `Limits`) |
| `write-batch` | 1,000 items, 50 MB (already in `Limits`) |
| `lookup` / `read-batch` paths | 1,000 per request |
| Settings cache TTL | 30 s |

## File Structure

```
crates/mindmount-proto/src/
└── api.rs                         # request/response bodies for every Plan 2 endpoint
crates/mindmount-server/src/
├── config.rs                      # + snapshot defaults, metadata_max_bytes, max_inline_text_setting, batch_max_paths
├── tenancy.rs                     # + settings cache: settings(), invalidate_settings()
├── store/
│   ├── acl.rs                     # set_acl, remove_acl, get_acl, propagation helpers
│   ├── anchors.rs                 # put_anchor, delete_anchor
│   ├── links.rs                   # create_link, delete_link
│   ├── moves.rs                   # move_path
│   ├── folders.rs                 # delete_folder
│   ├── edit.rs                    # edit_file, set_metadata
│   ├── batch.rs                   # write_batch, read_batch, lookup
│   └── resolver.rs                # + resolve_batch
└── api/
    ├── admin.rs                   # /v1/tenant/settings, /v1/acl*, /v1/anchors, /v1/links
    ├── tree_ops.rs                # /v1/move, /v1/delete-folder, /v1/edit, /v1/metadata
    └── batch.rs                   # /v1/write-batch, /v1/read-batch, /v1/lookup
crates/mindmount-server/tests/
├── common/mod.rs                  # + assert_carrier_invariant(), json helpers
├── settings.rs  acl.rs  anchors.rs  links.rs  moves.rs
└── folders.rs  edit.rs  batch.rs
```

---

### Task 1: Tenant settings

**Files:**
- Create: `crates/mindmount-proto/src/api.rs`; modify `crates/mindmount-proto/src/lib.rs` (`pub mod api;`)
- Modify: `crates/mindmount-server/src/config.rs`, `src/tenancy.rs`, `src/api/files.rs`
- Create: `crates/mindmount-server/src/api/admin.rs`; modify `src/api/mod.rs`
- Create: `crates/mindmount-server/tests/settings.rs`

**Interfaces:**
- Produces:
  - `mindmount_proto::api::TenantSettings { inline_text_max_bytes: Option<usize>, snapshot_retention_days: Option<u32>, snapshot_keep_last: Option<u32> }`
  - New `Limits` fields: `snapshot_retention_days: u32` (90), `snapshot_keep_last: u32` (20), `max_inline_text_setting: usize` (1 MiB), `metadata_max_bytes: usize` (64 KiB), `batch_max_paths: usize` (1,000)
  - `tenancy::EffectiveSettings { inline_text_max_bytes: usize, snapshot_retention_days: u32, snapshot_keep_last: u32 }`
  - `TenantRegistry::settings(&self, db: &Db, tenant: Uuid, limits: &Limits) -> AppResult<EffectiveSettings>` (cached for 30 s)
  - `TenantRegistry::invalidate_settings(&self, tenant: Uuid)`
  - `AppState::settings(&self, tenant: Uuid) -> AppResult<EffectiveSettings>`
  - `GET /v1/tenant/settings` returns `TenantSettings` (stored values; `null` means default); `fs:admin`.
  - `PUT /v1/tenant/settings` with body `TenantSettings`: replaces the stored settings and returns them; `fs:admin`.

- [ ] **Step 1: Write the failing tests**

`tests/settings.rs`:

```rust
mod common;

use mindmount_proto::api::TenantSettings;
use common::TestApp;
use reqwest::Method;

#[tokio::test]
async fn admin_sets_inline_limit_and_writes_follow_it() {
    let app = TestApp::spawn().await;
    let settings = TenantSettings { inline_text_max_bytes: Some(10), snapshot_retention_days: None, snapshot_keep_last: None };
    let response = app.root().request(Method::PUT, "/v1/tenant/settings").json(&settings).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let stored: TenantSettings = app.root().request(Method::GET, "/v1/tenant/settings").send().await.unwrap().json().await.unwrap();
    assert_eq!(stored.inline_text_max_bytes, Some(10));

    app.root().put_text("/long.md", "more than ten bytes").await;
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let is_blob: bool = sqlx::query_scalar("SELECT blob_sha256 IS NOT NULL FROM nodes WHERE path = '/long.md'")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert!(is_blob);
}

#[tokio::test]
async fn settings_need_admin_and_valid_values() {
    let app = TestApp::spawn().await;
    let settings = TenantSettings { inline_text_max_bytes: Some(10), snapshot_retention_days: None, snapshot_keep_last: None };
    let forbidden = app.user("alice").request(Method::PUT, "/v1/tenant/settings").json(&settings).send().await.unwrap();
    assert_eq!(forbidden.status(), 403);

    let too_big = TenantSettings { inline_text_max_bytes: Some(10 * 1024 * 1024), snapshot_retention_days: None, snapshot_keep_last: None };
    let invalid = app.root().request(Method::PUT, "/v1/tenant/settings").json(&too_big).send().await.unwrap();
    assert_eq!(invalid.status(), 400);
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test settings`
Expected: compile errors (`mindmount_proto::api` missing).

- [ ] **Step 3: Add the proto type**

`crates/mindmount-proto/src/api.rs`:

```rust
use serde::{Deserialize, Serialize};

/// Stored per-tenant overrides; `None` means "use the server default".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantSettings {
    pub inline_text_max_bytes: Option<usize>,
    pub snapshot_retention_days: Option<u32>,
    pub snapshot_keep_last: Option<u32>,
}
```

Add `pub mod api;` to `crates/mindmount-proto/src/lib.rs`.

- [ ] **Step 4: Extend `Limits`**

In `config.rs`, add the fields to `Limits` and to `Limits::default()`:

```rust
    pub snapshot_retention_days: u32,
    pub snapshot_keep_last: u32,
    pub max_inline_text_setting: usize,
    pub metadata_max_bytes: usize,
    pub batch_max_paths: usize,
```

```rust
            snapshot_retention_days: 90,
            snapshot_keep_last: 20,
            max_inline_text_setting: MIB,
            metadata_max_bytes: 64 * KIB,
            batch_max_paths: 1_000,
```

- [ ] **Step 5: Add the settings cache to `tenancy.rs`**

```rust
use std::time::{Duration, Instant};

use mindmount_proto::api::TenantSettings;

use crate::config::Limits;

const SETTINGS_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveSettings {
    pub inline_text_max_bytes: usize,
    pub snapshot_retention_days: u32,
    pub snapshot_keep_last: u32,
}

impl EffectiveSettings {
    pub fn from_stored(stored: &TenantSettings, limits: &Limits) -> Self {
        Self {
            inline_text_max_bytes: stored.inline_text_max_bytes.unwrap_or(limits.inline_text_max_bytes),
            snapshot_retention_days: stored.snapshot_retention_days.unwrap_or(limits.snapshot_retention_days),
            snapshot_keep_last: stored.snapshot_keep_last.unwrap_or(limits.snapshot_keep_last),
        }
    }
}

pub async fn load_stored_settings(db: &Db, tenant: Uuid) -> AppResult<TenantSettings> {
    let value: serde_json::Value = sqlx::query_scalar("SELECT settings FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(db.pool())
        .await?;
    serde_json::from_value(value).map_err(|e| crate::error::AppError::internal(format!("bad stored settings: {e}")))
}
```

Add the field `settings: RwLock<HashMap<Uuid, (EffectiveSettings, Instant)>>` to `TenantRegistry` (it stays `Default`), plus:

```rust
    pub async fn settings(&self, db: &Db, tenant: Uuid, limits: &Limits) -> AppResult<EffectiveSettings> {
        if let Some((settings, loaded)) = self.settings.read().expect("settings cache").get(&tenant) {
            if loaded.elapsed() < SETTINGS_TTL {
                return Ok(*settings);
            }
        }
        let effective = EffectiveSettings::from_stored(&load_stored_settings(db, tenant).await?, limits);
        self.settings.write().expect("settings cache").insert(tenant, (effective, Instant::now()));
        Ok(effective)
    }

    pub fn invalidate_settings(&self, tenant: Uuid) {
        self.settings.write().expect("settings cache").remove(&tenant);
    }
```

In `app.rs`, add to `impl AppState`:

```rust
    pub async fn settings(&self, tenant: Uuid) -> AppResult<crate::tenancy::EffectiveSettings> {
        self.tenants.settings(&self.db, tenant, &self.config.limits).await
    }
```

Grant the app role `UPDATE` on `tenants`. Settings are written by the server. Create `migrations/0002_tenant_settings_update.sql`:

```sql
GRANT UPDATE (settings) ON tenants TO mindmount_app;
```

The test environment runs every migration at startup, so the grant applies to the test role too.

- [ ] **Step 6: Use the per-tenant inline limit in `PUT`**

In `api/files.rs::put_file`, replace `inline_max: limits.inline_text_max_bytes` with:

```rust
        inline_max: state.settings(tenant).await?.inline_text_max_bytes,
```

This is the only place Plan 1 reads the inline limit.

- [ ] **Step 7: Implement the settings endpoints**

`src/api/admin.rs`:

```rust
use mindmount_proto::api::TenantSettings;
use axum::Json;
use axum::extract::State;

use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::tenancy::load_stored_settings;

const MIN_KEEP_LAST: u32 = 1;

pub async fn get_settings(State(state): State<AppState>, caller: Caller) -> AppResult<Json<TenantSettings>> {
    caller.require_admin()?;
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(load_stored_settings(&state.db, tenant).await?))
}

pub async fn put_settings(
    State(state): State<AppState>,
    caller: Caller,
    Json(settings): Json<TenantSettings>,
) -> AppResult<Json<TenantSettings>> {
    caller.require_admin()?;
    let limits = &state.config.limits;
    if settings.inline_text_max_bytes.is_some_and(|v| v > limits.max_inline_text_setting) {
        return Err(AppError::invalid_request(format!(
            "inline_text_max_bytes must be at most {}",
            limits.max_inline_text_setting
        )));
    }
    if settings.snapshot_keep_last.is_some_and(|v| v < MIN_KEEP_LAST) {
        return Err(AppError::invalid_request("snapshot_keep_last must be at least 1"));
    }
    let tenant = state.tenant_id(&caller).await?;
    sqlx::query("UPDATE tenants SET settings = $2 WHERE id = $1")
        .bind(tenant)
        .bind(serde_json::to_value(&settings).map_err(|e| AppError::internal(e.to_string()))?)
        .execute(state.db.pool())
        .await?;
    state.tenants.invalidate_settings(tenant);
    Ok(Json(settings))
}
```

In `src/api/mod.rs`, add `pub mod admin;` and the route:

```rust
    .route("/v1/tenant/settings", get(admin::get_settings).put(admin::put_settings))
```

- [ ] **Step 8: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test settings --test files_write`
Expected: all pass (Plan 1's write tests still pass with the default limit).

- [ ] **Step 9: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): per-tenant settings with cached effective values

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 2: ACL changes with propagation

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (ACL types)
- Create: `crates/mindmount-server/src/store/acl.rs`; modify `src/store/mod.rs`
- Modify: `src/api/admin.rs`, `src/api/mod.rs`
- Modify: `crates/mindmount-server/tests/common/mod.rs` (add `assert_carrier_invariant`)
- Create: `crates/mindmount-server/tests/acl.rs`

**Interfaces:**
- Produces (proto):
  - `PrincipalType::{User, Group, Tenant}`, with `as_str()`
  - `AclEntry { principal_type, principal_id: String, can_read: bool, can_write: bool }`
  - `SetAclRequest { path: FsPath, entries: Vec<AclEntry> }`
  - `AclResponse { path: FsPath, carrier_path: FsPath, carrier_id: Uuid, explicit: bool, entries: Vec<AclEntry> }`
  - `ReadableIdsResponse { all: bool, ids: Vec<Uuid> }`
- Produces (server, `store::acl`):
  - `validate_entries(&[AclEntry]) -> AppResult<()>`
  - `set_acl(state, tenant, caller, request, path, entries) -> AppResult<AclResponse>`
  - `remove_acl(state, tenant, caller, request, path) -> AppResult<()>`
  - `get_acl(state, tenant, caller, path) -> AppResult<AclResponse>`
  - `make_carrier_locked(conn, tenant, resolved: &Resolved, actor: &str) -> AppResult<Uuid>`: turns the resolved physical path into a carrier (creating a dir anchor if no row exists) and repoints the descendants that inherited from the previous carrier.
  - `unmake_carrier_locked(conn, tenant, node: &NodeRow, parent_carrier: Uuid) -> AppResult<()>`: the reverse.
  - `parent_carrier(conn, tenant, physical: &FsPath, max_hops: u8) -> AppResult<Uuid>`
- Routes:
  - `PUT /v1/acl` (body `SetAclRequest`), `GET /v1/acl?path=`, `DELETE /v1/acl?path=`: all `fs:admin`.
  - `GET /v1/acl/readable-ids`: `fs:read`.
- Test support: `common::assert_carrier_invariant(&TestApp)` checks invariant 6 over every node in the tenant.

- [ ] **Step 1: Add the proto types**

Append to `crates/mindmount-proto/src/api.rs`:

```rust
use uuid::Uuid;

use crate::path::FsPath;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalType {
    User,
    Group,
    Tenant,
}

impl PrincipalType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Group => "group",
            Self::Tenant => "tenant",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AclEntry {
    pub principal_type: PrincipalType,
    pub principal_id: String,
    pub can_read: bool,
    pub can_write: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetAclRequest {
    pub path: FsPath,
    pub entries: Vec<AclEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AclResponse {
    pub path: FsPath,
    pub carrier_path: FsPath,
    pub carrier_id: Uuid,
    /// True when `path` itself is the carrier.
    pub explicit: bool,
    pub entries: Vec<AclEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadableIdsResponse {
    /// True for admin/root callers: no ACL filter applies.
    pub all: bool,
    pub ids: Vec<Uuid>,
}
```

- [ ] **Step 2: Add the invariant checker to the test support**

Append to `tests/common/mod.rs`:

```rust
/// Invariant 6: every node's acl_node_id is itself (carrier) or its deepest carrier ancestor.
pub async fn assert_carrier_invariant(app: &TestApp) {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let rows: Vec<(Uuid, String, Uuid)> = sqlx::query_as("SELECT id, path, acl_node_id FROM nodes")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    let carriers: std::collections::HashMap<String, Uuid> =
        rows.iter().filter(|(id, _, acl)| id == acl).map(|(id, path, _)| (path.clone(), *id)).collect();
    for (id, path, acl) in &rows {
        if id == acl {
            continue;
        }
        let expected = FsPath::parse(path)
            .unwrap()
            .ancestors()
            .iter()
            .rev()
            .find_map(|ancestor| carriers.get(ancestor.as_str()).copied())
            .expect("root is always a carrier");
        assert_eq!(*acl, expected, "{path} points at the wrong carrier");
    }
}
```

- [ ] **Step 3: Write the failing tests**

`tests/acl.rs`:

```rust
mod common;

use mindmount_proto::api::{AclEntry, AclResponse, PrincipalType, ReadableIdsResponse, SetAclRequest};
use mindmount_proto::path::FsPath;
use common::{TestApp, assert_carrier_invariant};
use reqwest::Method;

fn user(id: &str, write: bool) -> AclEntry {
    AclEntry { principal_type: PrincipalType::User, principal_id: id.into(), can_read: true, can_write: write }
}

async fn set_acl(app: &TestApp, path: &str, entries: Vec<AclEntry>) -> reqwest::Response {
    let body = SetAclRequest { path: FsPath::parse(path).unwrap(), entries };
    app.root().request(Method::PUT, "/v1/acl").json(&body).send().await.unwrap()
}

#[tokio::test]
async fn restricting_a_folder_hides_existing_files_immediately() {
    let app = TestApp::spawn().await;
    app.root().put_text("/team/x.md", "x").await;
    assert_eq!(app.user("alice").get_file("/team/x.md").await.status(), 200);
    assert_eq!(set_acl(&app, "/team", vec![user("bob", true)]).await.status(), 200);
    assert_eq!(app.user("alice").get_file("/team/x.md").await.status(), 404);
    assert_eq!(app.user("bob").get_file("/team/x.md").await.status(), 200);
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn nested_overrides_survive_parent_changes_and_removal_restores_inheritance() {
    let app = TestApp::spawn().await;
    app.root().put_text("/team/x.md", "x").await;
    app.root().put_text("/team/sub/y.md", "y").await;
    set_acl(&app, "/team", vec![user("bob", true)]).await;
    set_acl(&app, "/team/sub", vec![user("alice", true)]).await;
    set_acl(&app, "/team", vec![user("carol", true)]).await;
    assert_eq!(app.user("alice").get_file("/team/sub/y.md").await.status(), 200);
    assert_eq!(app.user("carol").get_file("/team/sub/y.md").await.status(), 404);
    assert_carrier_invariant(&app).await;

    let removed = app.root().request(Method::DELETE, "/v1/acl").query(&[("path", "/team")]).send().await.unwrap();
    assert_eq!(removed.status(), 204);
    assert_eq!(app.user("dave").get_file("/team/x.md").await.status(), 200, "back to tenant:*");
    assert_eq!(app.user("dave").get_file("/team/sub/y.md").await.status(), 404, "nested carrier kept");
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn file_level_acl_and_root_protection() {
    let app = TestApp::spawn().await;
    app.root().put_text("/secret.md", "x").await;
    set_acl(&app, "/secret.md", vec![user("bob", false)]).await;
    assert_eq!(app.user("alice").get_file("/secret.md").await.status(), 404);
    assert_eq!(app.user("bob").put_text("/secret.md", "y").await.status(), 403);

    let root = app.root().request(Method::DELETE, "/v1/acl").query(&[("path", "/")]).send().await.unwrap();
    assert_eq!(root.status(), 400);
}

#[tokio::test]
async fn get_acl_reports_explicit_and_inherited() {
    let app = TestApp::spawn().await;
    set_acl(&app, "/team", vec![user("bob", true)]).await;
    let inherited: AclResponse = app.root().request(Method::GET, "/v1/acl").query(&[("path", "/team/a/b.md")])
        .send().await.unwrap().json().await.unwrap();
    assert!(!inherited.explicit);
    assert_eq!(inherited.carrier_path.as_str(), "/team");
    assert_eq!(inherited.entries, vec![user("bob", true)]);
}

#[tokio::test]
async fn acl_changes_need_admin_and_validate_entries() {
    let app = TestApp::spawn().await;
    let body = SetAclRequest { path: FsPath::parse("/x").unwrap(), entries: vec![user("a", true)] };
    let forbidden = app.user("alice").request(Method::PUT, "/v1/acl").json(&body).send().await.unwrap();
    assert_eq!(forbidden.status(), 403);
    let bad = AclEntry { principal_type: PrincipalType::User, principal_id: "a".into(), can_read: false, can_write: true };
    assert_eq!(set_acl(&app, "/x", vec![bad]).await.status(), 400);
    let tenant_not_star = AclEntry { principal_type: PrincipalType::Tenant, principal_id: "a".into(), can_read: true, can_write: false };
    assert_eq!(set_acl(&app, "/x", vec![tenant_not_star]).await.status(), 400);
}

#[tokio::test]
async fn readable_ids_endpoint() {
    let app = TestApp::spawn().await;
    set_acl(&app, "/team", vec![user("bob", true)]).await;
    let bob: ReadableIdsResponse = app.user("bob").request(Method::GET, "/v1/acl/readable-ids")
        .send().await.unwrap().json().await.unwrap();
    assert!(!bob.all);
    assert_eq!(bob.ids.len(), 2);
    let root: ReadableIdsResponse = app.root().request(Method::GET, "/v1/acl/readable-ids")
        .send().await.unwrap().json().await.unwrap();
    assert!(root.all);
}
```

- [ ] **Step 4: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test acl`
Expected: failures (routes missing).

- [ ] **Step 5: Implement `store/acl.rs`**

```rust
use mindmount_proto::api::{AclEntry, AclResponse, PrincipalType};
use mindmount_proto::path::FsPath;
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use super::audit::{ChangeOp, ChangeRecord, RequestContext, record_change};
use super::files::{fetch_node, resolve_and_lock};
use super::node::NodeRow;
use super::resolver::{FollowFinal, Resolved, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

const MAX_RESOLVE_RETRIES: usize = 3;
const TENANT_PRINCIPAL_ID: &str = "*";

pub fn validate_entries(entries: &[AclEntry]) -> AppResult<()> {
    for entry in entries {
        if entry.can_write && !entry.can_read {
            return Err(AppError::invalid_request("can_write requires can_read"));
        }
        if entry.principal_type == PrincipalType::Tenant && entry.principal_id != TENANT_PRINCIPAL_ID {
            return Err(AppError::invalid_request("tenant entries must use principal_id \"*\""));
        }
        if entry.principal_id.is_empty() {
            return Err(AppError::invalid_request("principal_id must not be empty"));
        }
    }
    Ok(())
}

/// Turns `resolved.physical` into a carrier and repoints the descendants that inherited from
/// the previous carrier. Nested carriers' subtrees point at the nested carrier, so the
/// `acl_node_id = previous` condition leaves them untouched.
pub async fn make_carrier_locked(conn: &mut PgConnection, tenant: Uuid, resolved: &Resolved, actor: &str) -> AppResult<Uuid> {
    let (carrier, previous) = match &resolved.node {
        Some(node) if node.is_carrier() => return Ok(node.id),
        Some(node) => (node.id, node.acl_node_id),
        None => {
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO nodes (tenant_id, id, path, kind, acl_node_id, created_by, modified_by)
                 VALUES ($1, $2, $3, 'dir', $2, $4, $4)",
            )
            .bind(tenant)
            .bind(id)
            .bind(resolved.physical.as_str())
            .bind(actor)
            .execute(&mut *conn)
            .await?;
            (id, resolved.carrier_id)
        }
    };
    sqlx::query("UPDATE nodes SET acl_node_id = id WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(carrier)
        .execute(&mut *conn)
        .await?;
    repoint_descendants(conn, tenant, &resolved.physical, previous, carrier).await?;
    Ok(carrier)
}

async fn repoint_descendants(conn: &mut PgConnection, tenant: Uuid, root: &FsPath, from: Uuid, to: Uuid) -> AppResult<()> {
    let (lo, hi) = root.descendant_bounds();
    sqlx::query(
        "UPDATE nodes SET acl_node_id = $4
         WHERE tenant_id = $1 AND path > $2 AND path < $3 AND acl_node_id = $5",
    )
    .bind(tenant)
    .bind(lo)
    .bind(hi)
    .bind(to)
    .bind(from)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn unmake_carrier_locked(conn: &mut PgConnection, tenant: Uuid, node: &NodeRow, parent_carrier: Uuid) -> AppResult<()> {
    repoint_descendants(conn, tenant, &node.fs_path(), node.id, parent_carrier).await?;
    sqlx::query("UPDATE nodes SET acl_node_id = $3 WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(node.id)
        .bind(parent_carrier)
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM acl_entries WHERE tenant_id = $1 AND acl_node_id = $2")
        .bind(tenant)
        .bind(node.id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

pub async fn parent_carrier(conn: &mut PgConnection, tenant: Uuid, physical: &FsPath, max_hops: u8) -> AppResult<Uuid> {
    let parent = physical.parent().ok_or_else(|| AppError::invalid_request("the root has no parent"))?;
    Ok(resolve(conn, tenant, &parent, FollowFinal::Yes, max_hops).await?.carrier_id)
}

async fn replace_entries(conn: &mut PgConnection, tenant: Uuid, carrier: Uuid, entries: &[AclEntry], actor: &str) -> AppResult<()> {
    sqlx::query("DELETE FROM acl_entries WHERE tenant_id = $1 AND acl_node_id = $2")
        .bind(tenant)
        .bind(carrier)
        .execute(&mut *conn)
        .await?;
    for entry in entries {
        sqlx::query(
            "INSERT INTO acl_entries (tenant_id, acl_node_id, principal_type, principal_id, can_read, can_write, granted_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(tenant)
        .bind(carrier)
        .bind(entry.principal_type.as_str())
        .bind(&entry.principal_id)
        .bind(entry.can_read)
        .bind(entry.can_write)
        .bind(actor)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn load_entries(conn: &mut PgConnection, tenant: Uuid, carrier: Uuid) -> AppResult<Vec<AclEntry>> {
    let rows: Vec<(String, String, bool, bool)> = sqlx::query_as(
        "SELECT principal_type, principal_id, can_read, can_write FROM acl_entries
         WHERE tenant_id = $1 AND acl_node_id = $2 ORDER BY principal_type, principal_id",
    )
    .bind(tenant)
    .bind(carrier)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(kind, principal_id, can_read, can_write)| AclEntry {
            principal_type: match kind.as_str() {
                "user" => PrincipalType::User,
                "group" => PrincipalType::Group,
                _ => PrincipalType::Tenant,
            },
            principal_id,
            can_read,
            can_write,
        })
        .collect())
}

fn acl_audit_context(request: &RequestContext, entries: &[AclEntry]) -> RequestContext {
    RequestContext {
        context: Some(json!({ "acl_entries": entries, "caller_context": request.context })),
        ..request.clone()
    }
}

fn require_admin_within_paths(caller: &Caller, resolved: &Resolved) -> AppResult<()> {
    caller.require_admin()?;
    if !super::access::paths_allow(caller, &[&resolved.requested, &resolved.physical]) {
        return Err(AppError::forbidden("path is outside the token's allowed paths"));
    }
    Ok(())
}

pub async fn set_acl(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    path: &FsPath,
    entries: &[AclEntry],
) -> AppResult<AclResponse> {
    validate_entries(entries)?;
    let hops = state.config.limits.max_link_hops;
    for _ in 0..MAX_RESOLVE_RETRIES {
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(resolved) = resolve_and_lock(&mut tx, tenant, path, FollowFinal::Yes, hops).await? else {
            tx.rollback().await?;
            continue;
        };
        require_admin_within_paths(caller, &resolved)?;
        let carrier = make_carrier_locked(&mut tx, tenant, &resolved, &request.actor).await?;
        replace_entries(&mut tx, tenant, carrier, entries, &request.actor).await?;
        record_change(
            &mut tx,
            tenant,
            &acl_audit_context(request, entries),
            &ChangeRecord {
                node_id: carrier,
                op: ChangeOp::Acl,
                path: &resolved.physical,
                old_path: None,
                acl_node_id: carrier,
                old_acl_node_id: None,
                content_sha256: None,
                size_bytes: None,
            },
        )
        .await?;
        tx.commit().await?;
        return Ok(AclResponse {
            path: path.clone(),
            carrier_path: resolved.physical,
            carrier_id: carrier,
            explicit: true,
            entries: entries.to_vec(),
        });
    }
    Err(AppError::unavailable("the path kept changing; retry"))
}

pub async fn remove_acl(state: &AppState, tenant: Uuid, caller: &Caller, request: &RequestContext, path: &FsPath) -> AppResult<()> {
    if path.is_root() {
        return Err(AppError::invalid_request("the root is always a carrier"));
    }
    let hops = state.config.limits.max_link_hops;
    for _ in 0..MAX_RESOLVE_RETRIES {
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(resolved) = resolve_and_lock(&mut tx, tenant, path, FollowFinal::Yes, hops).await? else {
            tx.rollback().await?;
            continue;
        };
        require_admin_within_paths(caller, &resolved)?;
        let node = resolved.node.clone().filter(NodeRow::is_carrier).ok_or_else(|| AppError::invalid_request("path is not an ACL carrier"))?;
        let parent = parent_carrier(&mut tx, tenant, &resolved.physical, hops).await?;
        unmake_carrier_locked(&mut tx, tenant, &node, parent).await?;
        remove_anchor_if_unused(&mut tx, tenant, &node).await?;
        record_change(
            &mut tx,
            tenant,
            &acl_audit_context(request, &[]),
            &ChangeRecord {
                node_id: node.id,
                op: ChangeOp::Acl,
                path: &resolved.physical,
                old_path: None,
                acl_node_id: parent,
                old_acl_node_id: Some(node.id),
                content_sha256: None,
                size_bytes: None,
            },
        )
        .await?;
        tx.commit().await?;
        return Ok(());
    }
    Err(AppError::unavailable("the path kept changing; retry"))
}

/// An anchor exists only to carry an ACL, a snapshot policy, or be a link target.
async fn remove_anchor_if_unused(conn: &mut PgConnection, tenant: Uuid, node: &NodeRow) -> AppResult<()> {
    if node.kind != "dir" || node.snapshots.is_some() {
        return Ok(());
    }
    let targeted: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM nodes WHERE tenant_id = $1 AND target_id = $2)")
        .bind(tenant)
        .bind(node.id)
        .fetch_one(&mut *conn)
        .await?;
    if !targeted {
        sqlx::query("DELETE FROM nodes WHERE tenant_id = $1 AND id = $2")
            .bind(tenant)
            .bind(node.id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

pub async fn get_acl(state: &AppState, tenant: Uuid, caller: &Caller, path: &FsPath) -> AppResult<AclResponse> {
    let mut tx = state.db.tenant_tx(tenant).await?;
    let resolved = resolve(&mut tx, tenant, path, FollowFinal::Yes, state.config.limits.max_link_hops).await?;
    require_admin_within_paths(caller, &resolved)?;
    let carrier = fetch_node(&mut tx, tenant, resolved.carrier_id).await?;
    let entries = load_entries(&mut tx, tenant, carrier.id).await?;
    Ok(AclResponse {
        path: path.clone(),
        carrier_path: carrier.fs_path(),
        carrier_id: carrier.id,
        explicit: resolved.node.as_ref().is_some_and(|n| n.id == carrier.id),
        entries,
    })
}
```

Add `pub mod acl;` to `store/mod.rs`. In `audit.rs`, add `#[derive(Clone)]` to `RequestContext` if Plan 1 didn't (it already has `Clone`).

- [ ] **Step 6: Add the ACL endpoints**

Append to `src/api/admin.rs`:

```rust
use mindmount_proto::api::{AclResponse, ReadableIdsResponse, SetAclRequest};
use mindmount_proto::path::FsPath;
use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode};
use serde::Deserialize;

use super::headers::{CONTEXT_HEADER, json_header};
use crate::store::access::readable_carrier_ids;
use crate::store::acl::{get_acl, remove_acl, set_acl};
use crate::store::audit::RequestContext;

#[derive(Deserialize)]
pub struct PathQuery {
    pub path: String,
}

pub fn parse_query_path(raw: &str) -> AppResult<FsPath> {
    FsPath::parse(raw).map_err(AppError::invalid_path)
}

pub fn request_context(state: &AppState, caller: &Caller, headers: &HeaderMap) -> AppResult<RequestContext> {
    let context = json_header(headers, CONTEXT_HEADER, state.config.limits.context_header_max_bytes)?;
    Ok(RequestContext::new(caller, context))
}

pub async fn put_acl(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<SetAclRequest>,
) -> AppResult<Json<AclResponse>> {
    caller.require_admin()?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    Ok(Json(set_acl(&state, tenant, &caller, &request, &body.path, &body.entries).await?))
}

pub async fn delete_acl(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Query(query): Query<PathQuery>,
) -> AppResult<StatusCode> {
    caller.require_admin()?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    remove_acl(&state, tenant, &caller, &request, &parse_query_path(&query.path)?).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn read_acl(State(state): State<AppState>, caller: Caller, Query(query): Query<PathQuery>) -> AppResult<Json<AclResponse>> {
    caller.require_admin()?;
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(get_acl(&state, tenant, &caller, &parse_query_path(&query.path)?).await?))
}

pub async fn readable_ids(State(state): State<AppState>, caller: Caller) -> AppResult<Json<ReadableIdsResponse>> {
    caller.require_read()?;
    let tenant = state.tenant_id(&caller).await?;
    let mut tx = state.db.tenant_tx(tenant).await?;
    let ids = readable_carrier_ids(&mut tx, tenant, &caller).await?;
    Ok(Json(match ids {
        None => ReadableIdsResponse { all: true, ids: Vec::new() },
        Some(ids) => ReadableIdsResponse { all: false, ids },
    }))
}
```

Routes in `src/api/mod.rs`:

```rust
    .route("/v1/acl", get(admin::read_acl).put(admin::put_acl).delete(admin::delete_acl))
    .route("/v1/acl/readable-ids", get(admin::readable_ids))
```

- [ ] **Step 7: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test acl`
Expected: 6 tests pass.

- [ ] **Step 8: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): ACL endpoints with propagation that preserves nested carriers

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 3: Anchors and snapshot policy

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (add `PutAnchorRequest`)
- Create: `crates/mindmount-server/src/store/anchors.rs`; modify `src/store/mod.rs`
- Modify: `src/api/admin.rs`, `src/api/mod.rs`
- Create: `crates/mindmount-server/tests/anchors.rs`

**Interfaces:**
- Produces:
  - Proto: `PutAnchorRequest { path: FsPath, snapshots: Option<bool> }`.
  - `store::anchors::insert_anchor(conn, tenant, physical: &FsPath, acl_node_id: Uuid, snapshots: Option<bool>, actor: &str) -> AppResult<Uuid>`
  - `store::anchors::put_anchor(state, tenant, caller, request, path, snapshots: Option<bool>) -> AppResult<EntryMeta>`
  - `store::anchors::delete_anchor(state, tenant, caller, request, path) -> AppResult<()>`
  - Routes (both `fs:admin`):
    - `PUT /v1/anchors` with body `PutAnchorRequest`. It creates the anchor, or sets its `snapshots`, and returns `EntryMeta`.
    - `DELETE /v1/anchors?path=`. Rejected for the root, for a non-anchor, or while links target it. A carrier anchor's nodes fall back to the parent carrier first.
  - Audit op `policy`, with context `{"snapshots": …}`.

- [ ] **Step 1: Write the failing tests**

`tests/anchors.rs`:

```rust
mod common;

use mindmount_proto::api::{AclEntry, PrincipalType, PutAnchorRequest, SetAclRequest};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use common::{TestApp, assert_carrier_invariant};
use reqwest::Method;

async fn put_anchor(app: &TestApp, path: &str, snapshots: Option<bool>) -> reqwest::Response {
    let body = PutAnchorRequest { path: FsPath::parse(path).unwrap(), snapshots };
    app.root().request(Method::PUT, "/v1/anchors").json(&body).send().await.unwrap()
}

async fn delete_anchor(app: &TestApp, path: &str) -> reqwest::Response {
    app.root().request(Method::DELETE, "/v1/anchors").query(&[("path", path)]).send().await.unwrap()
}

async fn snapshot_count(app: &TestApp) -> i64 {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT count(*) FROM snapshots").fetch_one(&mut *tx).await.unwrap()
}

#[tokio::test]
async fn snapshot_policy_is_inherited_and_overridable() {
    let app = TestApp::spawn().await;
    let created = put_anchor(&app, "/notes", Some(true)).await;
    assert_eq!(created.status(), 200);
    assert!(!created.json::<EntryMeta>().await.unwrap().implicit);
    put_anchor(&app, "/notes/raw", Some(false)).await;

    app.root().put_text("/notes/a.md", "x").await;
    app.root().put_text("/notes/raw/b.md", "x").await;
    app.root().put_text("/elsewhere.md", "x").await;
    assert_eq!(snapshot_count(&app).await, 1);
}

#[tokio::test]
async fn deleting_a_carrier_anchor_restores_inheritance() {
    let app = TestApp::spawn().await;
    app.root().put_text("/team/x.md", "x").await;
    let acl = SetAclRequest {
        path: FsPath::parse("/team").unwrap(),
        entries: vec![AclEntry { principal_type: PrincipalType::User, principal_id: "bob".into(), can_read: true, can_write: true }],
    };
    app.root().request(Method::PUT, "/v1/acl").json(&acl).send().await.unwrap();
    assert_eq!(app.user("alice").get_file("/team/x.md").await.status(), 404);

    assert_eq!(delete_anchor(&app, "/team").await.status(), 204);
    assert_eq!(app.user("alice").get_file("/team/x.md").await.status(), 200);
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn invalid_anchor_operations() {
    let app = TestApp::spawn().await;
    app.root().put_text("/f.md", "x").await;
    assert_eq!(put_anchor(&app, "/f.md", None).await.status(), 400);
    assert_eq!(delete_anchor(&app, "/").await.status(), 400);
    assert_eq!(delete_anchor(&app, "/f.md").await.status(), 400);
    let body = PutAnchorRequest { path: FsPath::parse("/x").unwrap(), snapshots: None };
    let forbidden = app.user("alice").request(Method::PUT, "/v1/anchors").json(&body).send().await.unwrap();
    assert_eq!(forbidden.status(), 403);
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test anchors`
Expected: compile errors (`PutAnchorRequest` missing).

- [ ] **Step 3: Add the proto type**

Append to `crates/mindmount-proto/src/api.rs`:

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PutAnchorRequest {
    pub path: FsPath,
    /// `Some(true|false)` sets the subtree policy; `None` inherits.
    pub snapshots: Option<bool>,
}
```

- [ ] **Step 4: Implement `store/anchors.rs`**

```rust
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::paths_allow;
use super::acl::{parent_carrier, unmake_carrier_locked};
use super::audit::{ChangeOp, ChangeRecord, RequestContext, record_change};
use super::files::{fetch_node, resolve_and_lock};
use super::resolver::FollowFinal;
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

const MAX_RESOLVE_RETRIES: usize = 3;

pub async fn insert_anchor(
    conn: &mut PgConnection,
    tenant: Uuid,
    physical: &FsPath,
    acl_node_id: Uuid,
    snapshots: Option<bool>,
    actor: &str,
) -> AppResult<Uuid> {
    Ok(sqlx::query_scalar(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, snapshots, created_by, modified_by)
         VALUES ($1, $2, 'dir', $3, $4, $5, $5) RETURNING id",
    )
    .bind(tenant)
    .bind(physical.as_str())
    .bind(acl_node_id)
    .bind(snapshots)
    .bind(actor)
    .fetch_one(&mut *conn)
    .await?)
}

fn require_admin_for(caller: &Caller, paths: &[&FsPath]) -> AppResult<()> {
    caller.require_admin()?;
    if !paths_allow(caller, paths) {
        return Err(AppError::forbidden("path is outside the token's allowed paths"));
    }
    Ok(())
}

async fn audit_policy(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    node_id: Uuid,
    path: &FsPath,
    acl_node_id: Uuid,
    snapshots: Option<bool>,
) -> AppResult<()> {
    let request = RequestContext {
        context: Some(json!({ "snapshots": snapshots, "caller_context": request.context })),
        ..request.clone()
    };
    record_change(
        conn,
        tenant,
        &request,
        &ChangeRecord {
            node_id,
            op: ChangeOp::Policy,
            path,
            old_path: None,
            acl_node_id,
            old_acl_node_id: None,
            content_sha256: None,
            size_bytes: None,
        },
    )
    .await?;
    Ok(())
}

pub async fn put_anchor(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    path: &FsPath,
    snapshots: Option<bool>,
) -> AppResult<EntryMeta> {
    let hops = state.config.limits.max_link_hops;
    for _ in 0..MAX_RESOLVE_RETRIES {
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(resolved) = resolve_and_lock(&mut tx, tenant, path, FollowFinal::Yes, hops).await? else {
            tx.rollback().await?;
            continue;
        };
        require_admin_for(caller, &[&resolved.requested, &resolved.physical])?;
        let id = match &resolved.node {
            Some(node) if node.kind != "dir" => return Err(AppError::invalid_request("path is not a folder")),
            Some(node) => {
                sqlx::query("UPDATE nodes SET snapshots = $3, modified_by = $4, modified_at = now() WHERE tenant_id = $1 AND id = $2")
                    .bind(tenant)
                    .bind(node.id)
                    .bind(snapshots)
                    .bind(&request.actor)
                    .execute(&mut *tx)
                    .await?;
                node.id
            }
            None => insert_anchor(&mut tx, tenant, &resolved.physical, resolved.carrier_id, snapshots, &request.actor).await?,
        };
        let node = fetch_node(&mut tx, tenant, id).await?;
        audit_policy(&mut tx, tenant, request, id, &resolved.physical, node.acl_node_id, snapshots).await?;
        tx.commit().await?;
        return Ok(node.to_entry(path, true));
    }
    Err(AppError::unavailable("the path kept changing; retry"))
}

pub async fn delete_anchor(state: &AppState, tenant: Uuid, caller: &Caller, request: &RequestContext, path: &FsPath) -> AppResult<()> {
    if path.is_root() {
        return Err(AppError::invalid_request("the root anchor cannot be removed"));
    }
    let hops = state.config.limits.max_link_hops;
    for _ in 0..MAX_RESOLVE_RETRIES {
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(resolved) = resolve_and_lock(&mut tx, tenant, path, FollowFinal::Yes, hops).await? else {
            tx.rollback().await?;
            continue;
        };
        require_admin_for(caller, &[&resolved.requested, &resolved.physical])?;
        let node = resolved.node.clone().filter(|n| n.kind == "dir").ok_or_else(|| AppError::invalid_request("path is not an anchor"))?;
        let targeted: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM nodes WHERE tenant_id = $1 AND target_id = $2)")
            .bind(tenant)
            .bind(node.id)
            .fetch_one(&mut *tx)
            .await?;
        if targeted {
            return Err(AppError::invalid_request("links point at this anchor; delete them first"));
        }
        let parent = parent_carrier(&mut tx, tenant, &resolved.physical, hops).await?;
        if node.is_carrier() {
            unmake_carrier_locked(&mut tx, tenant, &node, parent).await?;
        }
        sqlx::query("DELETE FROM nodes WHERE tenant_id = $1 AND id = $2")
            .bind(tenant)
            .bind(node.id)
            .execute(&mut *tx)
            .await?;
        audit_policy(&mut tx, tenant, request, node.id, &resolved.physical, parent, None).await?;
        tx.commit().await?;
        return Ok(());
    }
    Err(AppError::unavailable("the path kept changing; retry"))
}
```

Add `pub mod anchors;` to `store/mod.rs`.

- [ ] **Step 5: Add the handlers and routes**

Append to `src/api/admin.rs`:

```rust
use mindmount_proto::api::PutAnchorRequest;
use mindmount_proto::types::EntryMeta;

use crate::store::anchors::{delete_anchor, put_anchor};

pub async fn put_anchor_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<PutAnchorRequest>,
) -> AppResult<Json<EntryMeta>> {
    caller.require_admin()?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    Ok(Json(put_anchor(&state, tenant, &caller, &request, &body.path, body.snapshots).await?))
}

pub async fn delete_anchor_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Query(query): Query<PathQuery>,
) -> AppResult<StatusCode> {
    caller.require_admin()?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    delete_anchor(&state, tenant, &caller, &request, &parse_query_path(&query.path)?).await?;
    Ok(StatusCode::NO_CONTENT)
}
```

Route in `src/api/mod.rs`:

```rust
    .route("/v1/anchors", axum::routing::put(admin::put_anchor_handler).delete(admin::delete_anchor_handler))
```

- [ ] **Step 6: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test anchors`
Expected: 3 tests pass.

- [ ] **Step 7: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): anchors and snapshot policy endpoints

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4: Links

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (add `CreateLinkRequest`)
- Create: `crates/mindmount-server/src/store/links.rs`; modify `src/store/mod.rs`
- Modify: `src/api/admin.rs`, `src/api/mod.rs`
- Create: `crates/mindmount-server/tests/links.rs`

**Interfaces:**
- Produces:
  - Proto: `CreateLinkRequest { path: FsPath, target: FsPath, #[serde(default)] traverse: bool }`.
  - `store::links::create_link(state, tenant, caller, request, path, target, traverse) -> AppResult<EntryMeta>`
  - `store::links::delete_link(state, tenant, caller, request, path) -> AppResult<()>`
  - Routes (both `fs:admin`): `POST /v1/links` (`201`, `EntryMeta` with `link_target`) and `DELETE /v1/links?path=` (`204`).
- Rules (spec invariants 1–3):
  - The target is resolved with links followed, so a link to a link stores the final target.
  - The target must be a file or a folder. A folder without a row gets an anchor; a path with nothing under it is `not_found`.
  - The link path must be empty (no node, no descendants), otherwise `already_exists`.
  - A link whose physical path is inside its target is `invalid_request`.
  - Locks: exclusive on the link's physical path; shared on its ancestors, on the target's ancestors, and on the target's physical path. When the target is an implicit folder (an anchor will be created), the target's physical path is locked exclusively instead. Both paths are re-resolved after locking. The target-ancestor locks serialize link creation against an ACL change on a folder above the target, so the new anchor never records a stale carrier. The exclusive lock on an implicit target serializes two creations that would both create its anchor.

- [ ] **Step 1: Write the failing tests**

`tests/links.rs`:

```rust
mod common;

use mindmount_proto::api::CreateLinkRequest;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};
use common::TestApp;
use reqwest::Method;

async fn link(app: &TestApp, path: &str, target: &str, traverse: bool) -> reqwest::Response {
    let body = CreateLinkRequest { path: FsPath::parse(path).unwrap(), target: FsPath::parse(target).unwrap(), traverse };
    app.root().request(Method::POST, "/v1/links").json(&body).send().await.unwrap()
}

async fn target_path_of(app: &TestApp, path: &str) -> String {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT t.path FROM nodes l JOIN nodes t ON t.id = l.target_id WHERE l.path = $1")
        .bind(path)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
}

#[tokio::test]
async fn folder_link_creates_an_anchor_and_reads_through() {
    let app = TestApp::spawn().await;
    app.root().put_text("/conv/c1/t.md", "hello").await;
    let created = link(&app, "/me/c1", "/conv/c1", true).await;
    assert_eq!(created.status(), 201);
    let entry: EntryMeta = created.json().await.unwrap();
    assert_eq!(entry.kind, NodeKind::Link);
    assert_eq!(entry.link_target.unwrap().as_str(), "/conv/c1");
    assert_eq!(entry.traverse, Some(true));
    assert_eq!(app.root().get_file("/me/c1/t.md").await.text().await.unwrap(), "hello");
}

#[tokio::test]
async fn link_to_a_link_is_flattened() {
    let app = TestApp::spawn().await;
    app.root().put_text("/real/f.md", "x").await;
    link(&app, "/a", "/real", false).await;
    assert_eq!(link(&app, "/b", "/a", false).await.status(), 201);
    assert_eq!(target_path_of(&app, "/b").await, "/real");
}

#[tokio::test]
async fn invalid_links_are_rejected() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a/f.md", "x").await;
    assert_eq!(link(&app, "/a/sub/l", "/a", false).await.status(), 400, "target is an ancestor");
    assert_eq!(link(&app, "/l", "/missing", false).await.status(), 404);
    app.root().put_text("/taken.md", "x").await;
    assert_eq!(link(&app, "/taken.md", "/a", false).await.status(), 409);
    assert_eq!(link(&app, "/a", "/a/f.md", false).await.status(), 409, "path has descendants");

    let body = CreateLinkRequest { path: FsPath::parse("/x").unwrap(), target: FsPath::parse("/a").unwrap(), traverse: false };
    let forbidden = app.user("alice").request(Method::POST, "/v1/links").json(&body).send().await.unwrap();
    assert_eq!(forbidden.status(), 403);
}

#[tokio::test]
async fn concurrent_links_to_one_implicit_folder_share_one_anchor() {
    let app = TestApp::spawn().await;
    app.root().put_text("/shared/doc.md", "x").await;
    let (first, second) = tokio::join!(link(&app, "/l1", "/shared", false), link(&app, "/l2", "/shared", false));
    assert_eq!(first.status(), 201);
    assert_eq!(second.status(), 201);

    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let anchors: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes WHERE path = '/shared' AND kind = 'dir'")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(anchors, 1);
    assert_eq!(target_path_of(&app, "/l1").await, "/shared");
    assert_eq!(target_path_of(&app, "/l2").await, "/shared");
}

#[tokio::test]
async fn deleting_a_link_keeps_the_target() {
    let app = TestApp::spawn().await;
    app.root().put_text("/real.md", "x").await;
    link(&app, "/alias.md", "/real.md", false).await;
    let deleted = app.root().request(Method::DELETE, "/v1/links").query(&[("path", "/alias.md")]).send().await.unwrap();
    assert_eq!(deleted.status(), 204);
    assert_eq!(app.root().get_file("/alias.md").await.status(), 404);
    assert_eq!(app.root().get_file("/real.md").await.status(), 200);
    let not_a_link = app.root().request(Method::DELETE, "/v1/links").query(&[("path", "/real.md")]).send().await.unwrap();
    assert_eq!(not_a_link.status(), 400);
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test links`
Expected: compile errors (`CreateLinkRequest` missing).

- [ ] **Step 3: Add the proto type**

Append to `crates/mindmount-proto/src/api.rs`:

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateLinkRequest {
    pub path: FsPath,
    pub target: FsPath,
    /// Whether tree/glob/grep descend into this link. Defaults to false.
    #[serde(default)]
    pub traverse: bool,
}
```

- [ ] **Step 4: Implement `store/links.rs`**

```rust
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use serde_json::json;
use uuid::Uuid;

use super::access::paths_allow;
use super::anchors::insert_anchor;
use super::audit::{ChangeOp, ChangeRecord, RequestContext, record_change};
use super::files::{fetch_node, has_descendants, resolve_and_lock};
use super::locks::lock_paths;
use super::resolver::{FollowFinal, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

const MAX_RESOLVE_RETRIES: usize = 3;

pub async fn create_link(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    path: &FsPath,
    target: &FsPath,
    traverse: bool,
) -> AppResult<EntryMeta> {
    let hops = state.config.limits.max_link_hops;
    for _ in 0..MAX_RESOLVE_RETRIES {
        let mut tx = state.db.tenant_tx(tenant).await?;
        let target_first = resolve(&mut tx, tenant, target, FollowFinal::Yes, hops).await?;
        let link_first = resolve(&mut tx, tenant, path, FollowFinal::No, hops).await?;
        let materializes_anchor = target_first.node.is_none();
        let mut exclusive = vec![link_first.physical.clone()];
        let mut shared = link_first.physical.ancestors();
        shared.extend(target_first.physical.ancestors());
        if materializes_anchor {
            exclusive.push(target_first.physical.clone());
        } else {
            shared.push(target_first.physical.clone());
        }
        lock_paths(&mut tx, tenant, &exclusive, &shared).await?;
        let target_res = resolve(&mut tx, tenant, target, FollowFinal::Yes, hops).await?;
        let link_res = resolve(&mut tx, tenant, path, FollowFinal::No, hops).await?;
        let moved = target_res.physical != target_first.physical || link_res.physical != link_first.physical;
        let anchor_unlocked = target_res.node.is_none() && !materializes_anchor;
        if moved || anchor_unlocked {
            tx.rollback().await?;
            continue;
        }

        caller.require_admin()?;
        if !paths_allow(caller, &[path, &link_res.physical, target, &target_res.physical]) {
            return Err(AppError::forbidden("path is outside the token's allowed paths"));
        }
        if link_res.node.is_some() || has_descendants(&mut tx, tenant, &link_res.physical).await? {
            return Err(AppError::already_exists(path));
        }
        if link_res.physical.is_same_or_descendant_of(&target_res.physical) {
            return Err(AppError::invalid_request("a link cannot target one of its own ancestors"));
        }
        let target_id = match &target_res.node {
            Some(node) => node.id,
            None if has_descendants(&mut tx, tenant, &target_res.physical).await? => {
                insert_anchor(&mut tx, tenant, &target_res.physical, target_res.carrier_id, None, &request.actor).await?
            }
            None => return Err(AppError::not_found(target)),
        };

        let link_id: Uuid = sqlx::query_scalar(
            "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
             VALUES ($1, $2, 'link', $3, $4, $5, $6, $6) RETURNING id",
        )
        .bind(tenant)
        .bind(link_res.physical.as_str())
        .bind(target_id)
        .bind(traverse)
        .bind(link_res.carrier_id)
        .bind(&request.actor)
        .fetch_one(&mut *tx)
        .await?;
        let audit = RequestContext {
            context: Some(json!({ "target": target_res.physical, "traverse": traverse, "caller_context": request.context })),
            ..request.clone()
        };
        record_change(
            &mut tx,
            tenant,
            &audit,
            &ChangeRecord {
                node_id: link_id,
                op: ChangeOp::Link,
                path: &link_res.physical,
                old_path: None,
                acl_node_id: link_res.carrier_id,
                old_acl_node_id: None,
                content_sha256: None,
                size_bytes: None,
            },
        )
        .await?;
        let node = fetch_node(&mut tx, tenant, link_id).await?;
        tx.commit().await?;
        return Ok(node.to_entry(path, true));
    }
    Err(AppError::unavailable("the paths kept changing; retry"))
}

pub async fn delete_link(state: &AppState, tenant: Uuid, caller: &Caller, request: &RequestContext, path: &FsPath) -> AppResult<()> {
    let hops = state.config.limits.max_link_hops;
    for _ in 0..MAX_RESOLVE_RETRIES {
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(resolved) = resolve_and_lock(&mut tx, tenant, path, FollowFinal::No, hops).await? else {
            tx.rollback().await?;
            continue;
        };
        caller.require_admin()?;
        if !paths_allow(caller, &[&resolved.requested, &resolved.physical]) {
            return Err(AppError::forbidden("path is outside the token's allowed paths"));
        }
        let node = match &resolved.node {
            Some(node) if node.kind == "link" => node.clone(),
            Some(_) => return Err(AppError::invalid_request("path is not a link")),
            None => return Err(AppError::not_found(path)),
        };
        sqlx::query("DELETE FROM nodes WHERE tenant_id = $1 AND id = $2")
            .bind(tenant)
            .bind(node.id)
            .execute(&mut *tx)
            .await?;
        record_change(
            &mut tx,
            tenant,
            request,
            &ChangeRecord {
                node_id: node.id,
                op: ChangeOp::Unlink,
                path: &resolved.physical,
                old_path: None,
                acl_node_id: node.acl_node_id,
                old_acl_node_id: None,
                content_sha256: None,
                size_bytes: None,
            },
        )
        .await?;
        tx.commit().await?;
        return Ok(());
    }
    Err(AppError::unavailable("the path kept changing; retry"))
}
```

`paths_allow` takes `&[&FsPath]`. Every path argument here is already an `&FsPath`.

Add `pub mod links;` to `store/mod.rs`.

- [ ] **Step 5: Add the handlers and routes**

Append to `src/api/admin.rs`:

```rust
use mindmount_proto::api::CreateLinkRequest;

use crate::store::links::{create_link, delete_link};

pub async fn create_link_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<CreateLinkRequest>,
) -> AppResult<(StatusCode, Json<EntryMeta>)> {
    caller.require_admin()?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    let entry = create_link(&state, tenant, &caller, &request, &body.path, &body.target, body.traverse).await?;
    Ok((StatusCode::CREATED, Json(entry)))
}

pub async fn delete_link_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Query(query): Query<PathQuery>,
) -> AppResult<StatusCode> {
    caller.require_admin()?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    delete_link(&state, tenant, &caller, &request, &parse_query_path(&query.path)?).await?;
    Ok(StatusCode::NO_CONTENT)
}
```

Route:

```rust
    .route("/v1/links", axum::routing::post(admin::create_link_handler).delete(admin::delete_link_handler))
```

- [ ] **Step 6: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test links`
Expected: 5 tests pass.

- [ ] **Step 7: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): admin-managed file and folder links with flattening

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 5: Move files and folders

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (add `MoveRequest`, `MoveResponse`)
- Modify: `crates/mindmount-server/src/store/files.rs`: extract `delete_file_locked` from Plan 1's `delete_file`.
- Create: `crates/mindmount-server/src/store/moves.rs`; modify `src/store/mod.rs`
- Create: `crates/mindmount-server/src/api/tree_ops.rs`; modify `src/api/mod.rs`
- Create: `crates/mindmount-server/tests/moves.rs`

**Interfaces:**
- Produces:
  - Proto: `MoveRequest { from: FsPath, to: FsPath, #[serde(default)] overwrite: bool }`, `MoveResponse { from: FsPath, to: FsPath, moved: u64 }`.
  - `store::files::delete_file_locked(conn, tenant, request, node: &NodeRow, physical: &FsPath) -> AppResult<()>`: deletes one file, plus `delete` and `unlink` audit rows. Plan 1's `delete_file` now calls it.
  - `store::moves::move_path(state, tenant, caller, request, from, to, overwrite) -> AppResult<MoveResponse>`
  - `store::moves::LINKS_IN_SUBTREE_SQL` and `store::moves::LINKS_INTO_SUBTREE_SQL` (`pub const`, binds `$1` tenant, `$2` root, `$3`/`$4` descendant bounds). Plan 3's query-plan tests `EXPLAIN` both.
  - Route `POST /v1/move` (`fs:write`).
- Rules (spec "Move"):
  - Locks: exclusive on both physical paths, shared on their ancestors, then re-resolve.
  - Rejected: moving into itself, or moving the root (`invalid_request`); a destination that exists (`already_exists`) unless `overwrite` and file-onto-file.
  - All or nothing: every carrier in the moved subtree, and the destination, must be writable (`forbidden`).
  - Moved nodes whose carrier lies outside the subtree take the destination's carrier; carriers inside the subtree keep their entries.
  - Overwrite replaces the destination file like a Unix rename: if the replaced file was its own carrier, its entries go with it, and the moved file inherits from the destination folder.
  - Every rebased path must stay within `MAX_PATH_BYTES` (`invalid_path`, checked before anything changes).
  - Ordinary writers may move subtrees that contain links and anchors. Invariant 4 guards creating links, anchors, ACLs and policy, which widen access. A move only relocates them: content stays governed by each target's carrier, and inner carriers keep their entries. Every carrier in the subtree must still be writable.
  - A move that leaves a link inside its target is `invalid_request` and is rolled back. The check runs `LINKS_IN_SUBTREE_SQL` and `LINKS_INTO_SUBTREE_SQL`, each driven by one `(tenant_id, path)` range, and compares the paths in Rust.
  - One `move` audit row per node, recording `path`, `old_path`, `acl_node_id` and `old_acl_node_id`.

- [ ] **Step 1: Write the failing tests**

`tests/moves.rs`:

```rust
mod common;

use mindmount_proto::api::{AclEntry, CreateLinkRequest, MoveRequest, MoveResponse, PrincipalType, SetAclRequest};
use mindmount_proto::path::FsPath;
use common::{TestApp, assert_carrier_invariant};
use reqwest::Method;

fn p(raw: &str) -> FsPath {
    FsPath::parse(raw).unwrap()
}

async fn mv(app: &TestApp, from: &str, to: &str, overwrite: bool) -> reqwest::Response {
    let body = MoveRequest { from: p(from), to: p(to), overwrite };
    app.root().request(Method::POST, "/v1/move").json(&body).send().await.unwrap()
}

async fn acl(app: &TestApp, path: &str, user: &str, write: bool) {
    let body = SetAclRequest {
        path: p(path),
        entries: vec![AclEntry { principal_type: PrincipalType::User, principal_id: user.into(), can_read: true, can_write: write }],
    };
    app.root().request(Method::PUT, "/v1/acl").json(&body).send().await.unwrap();
}

async fn count(app: &TestApp, sql: &str) -> i64 {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar(sql).fetch_one(&mut *tx).await.unwrap()
}

#[tokio::test]
async fn renames_a_file_with_audit() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "x").await;
    let response = mv(&app, "/a.md", "/b/c.md", false).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<MoveResponse>().await.unwrap().moved, 1);
    assert_eq!(app.root().get_file("/b/c.md").await.text().await.unwrap(), "x");
    assert_eq!(app.root().get_file("/a.md").await.status(), 404);
    assert_eq!(count(&app, "SELECT count(*) FROM changes WHERE op = 'move' AND old_path = '/a.md' AND path = '/b/c.md'").await, 1);
}

#[tokio::test]
async fn folder_move_keeps_inner_carriers_and_rehomes_inherited_acls() {
    let app = TestApp::spawn().await;
    for f in ["/src/a.md", "/src/sub/b.md", "/src/locked/c.md"] {
        app.root().put_text(f, "x").await;
    }
    acl(&app, "/src/locked", "bob", true).await;
    acl(&app, "/dst", "carol", true).await;
    let response = mv(&app, "/src", "/dst/moved", false).await;
    assert_eq!(response.json::<MoveResponse>().await.unwrap().moved, 4, "3 files + the /src/locked anchor");
    assert_eq!(app.user("carol").get_file("/dst/moved/a.md").await.status(), 200, "inherited from destination");
    assert_eq!(app.user("carol").get_file("/dst/moved/locked/c.md").await.status(), 404, "inner carrier kept");
    assert_eq!(app.user("bob").get_file("/dst/moved/locked/c.md").await.status(), 200);
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn rejects_bad_moves() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a/x.md", "x").await;
    app.root().put_text("/b.md", "x").await;
    app.root().put_text("/c.md", "y").await;
    assert_eq!(mv(&app, "/a", "/a/inside", false).await.status(), 400);
    assert_eq!(mv(&app, "/b.md", "/c.md", false).await.status(), 409);
    assert_eq!(mv(&app, "/a", "/c.md", true).await.status(), 409, "overwrite is file onto file only");
    assert_eq!(mv(&app, "/missing", "/z", false).await.status(), 404);
    assert_eq!(mv(&app, "/b.md", "/c.md", true).await.status(), 200);
    assert_eq!(app.root().get_file("/c.md").await.text().await.unwrap(), "x");
}

#[tokio::test]
async fn all_or_nothing_when_part_of_the_subtree_is_read_only() {
    let app = TestApp::spawn().await;
    app.root().put_text("/src/ok.md", "x").await;
    app.root().put_text("/src/ro/r.md", "x").await;
    acl(&app, "/src/ro", "alice", false).await;
    let body = MoveRequest { from: p("/src"), to: p("/dst"), overwrite: false };
    let response = app.user("alice").request(Method::POST, "/v1/move").json(&body).send().await.unwrap();
    assert_eq!(response.status(), 403);
    assert_eq!(count(&app, "SELECT count(*) FROM nodes WHERE path LIKE '/src/%'").await, 3);
}

#[tokio::test]
async fn links_follow_moved_targets_and_cannot_end_inside_them() {
    let app = TestApp::spawn().await;
    app.root().put_text("/conv/c1/t.md", "hi").await;
    let link = CreateLinkRequest { path: p("/me/c1"), target: p("/conv/c1"), traverse: true };
    app.root().request(Method::POST, "/v1/links").json(&link).send().await.unwrap();
    assert_eq!(mv(&app, "/conv/c1", "/archive/c1", false).await.status(), 200);
    assert_eq!(app.root().get_file("/me/c1/t.md").await.text().await.unwrap(), "hi");

    assert_eq!(mv(&app, "/me", "/archive/c1/me", false).await.status(), 400, "link would sit inside its target");
    assert_eq!(app.root().get_file("/me/c1/t.md").await.status(), 200, "rolled back");
}

#[tokio::test]
async fn overwriting_a_file_that_is_its_own_carrier_inherits_the_destination_folder() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "new").await;
    app.root().put_text("/dst/f.md", "old").await;
    acl(&app, "/dst", "carol", true).await;
    acl(&app, "/dst/f.md", "bob", true).await;
    assert_eq!(mv(&app, "/a.md", "/dst/f.md", true).await.status(), 200);
    assert_eq!(app.user("carol").get_file("/dst/f.md").await.text().await.unwrap(), "new");
    assert_eq!(app.user("bob").get_file("/dst/f.md").await.status(), 404, "the replaced file's entries are gone");
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn rejects_a_move_whose_rebased_paths_get_too_long() {
    let app = TestApp::spawn().await;
    let deep = format!("/a{}", format!("/{}", "x".repeat(250)).repeat(15));
    app.root().put_text(&format!("{deep}/f.md"), "x").await;
    let destination = format!("/{}/{}", "y".repeat(250), "z".repeat(250));
    let response = mv(&app, "/a", &destination, false).await;
    assert_eq!(response.status(), 400);
    assert_eq!(app.root().get_file(&format!("{deep}/f.md")).await.status(), 200, "nothing moved");
}

#[tokio::test]
async fn a_writer_moves_a_folder_that_contains_a_link() {
    let app = TestApp::spawn().await;
    app.root().put_text("/real/doc.md", "hi").await;
    app.root().put_text("/work/notes.md", "x").await;
    let link = CreateLinkRequest { path: p("/work/ref"), target: p("/real"), traverse: false };
    app.root().request(Method::POST, "/v1/links").json(&link).send().await.unwrap();

    let body = MoveRequest { from: p("/work"), to: p("/archive/work"), overwrite: false };
    let response = app.user("alice").request(Method::POST, "/v1/move").json(&body).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(app.user("alice").get_file("/archive/work/ref/doc.md").await.text().await.unwrap(), "hi");
    assert_carrier_invariant(&app).await;
}
```

The `LIKE` in the test's `count` query is test-only SQL. Product queries never use `LIKE`.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test moves`
Expected: compile errors (`MoveRequest` missing).

- [ ] **Step 3: Add the proto types**

Append to `crates/mindmount-proto/src/api.rs`:

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveRequest {
    pub from: FsPath,
    pub to: FsPath,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveResponse {
    pub from: FsPath,
    pub to: FsPath,
    pub moved: u64,
}
```

- [ ] **Step 4: Extract `delete_file_locked` in `store/files.rs`**

Move the body of Plan 1's `delete_file`, from "collect links" through the audit rows, into:

```rust
/// Deletes one file row and audits `delete` plus `unlink` for every link that targeted it.
/// The caller holds the path locks and has checked access and preconditions.
pub async fn delete_file_locked(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    node: &NodeRow,
    physical: &FsPath,
) -> AppResult<()> {
    let links: Vec<LinkToFile> =
        sqlx::query_as("SELECT id, path, acl_node_id FROM nodes WHERE tenant_id = $1 AND target_id = $2")
            .bind(tenant)
            .bind(node.id)
            .fetch_all(&mut *conn)
            .await?;
    sqlx::query("DELETE FROM nodes WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(node.id)
        .execute(&mut *conn)
        .await?;
    record_change(
        conn,
        tenant,
        request,
        &ChangeRecord {
            node_id: node.id,
            op: ChangeOp::Delete,
            path: physical,
            old_path: None,
            acl_node_id: node.acl_node_id,
            old_acl_node_id: None,
            content_sha256: node.content_sha256.as_deref(),
            size_bytes: node.size_bytes,
        },
    )
    .await?;
    for link in &links {
        let link_path = FsPath::parse(&link.path).map_err(AppError::invalid_path)?;
        record_change(
            conn,
            tenant,
            request,
            &ChangeRecord {
                node_id: link.id,
                op: ChangeOp::Unlink,
                path: &link_path,
                old_path: None,
                acl_node_id: link.acl_node_id,
                old_acl_node_id: None,
                content_sha256: None,
                size_bytes: None,
            },
        )
        .await?;
    }
    Ok(())
}
```

In `delete_file`, replace the moved code with:

```rust
        delete_file_locked(&mut tx, tenant, request, &node, &resolved.physical).await?;
        tx.commit().await?;
        return Ok(());
```

Run `cargo test -p mindmount-server --test files_delete`. Plan 1's 4 delete tests must still pass.

- [ ] **Step 5: Implement `store/moves.rs`**

```rust
use std::collections::HashSet;

use mindmount_proto::api::MoveResponse;
use mindmount_proto::path::{FsPath, MAX_PATH_BYTES, PathError};
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{Need, carrier_perm, check, paths_allow};
use super::audit::{ChangeOp, ChangeRecord, RequestContext, record_change};
use super::files::{delete_file_locked, has_descendants};
use super::locks::lock_paths;
use super::resolver::{FollowFinal, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

const MAX_RESOLVE_RETRIES: usize = 3;

#[derive(sqlx::FromRow)]
struct SubtreeRow {
    id: Uuid,
    path: String,
    acl_node_id: Uuid,
    kind: String,
}

async fn subtree(conn: &mut PgConnection, tenant: Uuid, root: &FsPath) -> AppResult<Vec<SubtreeRow>> {
    let (lo, hi) = root.descendant_bounds();
    Ok(sqlx::query_as(
        "SELECT id, path, acl_node_id, kind FROM nodes
         WHERE tenant_id = $1 AND (path = $2 OR (path > $3 AND path < $4)) ORDER BY path",
    )
    .bind(tenant)
    .bind(root.as_str())
    .bind(lo)
    .bind(hi)
    .fetch_all(&mut *conn)
    .await?)
}

/// `(link path, target path)` for links that sit in a subtree. Driven by the
/// `(tenant_id, path)` range on the link side. `$2` is the root, `$3`/`$4` its descendant bounds.
pub const LINKS_IN_SUBTREE_SQL: &str = "SELECT l.path, t.path FROM nodes l
 JOIN nodes t ON t.tenant_id = l.tenant_id AND t.id = l.target_id
 WHERE l.tenant_id = $1 AND l.kind = 'link' AND (l.path = $2 OR (l.path > $3 AND l.path < $4))";

/// `(link path, target path)` for links whose target sits in a subtree. Driven by the
/// `(tenant_id, path)` range on the target side, then `nodes_target`.
pub const LINKS_INTO_SUBTREE_SQL: &str = "SELECT l.path, t.path FROM nodes t
 JOIN nodes l ON l.tenant_id = t.tenant_id AND l.target_id = t.id
 WHERE t.tenant_id = $1 AND (t.path = $2 OR (t.path > $3 AND t.path < $4))";

/// True when some link touching `root`'s subtree sits at or inside its own target. Two
/// queries, each driven by one index range: an `OR` across both join sides could use neither.
async fn link_inside_its_target(conn: &mut PgConnection, tenant: Uuid, root: &FsPath) -> AppResult<bool> {
    let (lo, hi) = root.descendant_bounds();
    for sql in [LINKS_IN_SUBTREE_SQL, LINKS_INTO_SUBTREE_SQL] {
        let pairs: Vec<(String, String)> = sqlx::query_as(sql)
            .bind(tenant)
            .bind(root.as_str())
            .bind(&lo)
            .bind(&hi)
            .fetch_all(&mut *conn)
            .await?;
        for (link, target) in pairs {
            let link = FsPath::parse(&link).map_err(AppError::invalid_path)?;
            let target = FsPath::parse(&target).map_err(AppError::invalid_path)?;
            if link.is_same_or_descendant_of(&target) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Rejects a move whose deepest rebased path would exceed `MAX_PATH_BYTES`. Segments are
/// unchanged by a rebase, so the total length is the only rule that can break.
fn check_rebased_lengths(rows: &[SubtreeRow], src: &FsPath, dst: &FsPath) -> AppResult<()> {
    let longest = rows.iter().map(|r| r.path.len()).max().unwrap_or(0);
    if longest - src.as_str().len() + dst.as_str().len() > MAX_PATH_BYTES {
        return Err(AppError::invalid_path(PathError::TooLong));
    }
    Ok(())
}

pub async fn move_path(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    from: &FsPath,
    to: &FsPath,
    overwrite: bool,
) -> AppResult<MoveResponse> {
    if from.is_root() || to.is_root() {
        return Err(AppError::invalid_request("the root cannot be moved or replaced"));
    }
    let hops = state.config.limits.max_link_hops;
    for _ in 0..MAX_RESOLVE_RETRIES {
        let mut tx = state.db.tenant_tx(tenant).await?;
        let from_first = resolve(&mut tx, tenant, from, FollowFinal::No, hops).await?;
        let to_first = resolve(&mut tx, tenant, to, FollowFinal::No, hops).await?;
        let mut shared = from_first.physical.ancestors();
        shared.extend(to_first.physical.ancestors());
        lock_paths(&mut tx, tenant, &[from_first.physical.clone(), to_first.physical.clone()], &shared).await?;
        let src = resolve(&mut tx, tenant, from, FollowFinal::No, hops).await?;
        let dst = resolve(&mut tx, tenant, to, FollowFinal::No, hops).await?;
        if src.physical != from_first.physical || dst.physical != to_first.physical {
            tx.rollback().await?;
            continue;
        }

        if dst.physical.is_same_or_descendant_of(&src.physical) {
            return Err(AppError::invalid_request("cannot move a folder into itself"));
        }
        if !paths_allow(caller, &[from, &src.physical, to, &dst.physical]) {
            return Err(AppError::forbidden("path is outside the token's allowed paths"));
        }
        check(&mut tx, tenant, caller, &src, Need::Write).await?;
        check(&mut tx, tenant, caller, &dst, Need::Write).await?;

        let rows = subtree(&mut tx, tenant, &src.physical).await?;
        if rows.is_empty() {
            return Err(AppError::not_found(from));
        }
        check_rebased_lengths(&rows, &src.physical, &dst.physical)?;
        let single_file = rows.len() == 1 && rows[0].path == src.physical.as_str() && rows[0].kind == "file";
        let destination_carrier = match &dst.node {
            Some(existing) if overwrite && single_file && existing.kind == "file" => {
                delete_file_locked(&mut tx, tenant, request, existing, &dst.physical).await?;
                // The replaced file may have been its own carrier, and that carrier is gone
                // now. Like a Unix rename, the moved file inherits from the destination folder.
                resolve(&mut tx, tenant, to, FollowFinal::No, hops).await?.carrier_id
            }
            Some(_) => return Err(AppError::already_exists(to)),
            None if has_descendants(&mut tx, tenant, &dst.physical).await? => return Err(AppError::already_exists(to)),
            None => dst.carrier_id,
        };

        if !caller.bypasses_acl() {
            let carriers: HashSet<Uuid> = rows.iter().map(|r| r.acl_node_id).collect();
            for carrier in carriers {
                if !carrier_perm(&mut tx, tenant, caller, carrier).await?.write {
                    return Err(AppError::forbidden("part of the subtree is not writable"));
                }
            }
        }

        let inner_carriers: Vec<Uuid> = rows.iter().filter(|r| r.id == r.acl_node_id).map(|r| r.id).collect();
        let (lo, hi) = src.physical.descendant_bounds();
        sqlx::query(
            "UPDATE nodes SET acl_node_id = $5
             WHERE tenant_id = $1 AND (path = $2 OR (path > $3 AND path < $4)) AND NOT (acl_node_id = ANY($6))",
        )
        .bind(tenant)
        .bind(src.physical.as_str())
        .bind(&lo)
        .bind(&hi)
        .bind(destination_carrier)
        .bind(&inner_carriers)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE nodes SET path = $5 || substr(path, length($2) + 1), modified_by = $6, modified_at = now()
             WHERE tenant_id = $1 AND (path = $2 OR (path > $3 AND path < $4))",
        )
        .bind(tenant)
        .bind(src.physical.as_str())
        .bind(&lo)
        .bind(&hi)
        .bind(dst.physical.as_str())
        .bind(&request.actor)
        .execute(&mut *tx)
        .await?;

        if link_inside_its_target(&mut tx, tenant, &dst.physical).await? {
            tx.rollback().await?;
            return Err(AppError::invalid_request("the move would leave a link inside its own target"));
        }

        for row in &rows {
            let old_path = FsPath::parse(&row.path).map_err(AppError::invalid_path)?;
            let new_path = old_path.rebase(&src.physical, &dst.physical);
            let new_carrier = if inner_carriers.contains(&row.acl_node_id) { row.acl_node_id } else { destination_carrier };
            record_change(
                &mut tx,
                tenant,
                request,
                &ChangeRecord {
                    node_id: row.id,
                    op: ChangeOp::Move,
                    path: &new_path,
                    old_path: Some(&old_path),
                    acl_node_id: new_carrier,
                    old_acl_node_id: Some(row.acl_node_id),
                    content_sha256: None,
                    size_bytes: None,
                },
            )
            .await?;
        }
        tx.commit().await?;
        return Ok(MoveResponse { from: from.clone(), to: to.clone(), moved: rows.len() as u64 });
    }
    Err(AppError::unavailable("the paths kept changing; retry"))
}
```

Add `pub mod moves;` to `store/mod.rs`.

- [ ] **Step 6: Add the handler and route**

`src/api/tree_ops.rs`:

```rust
use mindmount_proto::api::{MoveRequest, MoveResponse};
use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;

use super::admin::request_context;
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::AppResult;
use crate::store::moves::move_path;

pub async fn move_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<MoveRequest>,
) -> AppResult<Json<MoveResponse>> {
    caller.require_write()?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    Ok(Json(move_path(&state, tenant, &caller, &request, &body.from, &body.to, body.overwrite).await?))
}
```

In `src/api/mod.rs`, add `pub mod tree_ops;` and:

```rust
    .route("/v1/move", axum::routing::post(tree_ops::move_handler))
```

- [ ] **Step 7: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test moves --test files_delete`
Expected: 8 + 4 tests pass.

- [ ] **Step 8: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): atomic file and folder moves with ACL rehoming

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 6: Delete a folder

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (add `DeleteFolderRequest`, `DeleteFolderResponse`)
- Create: `crates/mindmount-server/src/store/folders.rs`; modify `src/store/mod.rs`
- Modify: `src/api/tree_ops.rs`, `src/api/mod.rs`
- Create: `crates/mindmount-server/tests/folders.rs`

**Interfaces:**
- Produces:
  - Proto: `DeleteFolderRequest { path: FsPath }`, `DeleteFolderResponse { deleted: u64 }`.
  - `store::folders::delete_folder(state, tenant, caller, request, path) -> AppResult<DeleteFolderResponse>`
  - Route `POST /v1/delete-folder` (`fs:write`).
- Rules (spec "Delete"):
  - All or nothing: every carrier in the subtree must be writable.
  - Ordinary writers may delete subtrees that contain links and anchors. Invariant 4 guards creating links, anchors, ACLs and policy, which widen access; deleting them only removes access. The writable-carrier rule above still applies to every carrier in the subtree, including anchors that carry ACLs.
  - An exclusive lock on the folder, shared locks on its ancestors.
  - A link at the path, or a file at the path, is `invalid_request`. The root is `invalid_request`. An empty path is `not_found`.
  - Audit: `delete` for each file or anchor, `unlink` for each link (inside the subtree, or outside it but targeting inside).

- [ ] **Step 1: Write the failing tests**

`tests/folders.rs`:

```rust
mod common;

use mindmount_proto::api::{AclEntry, CreateLinkRequest, DeleteFolderRequest, DeleteFolderResponse, PrincipalType, PutAnchorRequest, SetAclRequest};
use mindmount_proto::path::FsPath;
use common::TestApp;
use reqwest::Method;

fn p(raw: &str) -> FsPath {
    FsPath::parse(raw).unwrap()
}

async fn delete_folder(actor: common::Actor<'_>, path: &str) -> reqwest::Response {
    actor.request(Method::POST, "/v1/delete-folder").json(&DeleteFolderRequest { path: p(path) }).send().await.unwrap()
}

async fn count(app: &TestApp, sql: &str) -> i64 {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar(sql).fetch_one(&mut *tx).await.unwrap()
}

#[tokio::test]
async fn deletes_everything_under_the_folder() {
    let app = TestApp::spawn().await;
    for f in ["/d/a.md", "/d/b/c.md", "/keep.md"] {
        app.root().put_text(f, "x").await;
    }
    let response = delete_folder(app.user("alice"), "/d").await;
    assert_eq!(response.json::<DeleteFolderResponse>().await.unwrap().deleted, 2);
    assert_eq!(count(&app, "SELECT count(*) FROM nodes WHERE kind = 'file'").await, 1);
    assert_eq!(count(&app, "SELECT count(*) FROM changes WHERE op = 'delete'").await, 2);
}

#[tokio::test]
async fn writers_delete_anchors_and_links_but_read_only_parts_block_everything() {
    let app = TestApp::spawn().await;
    app.root().put_text("/d/a.md", "x").await;
    app.root().put_text("/real/r.md", "x").await;
    let anchor = PutAnchorRequest { path: p("/d/kept"), snapshots: Some(true) };
    app.root().request(Method::PUT, "/v1/anchors").json(&anchor).send().await.unwrap();
    let link = CreateLinkRequest { path: p("/d/ref"), target: p("/real"), traverse: false };
    app.root().request(Method::POST, "/v1/links").json(&link).send().await.unwrap();
    assert_eq!(delete_folder(app.user("alice"), "/d").await.status(), 200);
    assert_eq!(count(&app, "SELECT count(*) FROM nodes WHERE path = '/d' OR path LIKE '/d/%'").await, 0);
    assert_eq!(count(&app, "SELECT count(*) FROM nodes WHERE path = '/real/r.md'").await, 1, "the link's target is kept");

    app.root().put_text("/e/a.md", "x").await;
    app.root().put_text("/e/ro/b.md", "x").await;
    let acl = SetAclRequest {
        path: p("/e/ro"),
        entries: vec![AclEntry { principal_type: PrincipalType::User, principal_id: "alice".into(), can_read: true, can_write: false }],
    };
    app.root().request(Method::PUT, "/v1/acl").json(&acl).send().await.unwrap();
    assert_eq!(delete_folder(app.user("alice"), "/e").await.status(), 403);
    assert_eq!(count(&app, "SELECT count(*) FROM nodes WHERE path = '/e/a.md'").await, 1);
}

#[tokio::test]
async fn outside_links_into_the_folder_are_unlinked() {
    let app = TestApp::spawn().await;
    app.root().put_text("/conv/c1/t.md", "x").await;
    let link = CreateLinkRequest { path: p("/me/c1"), target: p("/conv/c1"), traverse: true };
    app.root().request(Method::POST, "/v1/links").json(&link).send().await.unwrap();
    assert_eq!(delete_folder(app.root(), "/conv").await.status(), 200);
    assert_eq!(count(&app, "SELECT count(*) FROM nodes WHERE path = '/me/c1'").await, 0);
    assert_eq!(count(&app, "SELECT count(*) FROM changes WHERE op = 'unlink' AND path = '/me/c1'").await, 1);
}

#[tokio::test]
async fn invalid_targets() {
    let app = TestApp::spawn().await;
    app.root().put_text("/f.md", "x").await;
    assert_eq!(delete_folder(app.root(), "/").await.status(), 400);
    assert_eq!(delete_folder(app.root(), "/f.md").await.status(), 400);
    assert_eq!(delete_folder(app.root(), "/missing").await.status(), 404);
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test folders`
Expected: compile errors.

- [ ] **Step 3: Add the proto types**

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteFolderRequest {
    pub path: FsPath,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteFolderResponse {
    /// Files deleted (anchors and links are not counted).
    pub deleted: u64,
}
```

- [ ] **Step 4: Implement `store/folders.rs`**

```rust
use std::collections::HashSet;

use mindmount_proto::api::DeleteFolderResponse;
use mindmount_proto::path::FsPath;
use uuid::Uuid;

use super::access::{Need, carrier_perm, check, paths_allow};
use super::audit::{ChangeOp, ChangeRecord, RequestContext, record_change};
use super::files::resolve_and_lock;
use super::resolver::FollowFinal;
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

const MAX_RESOLVE_RETRIES: usize = 3;

#[derive(sqlx::FromRow)]
struct DoomedRow {
    id: Uuid,
    path: String,
    kind: String,
    acl_node_id: Uuid,
    content_sha256: Option<Vec<u8>>,
    size_bytes: Option<i64>,
}

pub async fn delete_folder(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    path: &FsPath,
) -> AppResult<DeleteFolderResponse> {
    if path.is_root() {
        return Err(AppError::invalid_request("the root cannot be deleted"));
    }
    let hops = state.config.limits.max_link_hops;
    for _ in 0..MAX_RESOLVE_RETRIES {
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(resolved) = resolve_and_lock(&mut tx, tenant, path, FollowFinal::No, hops).await? else {
            tx.rollback().await?;
            continue;
        };
        match resolved.node.as_ref().map(|n| n.kind.as_str()) {
            Some("link") => return Err(AppError::invalid_request("path is a link; use DELETE /v1/links")),
            Some("file") => return Err(AppError::invalid_request("path is a file; use DELETE /v1/files")),
            _ => {}
        }
        if !paths_allow(caller, &[&resolved.requested, &resolved.physical]) {
            return Err(AppError::forbidden("path is outside the token's allowed paths"));
        }
        check(&mut tx, tenant, caller, &resolved, Need::Write).await?;

        let physical = &resolved.physical;
        let (lo, hi) = physical.descendant_bounds();
        let doomed: Vec<DoomedRow> = sqlx::query_as(
            "SELECT id, path, kind, acl_node_id, content_sha256, size_bytes FROM nodes
             WHERE tenant_id = $1 AND (path = $2 OR (path > $3 AND path < $4))",
        )
        .bind(tenant)
        .bind(physical.as_str())
        .bind(&lo)
        .bind(&hi)
        .fetch_all(&mut *tx)
        .await?;
        if doomed.is_empty() {
            return Err(AppError::not_found(path));
        }
        if !caller.bypasses_acl() {
            let carriers: HashSet<Uuid> = doomed.iter().map(|r| r.acl_node_id).collect();
            for carrier in carriers {
                if !carrier_perm(&mut tx, tenant, caller, carrier).await?.write {
                    return Err(AppError::forbidden("part of the folder is not writable"));
                }
            }
        }

        let ids: Vec<Uuid> = doomed.iter().map(|r| r.id).collect();
        let outside_links: Vec<(Uuid, String, Uuid)> = sqlx::query_as(
            "SELECT id, path, acl_node_id FROM nodes
             WHERE tenant_id = $1 AND target_id = ANY($2) AND NOT (path = $3 OR (path > $4 AND path < $5))",
        )
        .bind(tenant)
        .bind(&ids)
        .bind(physical.as_str())
        .bind(&lo)
        .bind(&hi)
        .fetch_all(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM nodes WHERE tenant_id = $1 AND (path = $2 OR (path > $3 AND path < $4))")
            .bind(tenant)
            .bind(physical.as_str())
            .bind(&lo)
            .bind(&hi)
            .execute(&mut *tx)
            .await?;

        let mut files = 0_u64;
        for row in &doomed {
            let row_path = FsPath::parse(&row.path).map_err(AppError::invalid_path)?;
            let op = if row.kind == "link" { ChangeOp::Unlink } else { ChangeOp::Delete };
            files += u64::from(row.kind == "file");
            record_change(
                &mut tx,
                tenant,
                request,
                &ChangeRecord {
                    node_id: row.id,
                    op,
                    path: &row_path,
                    old_path: None,
                    acl_node_id: row.acl_node_id,
                    old_acl_node_id: None,
                    content_sha256: row.content_sha256.as_deref(),
                    size_bytes: row.size_bytes,
                },
            )
            .await?;
        }
        for (id, link_path, acl_node_id) in &outside_links {
            let link_path = FsPath::parse(link_path).map_err(AppError::invalid_path)?;
            record_change(
                &mut tx,
                tenant,
                request,
                &ChangeRecord {
                    node_id: *id,
                    op: ChangeOp::Unlink,
                    path: &link_path,
                    old_path: None,
                    acl_node_id: *acl_node_id,
                    old_acl_node_id: None,
                    content_sha256: None,
                    size_bytes: None,
                },
            )
            .await?;
        }
        tx.commit().await?;
        return Ok(DeleteFolderResponse { deleted: files });
    }
    Err(AppError::unavailable("the path kept changing; retry"))
}
```

Add `pub mod folders;` to `store/mod.rs`.

- [ ] **Step 5: Add the handler and route**

Append to `src/api/tree_ops.rs`:

```rust
use mindmount_proto::api::{DeleteFolderRequest, DeleteFolderResponse};

use crate::store::folders::delete_folder;

pub async fn delete_folder_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<DeleteFolderRequest>,
) -> AppResult<Json<DeleteFolderResponse>> {
    caller.require_write()?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    Ok(Json(delete_folder(&state, tenant, &caller, &request, &body.path).await?))
}
```

Route:

```rust
    .route("/v1/delete-folder", axum::routing::post(tree_ops::delete_folder_handler))
```

- [ ] **Step 6: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test folders`
Expected: 4 tests pass.

- [ ] **Step 7: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): all-or-nothing folder deletion with unlink auditing

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 7: Server-side atomic edit

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (add `EditRequest`)
- Modify: `crates/mindmount-server/src/store/files.rs`:
  - add `op_override: Option<ChangeOp>` to `WriteRequest`;
  - make `write_locked` and `locked_version` `pub(crate)`.
- Modify: `src/api/files.rs` (set `op_override: None` in `put_file`)
- Create: `crates/mindmount-server/src/store/edit.rs`; modify `src/store/mod.rs`
- Modify: `src/api/tree_ops.rs`, `src/api/mod.rs`
- Create: `crates/mindmount-server/tests/edit.rs`

**Interfaces:**
- Produces:
  - Proto: `EditRequest { path: FsPath, old: String, new: String, #[serde(default)] replace_all: bool, if_version: Option<i64> }`.
  - `WriteRequest.op_override: Option<ChangeOp>`: when set, the audit op used for both create and update. `PUT` passes `None` (create/write); edit passes `Some(Edit)`; restore (Plan 3) passes `Some(Restore)`.
  - `store::files::write_locked(conn, tenant, request, write, resolved) -> AppResult<WriteOutcome>` (`pub(crate)`)
  - `store::files::locked_version(conn, tenant, id) -> AppResult<i64>` (`pub(crate)`)
  - `store::files::read_text(state, conn, tenant, node: &NodeRow, max_blob_bytes: u64) -> AppResult<String>`: inline content, or a UTF-8 blob up to the cap.
  - `store::edit::edit_file(state, tenant, caller, request, edit: &EditRequest) -> AppResult<EntryMeta>`
  - Route `POST /v1/edit` (`fs:write`), returning `EntryMeta` and `ETag`.
- Rules (spec "Edit"):
  - Lock and check `if_version` first.
  - The file must be text: inline, or a blob of at most 5 MB.
  - The edited text is built in memory, so it is held to the same cap (`edit_blob_max_bytes`). Its length is computed with checked arithmetic from the occurrence count before any allocation; overflow or a result above the cap is `too_large`. Without this, a `replace_all` of one byte by 1 MB in a 5 MB file would try to allocate terabytes.
  - `old` must occur exactly once unless `replace_all`. Zero occurrences, or several without `replace_all`, is `invalid_request`.
  - The edited text is re-stored inline or as a blob according to the tenant's inline limit.
  - Audit op `edit`, plus a snapshot if the policy says so.

- [ ] **Step 1: Write the failing tests**

`tests/edit.rs`:

```rust
mod common;

use mindmount_proto::api::{EditRequest, PutAnchorRequest, TenantSettings};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use common::{Actor, TestApp};
use reqwest::Method;

fn edit(path: &str, old: &str, new: &str, replace_all: bool, if_version: Option<i64>) -> EditRequest {
    EditRequest { path: FsPath::parse(path).unwrap(), old: old.into(), new: new.into(), replace_all, if_version }
}

async fn send(actor: Actor<'_>, body: &EditRequest) -> reqwest::Response {
    actor.request(Method::POST, "/v1/edit").json(body).send().await.unwrap()
}

#[tokio::test]
async fn replaces_exactly_one_occurrence() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "alpha beta gamma").await;
    let response = send(app.root(), &edit("/a.md", "beta", "BETA", false, None)).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<EntryMeta>().await.unwrap().version, Some(2));
    assert_eq!(app.root().get_file("/a.md").await.text().await.unwrap(), "alpha BETA gamma");
}

#[tokio::test]
async fn ambiguity_absence_and_stale_versions_fail() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "x y x").await;
    assert_eq!(send(app.root(), &edit("/a.md", "x", "z", false, None)).await.status(), 400);
    assert_eq!(send(app.root(), &edit("/a.md", "nope", "z", false, None)).await.status(), 400);
    assert_eq!(send(app.root(), &edit("/a.md", "", "z", false, None)).await.status(), 400);
    assert_eq!(send(app.root(), &edit("/a.md", "y", "z", false, Some(99))).await.status(), 412);
    assert_eq!(send(app.root(), &edit("/a.md", "x", "z", true, Some(1))).await.status(), 200);
    assert_eq!(app.root().get_file("/a.md").await.text().await.unwrap(), "z y z");
}

#[tokio::test]
async fn edits_blob_stored_text_and_audits_with_snapshot() {
    let app = TestApp::spawn().await;
    let settings = TenantSettings { inline_text_max_bytes: Some(8), ..Default::default() };
    app.root().request(Method::PUT, "/v1/tenant/settings").json(&settings).send().await.unwrap();
    let anchor = PutAnchorRequest { path: FsPath::parse("/kept").unwrap(), snapshots: Some(true) };
    app.root().request(Method::PUT, "/v1/anchors").json(&anchor).send().await.unwrap();
    app.root().put_text("/kept/long.md", "a fairly long line of text").await;

    assert_eq!(send(app.root(), &edit("/kept/long.md", "long", "short", false, None)).await.status(), 200);
    assert_eq!(app.root().get_file("/kept/long.md").await.text().await.unwrap(), "a fairly short line of text");

    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let edits: i64 = sqlx::query_scalar("SELECT count(*) FROM changes WHERE op = 'edit'").fetch_one(&mut *tx).await.unwrap();
    let snapshots: i64 = sqlx::query_scalar("SELECT count(*) FROM snapshots").fetch_one(&mut *tx).await.unwrap();
    assert_eq!((edits, snapshots), (1, 2));
}

#[tokio::test]
async fn binary_files_and_folders_cannot_be_edited() {
    let app = TestApp::spawn().await;
    app.root()
        .request(Method::PUT, &Actor::file_url("/b.bin"))
        .body(vec![0xff_u8, 0xfe, 0x00])
        .send()
        .await
        .unwrap();
    assert_eq!(send(app.root(), &edit("/b.bin", "x", "y", false, None)).await.status(), 400);
    app.root().put_text("/d/x.md", "x").await;
    assert_eq!(send(app.root(), &edit("/d", "x", "y", false, None)).await.status(), 404);
}

#[tokio::test]
async fn an_edit_that_would_grow_past_the_cap_is_rejected_before_allocating() {
    let app = TestApp::spawn_with(|config| config.limits.edit_blob_max_bytes = 1_000).await;
    app.root().put_text("/a.md", &"a".repeat(600)).await;
    let response = send(app.root(), &edit("/a.md", "a", "bb", true, None)).await;
    assert_eq!(response.status(), 413);
    assert_eq!(app.root().get_file("/a.md").await.text().await.unwrap(), "a".repeat(600), "unchanged");
    assert_eq!(send(app.root(), &edit("/a.md", "aa", "b", true, None)).await.status(), 200, "shrinking is fine");
}
```

`/d` is an implicit folder (no row), so the edit returns `not_found`. Editing an anchor row returns `is_a_directory`.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test edit`
Expected: compile errors (`EditRequest` missing).

- [ ] **Step 3: Add the proto type**

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditRequest {
    pub path: FsPath,
    pub old: String,
    pub new: String,
    #[serde(default)]
    pub replace_all: bool,
    pub if_version: Option<i64>,
}
```

- [ ] **Step 4: Generalize the write path in `store/files.rs`**

1. Add the field to `WriteRequest`:

   ```rust
       /// Audit op for both create and update; `None` means create/write.
       pub op_override: Option<ChangeOp>,
   ```

2. In `write_locked`, change the `op:` line of the `ChangeRecord` to:

   ```rust
               op: write.op_override.unwrap_or(if existing.is_some() { ChangeOp::Write } else { ChangeOp::Create }),
   ```

3. Change `async fn write_locked` and `async fn locked_version` to `pub(crate) async fn`.

4. In `api/files.rs::put_file`, add `op_override: None` to the `WriteRequest` literal.

5. Add the text reader:

```rust
use futures::TryStreamExt;

/// Current content as text: inline, or a UTF-8 blob no larger than `max_blob_bytes`.
pub async fn read_text(state: &AppState, conn: &mut PgConnection, tenant: Uuid, node: &NodeRow, max_blob_bytes: u64) -> AppResult<String> {
    let Some(sha) = &node.blob_sha256 else {
        return read_inline_content(conn, tenant, node.id).await;
    };
    if node.size_bytes.unwrap_or(0) as u64 > max_blob_bytes {
        return Err(AppError::too_large(format!("files above {max_blob_bytes} bytes cannot be edited")));
    }
    let key = blob_object_key(conn, tenant, sha).await?;
    let bytes: Vec<u8> = state.blobs.get(&key, None).await?.map_ok(|b| b.to_vec()).try_concat().await?;
    String::from_utf8(bytes).map_err(|_| AppError::invalid_request("file is not UTF-8 text"))
}
```

`try_concat` yields `BlobError`. The `?` converts it through `From<BlobError> for AppError` from Plan 1.

- [ ] **Step 5: Implement `store/edit.rs`**

```rust
use std::convert::Infallible;

use mindmount_proto::api::EditRequest;
use mindmount_proto::types::EntryMeta;
use bytes::Bytes;
use uuid::Uuid;

use super::access::{Need, check};
use super::audit::{ChangeOp, RequestContext};
use super::files::{Precondition, WriteRequest, locked_version, read_text, resolve_and_lock, write_locked};
use super::resolver::FollowFinal;
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::ingest::{IngestLimits, ingest};

const MAX_RESOLVE_RETRIES: usize = 3;

/// Length of the edited text, or `None` on overflow.
fn edited_len(text_len: usize, replaced: usize, old_len: usize, new_len: usize) -> Option<u64> {
    let removed = replaced.checked_mul(old_len)?;
    let added = replaced.checked_mul(new_len)?;
    let len = text_len.checked_sub(removed)?.checked_add(added)?;
    u64::try_from(len).ok()
}

fn apply_edit(text: &str, edit: &EditRequest, max_output_bytes: u64) -> AppResult<String> {
    let occurrences = text.matches(edit.old.as_str()).count();
    if occurrences == 0 {
        return Err(AppError::invalid_request("old text not found"));
    }
    if occurrences > 1 && !edit.replace_all {
        return Err(AppError::invalid_request(format!("old text occurs {occurrences} times; set replace_all")));
    }
    let output_len = edited_len(text.len(), occurrences, edit.old.len(), edit.new.len());
    if output_len.is_none_or(|len| len > max_output_bytes) {
        return Err(AppError::too_large(format!("the edited file would exceed {max_output_bytes} bytes")));
    }
    Ok(text.replace(&edit.old, &edit.new))
}

pub async fn edit_file(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    edit: &EditRequest,
) -> AppResult<EntryMeta> {
    if edit.old.is_empty() {
        return Err(AppError::invalid_request("old must not be empty"));
    }
    let limits = &state.config.limits;
    let settings = state.settings(tenant).await?;
    for _ in 0..MAX_RESOLVE_RETRIES {
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(resolved) = resolve_and_lock(&mut tx, tenant, &edit.path, FollowFinal::Yes, limits.max_link_hops).await? else {
            tx.rollback().await?;
            continue;
        };
        check(&mut tx, tenant, caller, &resolved, Need::Write).await?;
        let node = match &resolved.node {
            Some(node) if node.kind == "file" => node.clone(),
            Some(_) => return Err(AppError::is_a_directory(&edit.path)),
            None => return Err(AppError::not_found(&edit.path)),
        };
        let version = locked_version(&mut tx, tenant, node.id).await?;
        if edit.if_version.is_some_and(|expected| expected != version) {
            return Err(AppError::version_conflict("file changed since it was read"));
        }

        let text = read_text(state, &mut tx, tenant, &node, limits.edit_blob_max_bytes).await?;
        let edited = apply_edit(&text, edit, limits.edit_blob_max_bytes)?;
        let ingest_limits = IngestLimits {
            inline_max: settings.inline_text_max_bytes,
            max_file_bytes: limits.max_file_bytes,
            key_prefix: state.config.blobs.prefix.clone(),
        };
        let body = futures::stream::once(async move { Ok::<_, Infallible>(Bytes::from(edited)) });
        let ingested = ingest(Box::pin(body), state.blobs.as_ref(), tenant, &ingest_limits, None, &state.upload_slots).await?;

        let write = WriteRequest {
            path: &edit.path,
            content: &ingested,
            media_type: None,
            metadata: None,
            external_key: None,
            precondition: Precondition::IfMatch { node_id: node.id, version },
            op_override: Some(ChangeOp::Edit),
        };
        let outcome = write_locked(&mut tx, tenant, request, &write, &resolved).await?;
        tx.commit().await?;
        if let Some(orphan) = outcome.orphaned_upload {
            let _ = state.blobs.delete(&orphan).await;
        }
        return Ok(outcome.node.to_entry(&edit.path, true));
    }
    Err(AppError::unavailable("the path kept changing; retry"))
}
```

Add `pub mod edit;` to `store/mod.rs`.

- [ ] **Step 6: Add the handler and route**

Append to `src/api/tree_ops.rs`:

```rust
use mindmount_proto::api::EditRequest;
use mindmount_proto::types::EntryMeta;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};

use crate::store::edit::edit_file;

pub fn entry_response(entry: EntryMeta) -> Response {
    let etag = entry.etag.clone();
    let mut response = Json(entry).into_response();
    if let Some(value) = etag.and_then(|e| HeaderValue::from_str(&e).ok()) {
        response.headers_mut().insert(header::ETAG, value);
    }
    response
}

pub async fn edit_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<EditRequest>,
) -> AppResult<Response> {
    caller.require_write()?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    Ok(entry_response(edit_file(&state, tenant, &caller, &request, &body).await?))
}
```

Route:

```rust
    .route("/v1/edit", axum::routing::post(tree_ops::edit_handler))
```

- [ ] **Step 7: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test edit --test files_write`
Expected: 5 edit tests pass; the Plan 1 write tests still pass.

- [ ] **Step 8: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): atomic server-side edit reusing the locked write path

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 8: `PATCH /v1/metadata`

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (add `SetMetadataRequest`)
- Modify: `crates/mindmount-server/src/store/edit.rs` (add `set_metadata`)
- Modify: `src/api/tree_ops.rs`, `src/api/mod.rs`
- Modify: `crates/mindmount-server/tests/edit.rs` (append tests)

**Interfaces:**
- Produces:
  - Proto: `SetMetadataRequest { path: FsPath, metadata: serde_json::Value, if_version: Option<i64> }`.
  - `store::edit::set_metadata(state, tenant, caller, request, body: &SetMetadataRequest) -> AppResult<EntryMeta>`
  - Route `PATCH /v1/metadata` (`fs:write`). It replaces `nodes.metadata` on an existing file or anchor, bumps the version, and writes a `metadata` audit row. Serialized metadata larger than `limits.metadata_max_bytes` is `too_large`.
- Rules:
  - Links are followed, as for writes: patching a link path changes the metadata of the file or folder it points at. A link's own row carries no metadata of interest, so it is not addressable here.

- [ ] **Step 1: Append the failing tests to `tests/edit.rs`**

```rust
use mindmount_proto::api::SetMetadataRequest;

#[tokio::test]
async fn metadata_patch_replaces_bumps_version_and_audits() {
    let app = TestApp::spawn().await;
    app.root().put_text("/m.md", "x").await;
    let body = SetMetadataRequest {
        path: FsPath::parse("/m.md").unwrap(),
        metadata: serde_json::json!({"tags": ["a"]}),
        if_version: Some(1),
    };
    let response = app.root().request(Method::PATCH, "/v1/metadata").json(&body).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let entry: EntryMeta = response.json().await.unwrap();
    assert_eq!(entry.version, Some(2));
    assert_eq!(entry.metadata.unwrap()["tags"][0], "a");

    let stale = app.root().request(Method::PATCH, "/v1/metadata").json(&body).send().await.unwrap();
    assert_eq!(stale.status(), 412);

    let huge = SetMetadataRequest {
        path: FsPath::parse("/m.md").unwrap(),
        metadata: serde_json::json!({"blob": "x".repeat(100_000)}),
        if_version: None,
    };
    assert_eq!(app.root().request(Method::PATCH, "/v1/metadata").json(&huge).send().await.unwrap().status(), 413);
}

#[tokio::test]
async fn metadata_patch_through_a_link_changes_the_target() {
    use mindmount_proto::api::CreateLinkRequest;

    let app = TestApp::spawn().await;
    app.root().put_text("/m.md", "x").await;
    let link = CreateLinkRequest { path: FsPath::parse("/alias.md").unwrap(), target: FsPath::parse("/m.md").unwrap(), traverse: false };
    app.root().request(Method::POST, "/v1/links").json(&link).send().await.unwrap();
    let body = SetMetadataRequest { path: FsPath::parse("/alias.md").unwrap(), metadata: serde_json::json!({"k": 1}), if_version: None };
    assert_eq!(app.root().request(Method::PATCH, "/v1/metadata").json(&body).send().await.unwrap().status(), 200);

    let target: EntryMeta = app.root().request(Method::GET, "/v1/stat").query(&[("path", "/m.md")]).send().await.unwrap().json().await.unwrap();
    assert_eq!(target.metadata.unwrap()["k"], 1);
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test edit metadata`
Expected: compile error (`SetMetadataRequest` missing).

- [ ] **Step 3: Add the proto type and `set_metadata`**

Proto:

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetMetadataRequest {
    pub path: FsPath,
    pub metadata: serde_json::Value,
    pub if_version: Option<i64>,
}
```

Append to `store/edit.rs`:

```rust
use mindmount_proto::api::SetMetadataRequest;

use super::audit::{ChangeRecord, record_change};
use super::files::fetch_node;

pub async fn set_metadata(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    body: &SetMetadataRequest,
) -> AppResult<EntryMeta> {
    let limits = &state.config.limits;
    let serialized = serde_json::to_vec(&body.metadata).map_err(|e| AppError::invalid_request(e.to_string()))?;
    if serialized.len() > limits.metadata_max_bytes {
        return Err(AppError::too_large(format!("metadata exceeds {} bytes", limits.metadata_max_bytes)));
    }
    for _ in 0..MAX_RESOLVE_RETRIES {
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(resolved) = resolve_and_lock(&mut tx, tenant, &body.path, FollowFinal::Yes, limits.max_link_hops).await? else {
            tx.rollback().await?;
            continue;
        };
        check(&mut tx, tenant, caller, &resolved, Need::Write).await?;
        let node = resolved.node.clone().ok_or_else(|| AppError::not_found(&body.path))?;
        let version = locked_version(&mut tx, tenant, node.id).await?;
        if body.if_version.is_some_and(|expected| expected != version) {
            return Err(AppError::version_conflict("node changed since it was read"));
        }
        sqlx::query(
            "UPDATE nodes SET metadata = $3, version = version + 1, modified_by = $4, modified_at = now()
             WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant)
        .bind(node.id)
        .bind(&body.metadata)
        .bind(&request.actor)
        .execute(&mut *tx)
        .await?;
        record_change(
            &mut tx,
            tenant,
            request,
            &ChangeRecord {
                node_id: node.id,
                op: ChangeOp::Metadata,
                path: &resolved.physical,
                old_path: None,
                acl_node_id: node.acl_node_id,
                old_acl_node_id: None,
                content_sha256: None,
                size_bytes: None,
            },
        )
        .await?;
        let updated = fetch_node(&mut tx, tenant, node.id).await?;
        tx.commit().await?;
        return Ok(updated.to_entry(&body.path, true));
    }
    Err(AppError::unavailable("the path kept changing; retry"))
}
```

- [ ] **Step 4: Add the handler and route**

Append to `src/api/tree_ops.rs`:

```rust
use mindmount_proto::api::SetMetadataRequest;

use crate::store::edit::set_metadata;

pub async fn metadata_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<SetMetadataRequest>,
) -> AppResult<Response> {
    caller.require_write()?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    Ok(entry_response(set_metadata(&state, tenant, &caller, &request, &body).await?))
}
```

Route:

```rust
    .route("/v1/metadata", axum::routing::patch(tree_ops::metadata_handler))
```

- [ ] **Step 5: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test edit`
Expected: 7 tests pass.

- [ ] **Step 6: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): metadata PATCH with version bump and audit

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 9: Batched resolution and `write-batch`

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (add `WriteBatchItem`, `WriteBatchRequest`, `WriteBatchResponse`)
- Modify: `crates/mindmount-server/src/store/resolver.rs`: extract `evaluate_chain` and add `resolve_batch`.
- Modify: `src/store/access.rs` (add `PermCache`, `check_cached`)
- Modify: `src/store/audit.rs` (add `record_changes_batch`)
- Create: `crates/mindmount-server/src/store/batch.rs`; modify `src/store/mod.rs`
- Create: `crates/mindmount-server/src/api/batch.rs`
- Modify: `src/api/mod.rs` (`routes` takes `&Limits` to set per-route body limits), `src/app.rs`
- Create: `crates/mindmount-server/tests/batch.rs`

**Interfaces:**
- Produces:
  - Proto:
    - `WriteBatchItem { path: FsPath, content: String, media_type: Option<String>, external_key: Option<String>, metadata: Option<Value>, if_version: Option<i64> }`
    - `WriteBatchRequest { items: Vec<WriteBatchItem> }`, `WriteBatchResponse { items: Vec<EntryMeta> }` (same order as the request)
  - `store::resolver::resolve_batch(conn, tenant, paths: &[FsPath], max_hops: u8) -> AppResult<Vec<Resolved>>`. It runs one query for every chain, and falls back to `resolve` per item only for items that cross a link. Links are followed, including a final one. A resolution error (`not_a_directory`, `link_loop`, `not_found` on a dangling link) carries the failing item's `item_index`.
  - `store::access::PermCache` (`Default`) and `check_cached(conn, tenant, caller, resolved, need, cache: &mut PermCache) -> AppResult<Perm>`. Same semantics as `check`, but each carrier is queried once.
  - `store::audit::record_changes_batch(conn, tenant, request, records: &[ChangeRecord<'_>]) -> AppResult<HashMap<Uuid, i64>>`: node id to change id, in one `INSERT … SELECT FROM unnest`.
  - `store::batch::write_batch(state, tenant, caller, request, items: &[WriteBatchItem]) -> AppResult<Vec<EntryMeta>>`
  - `api::routes(limits: &Limits) -> Router<AppState>`. `app::router` passes `&state.config.limits`.
  - Route `POST /v1/write-batch` (`fs:write`), with a body limit of `limits.write_batch_max_bytes`.
- Rules (spec "Writes", item 5):
  - One transaction; all or nothing; every error carries `item_index`.
  - Item content is UTF-8 text no longer than the tenant's inline limit; larger or binary content goes through `PUT`.
  - Paths may not repeat, may not nest inside another item's path, and may not map to the same physical path. Nesting is checked twice: on the requested paths before any query, and on the physical paths under the locks, because a link can make `/alias/new` and `/target/new/child` nest although their requested paths do not. A nested item fails with `not_a_directory` on the descendant item.
  - `external_key` only upserts at the same path; otherwise `external_key_conflict`. Two batches can both pass the key precheck and race on the `nodes_external_key` unique index. The loser's unique violation is reported as `external_key_conflict`, with the item index of the item whose key appears in the violation detail.
  - The `nodes` update and insert are each one statement, and so is the audit insert.

- [ ] **Step 1: Write the failing tests**

`tests/batch.rs`:

```rust
mod common;

use mindmount_proto::api::{CreateLinkRequest, PutAnchorRequest, WriteBatchItem, WriteBatchRequest, WriteBatchResponse};
use mindmount_proto::path::FsPath;
use common::TestApp;
use reqwest::Method;

fn item(path: &str, content: &str) -> WriteBatchItem {
    WriteBatchItem {
        path: FsPath::parse(path).unwrap(),
        content: content.into(),
        media_type: None,
        external_key: None,
        metadata: None,
        if_version: None,
    }
}

async fn batch(app: &TestApp, items: Vec<WriteBatchItem>) -> reqwest::Response {
    app.root().request(Method::POST, "/v1/write-batch").json(&WriteBatchRequest { items }).send().await.unwrap()
}

async fn count(app: &TestApp, sql: &str) -> i64 {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar(sql).fetch_one(&mut *tx).await.unwrap()
}

async fn error_of(response: reqwest::Response) -> (u16, String, Option<u64>) {
    let status = response.status().as_u16();
    let body: serde_json::Value = response.json().await.unwrap();
    (status, body["code"].as_str().unwrap().to_owned(), body["item_index"].as_u64())
}

#[tokio::test]
async fn creates_and_updates_in_one_transaction() {
    let app = TestApp::spawn().await;
    app.root().put_text("/kb/existing.md", "old").await;
    let response = batch(&app, vec![item("/kb/a.md", "a"), item("/kb/existing.md", "new"), item("/kb/deep/b.md", "b")]).await;
    assert_eq!(response.status(), 200);
    let written: WriteBatchResponse = response.json().await.unwrap();
    assert_eq!(written.items.len(), 3);
    assert_eq!(written.items[1].version, Some(2));
    assert_eq!(app.root().get_file("/kb/existing.md").await.text().await.unwrap(), "new");
    assert_eq!(count(&app, "SELECT count(*) FROM changes WHERE path LIKE '/kb/%'").await, 4);
}

#[tokio::test]
async fn any_failing_item_rolls_back_everything() {
    let app = TestApp::spawn().await;
    app.root().put_text("/x.md", "x").await;
    let mut stale = item("/x.md", "y");
    stale.if_version = Some(9);
    let (status, code, index) = error_of(batch(&app, vec![item("/new.md", "n"), stale]).await).await;
    assert_eq!((status, code.as_str(), index), (412, "version_conflict", Some(1)));
    assert_eq!(count(&app, "SELECT count(*) FROM nodes WHERE path = '/new.md'").await, 0);
}

#[tokio::test]
async fn validation_errors_name_the_item() {
    let app = TestApp::spawn().await;
    let (_, code, index) = error_of(batch(&app, vec![item("/a.md", "x"), item("/a.md/b.md", "y")]).await).await;
    assert_eq!((code.as_str(), index), ("not_a_directory", Some(1)));
    let (_, code, index) = error_of(batch(&app, vec![item("/d.md", "x"), item("/d.md", "y")]).await).await;
    assert_eq!((code.as_str(), index), ("invalid_request", Some(1)));
    let huge = "x".repeat(300 * 1024);
    let (status, _, index) = error_of(batch(&app, vec![item("/big.md", &huge)]).await).await;
    assert_eq!((status, index), (413, Some(0)));
}

#[tokio::test]
async fn resolution_errors_name_the_item() {
    let app = TestApp::spawn().await;
    app.root().put_text("/f.md", "x").await;
    let (status, code, index) = error_of(batch(&app, vec![item("/ok.md", "x"), item("/f.md/x.md", "y")]).await).await;
    assert_eq!((status, code.as_str(), index), (409, "not_a_directory", Some(1)));
}

#[tokio::test]
async fn items_that_nest_through_a_link_are_rejected() {
    let app = TestApp::spawn().await;
    app.root().put_text("/target/existing.md", "x").await;
    let link = CreateLinkRequest { path: FsPath::parse("/alias").unwrap(), target: FsPath::parse("/target").unwrap(), traverse: false };
    app.root().request(Method::POST, "/v1/links").json(&link).send().await.unwrap();

    let (status, code, index) = error_of(batch(&app, vec![item("/alias/new", "a"), item("/target/new/child", "b")]).await).await;
    assert_eq!((status, code.as_str(), index), (409, "not_a_directory", Some(1)));
    assert_eq!(count(&app, "SELECT count(*) FROM nodes WHERE path LIKE '/target/new%'").await, 0);
}

#[tokio::test]
async fn a_key_claimed_by_a_concurrent_write_is_an_external_key_conflict() {
    let app = TestApp::spawn().await;
    app.root().put_text("/seed.md", "x").await;
    let tenant = app.tenant_uuid().await;

    // A concurrent writer inserts the key without committing: the batch's precheck cannot see
    // it, and the batch's insert then waits on the unique index until the writer commits.
    let mut racer = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, external_key, content, content_sha256, size_bytes, created_by, modified_by)
         SELECT tenant_id, '/other.md', 'file', id, 'src:race', 'x', sha256('x'::bytea), 1, 'racer', 'racer'
         FROM nodes WHERE path = '/'",
    )
    .execute(&mut *racer)
    .await
    .unwrap();
    let commit_later = async move {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        racer.commit().await.unwrap();
    };
    let mut keyed = item("/kb/x.md", "x");
    keyed.external_key = Some("src:race".into());
    let (response, ()) = tokio::join!(batch(&app, vec![item("/kb/plain.md", "p"), keyed]), commit_later);

    let (status, code, index) = error_of(response).await;
    assert_eq!((status, code.as_str(), index), (409, "external_key_conflict", Some(1)));
}

#[tokio::test]
async fn external_keys_upsert_only_at_the_same_path() {
    let app = TestApp::spawn().await;
    let mut first = item("/kb/doc.md", "v1");
    first.external_key = Some("src:1".into());
    assert_eq!(batch(&app, vec![first.clone()]).await.status(), 200);
    first.content = "v2".into();
    assert_eq!(batch(&app, vec![first]).await.status(), 200);
    let mut moved = item("/kb/renamed.md", "v3");
    moved.external_key = Some("src:1".into());
    let (status, code, index) = error_of(batch(&app, vec![moved]).await).await;
    assert_eq!((status, code.as_str(), index), (409, "external_key_conflict", Some(0)));
}

#[tokio::test]
async fn acl_links_and_snapshots_apply_per_item() {
    let app = TestApp::spawn().await;
    app.root().put_text("/conv/c1/t.md", "x").await;
    let link = CreateLinkRequest { path: FsPath::parse("/me/c1").unwrap(), target: FsPath::parse("/conv/c1").unwrap(), traverse: true };
    app.root().request(Method::POST, "/v1/links").json(&link).send().await.unwrap();
    let anchor = PutAnchorRequest { path: FsPath::parse("/kept").unwrap(), snapshots: Some(true) };
    app.root().request(Method::PUT, "/v1/anchors").json(&anchor).send().await.unwrap();

    let response = batch(&app, vec![item("/me/c1/new.md", "via link"), item("/kept/s.md", "snap")]).await;
    assert_eq!(response.status(), 200);
    assert_eq!(count(&app, "SELECT count(*) FROM nodes WHERE path = '/conv/c1/new.md'").await, 1);
    assert_eq!(count(&app, "SELECT count(*) FROM snapshots").await, 1);

    let reader = app.user("alice").scope("fs:read").request(Method::POST, "/v1/write-batch")
        .json(&WriteBatchRequest { items: vec![item("/r.md", "x")] }).send().await.unwrap();
    assert_eq!(reader.status(), 403);
}

#[tokio::test]
async fn handles_a_large_batch() {
    let app = TestApp::spawn().await;
    let items: Vec<_> = (0..500).map(|i| item(&format!("/bulk/f{}/doc{i}.md", i % 37), "content")).collect();
    let response = batch(&app, items).await;
    assert_eq!(response.status(), 200);
    assert_eq!(count(&app, "SELECT count(*) FROM nodes WHERE kind = 'file'").await, 500);
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test batch`
Expected: compile errors (`WriteBatchItem` missing).

- [ ] **Step 3: Add the proto types**

```rust
use crate::types::EntryMeta;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteBatchItem {
    pub path: FsPath,
    pub content: String,
    pub media_type: Option<String>,
    pub external_key: Option<String>,
    pub metadata: Option<serde_json::Value>,
    pub if_version: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteBatchRequest {
    pub items: Vec<WriteBatchItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteBatchResponse {
    pub items: Vec<EntryMeta>,
}
```

- [ ] **Step 4: Refactor the resolver and add `resolve_batch`**

Replace the body of `store/resolver.rs` after `chain_rows` with:

```rust
enum ChainOutcome {
    Follow { link_path: FsPath, link_carrier: Uuid, target: FsPath },
    Done { carrier_id: Uuid, snapshots: bool, node: Option<NodeRow> },
}

/// One hop of resolution over already-loaded rows for `physical`'s chain.
fn evaluate_chain(
    requested: &FsPath,
    physical: &FsPath,
    rows: &HashMap<String, NodeRow>,
    follow_final: FollowFinal,
) -> AppResult<ChainOutcome> {
    let chain = physical.ancestors_and_self();
    let last = chain.len() - 1;
    for (depth, step) in chain.iter().enumerate() {
        let Some(row) = rows.get(step.as_str()) else { continue };
        let is_final = depth == last;
        match row.kind.as_str() {
            "file" if !is_final => return Err(AppError::not_a_directory(requested)),
            "link" if !is_final || follow_final == FollowFinal::Yes => {
                let target = row
                    .target_path
                    .as_deref()
                    .and_then(|t| FsPath::parse(t).ok())
                    .ok_or_else(|| AppError::not_found(requested))?;
                return Ok(ChainOutcome::Follow { link_path: step.clone(), link_carrier: row.acl_node_id, target });
            }
            _ => {}
        }
    }
    let deepest = chain
        .iter()
        .rev()
        .find_map(|step| rows.get(step.as_str()))
        .ok_or_else(|| AppError::internal("tenant has no root anchor"))?;
    let snapshots = chain
        .iter()
        .rev()
        .filter_map(|step| rows.get(step.as_str()))
        .find(|row| row.kind == "dir" && row.snapshots.is_some())
        .and_then(|row| row.snapshots)
        .unwrap_or(false);
    Ok(ChainOutcome::Done { carrier_id: deepest.acl_node_id, snapshots, node: rows.get(physical.as_str()).cloned() })
}

pub async fn resolve(
    conn: &mut PgConnection,
    tenant: Uuid,
    requested: &FsPath,
    follow_final: FollowFinal,
    max_hops: u8,
) -> AppResult<Resolved> {
    let mut physical = requested.clone();
    let mut traversed_links = Vec::new();
    for _ in 0..=max_hops {
        let rows = chain_rows(conn, tenant, &physical).await?;
        match evaluate_chain(requested, &physical, &rows, follow_final)? {
            ChainOutcome::Follow { link_path, link_carrier, target } => {
                physical = physical.rebase(&link_path, &target);
                traversed_links.push(TraversedLink { link_path, link_carrier });
            }
            ChainOutcome::Done { carrier_id, snapshots, node } => {
                return Ok(Resolved { requested: requested.clone(), physical, node, carrier_id, snapshots, traversed_links });
            }
        }
    }
    Err(AppError::link_loop(requested))
}

/// Resolves many paths with one query for all their chains. Items that cross a link fall
/// back to `resolve`, which follows the link with one query per hop.
pub async fn resolve_batch(conn: &mut PgConnection, tenant: Uuid, paths: &[FsPath], max_hops: u8) -> AppResult<Vec<Resolved>> {
    let chain: std::collections::BTreeSet<String> = paths
        .iter()
        .flat_map(|p| p.ancestors_and_self())
        .map(|p| p.as_str().to_owned())
        .collect();
    let chain: Vec<String> = chain.into_iter().collect();
    let rows: Vec<NodeRow> = sqlx::query_as(&format!(
        "SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND n.path = ANY($2)"
    ))
    .bind(tenant)
    .bind(&chain)
    .fetch_all(&mut *conn)
    .await?;
    let rows: HashMap<String, NodeRow> = rows.into_iter().map(|r| (r.path.clone(), r)).collect();

    let mut resolved = Vec::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        let at_item = |error: AppError| error.with_item_index(index);
        match evaluate_chain(path, path, &rows, FollowFinal::Yes).map_err(at_item)? {
            ChainOutcome::Done { carrier_id, snapshots, node } => resolved.push(Resolved {
                requested: path.clone(),
                physical: path.clone(),
                node,
                carrier_id,
                snapshots,
                traversed_links: Vec::new(),
            }),
            ChainOutcome::Follow { .. } => {
                resolved.push(resolve(conn, tenant, path, FollowFinal::Yes, max_hops).await.map_err(at_item)?);
            }
        }
    }
    Ok(resolved)
}
```

Run `cargo test -p mindmount-server --test resolver` and confirm Plan 1's 6 resolver tests still pass.

- [ ] **Step 5: Add `check_cached` to `store/access.rs`**

```rust
use std::collections::HashMap;

#[derive(Default)]
pub struct PermCache(HashMap<Uuid, Perm>);

async fn cached_perm(conn: &mut PgConnection, tenant: Uuid, caller: &Caller, carrier: Uuid, cache: &mut PermCache) -> AppResult<Perm> {
    if let Some(perm) = cache.0.get(&carrier) {
        return Ok(*perm);
    }
    let perm = carrier_perm(conn, tenant, caller, carrier).await?;
    cache.0.insert(carrier, perm);
    Ok(perm)
}

pub async fn check_cached(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
    need: Need,
    cache: &mut PermCache,
) -> AppResult<Perm> {
    if !paths_allow(caller, &[&resolved.requested, &resolved.physical]) {
        return Err(AppError::forbidden("path is outside the token's allowed paths"));
    }
    for link in &resolved.traversed_links {
        if !cached_perm(conn, tenant, caller, link.link_carrier, cache).await?.read {
            return Err(AppError::not_found(&resolved.requested));
        }
    }
    let perm = cached_perm(conn, tenant, caller, resolved.carrier_id, cache).await?;
    if !perm.read {
        return Err(AppError::not_found(&resolved.requested));
    }
    if need == Need::Write && !perm.write {
        return Err(AppError::forbidden("no write access"));
    }
    Ok(perm)
}
```

- [ ] **Step 6: Add `record_changes_batch` to `store/audit.rs`**

```rust
use std::collections::HashMap;

pub async fn record_changes_batch(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    records: &[ChangeRecord<'_>],
) -> AppResult<HashMap<Uuid, i64>> {
    let node_ids: Vec<Uuid> = records.iter().map(|r| r.node_id).collect();
    let ops: Vec<&str> = records.iter().map(|r| r.op.as_str()).collect();
    let paths: Vec<&str> = records.iter().map(|r| r.path.as_str()).collect();
    let old_paths: Vec<Option<&str>> = records.iter().map(|r| r.old_path.map(FsPath::as_str)).collect();
    let acls: Vec<Uuid> = records.iter().map(|r| r.acl_node_id).collect();
    let old_acls: Vec<Option<Uuid>> = records.iter().map(|r| r.old_acl_node_id).collect();
    let shas: Vec<Option<Vec<u8>>> = records.iter().map(|r| r.content_sha256.map(<[u8]>::to_vec)).collect();
    let sizes: Vec<Option<i64>> = records.iter().map(|r| r.size_bytes).collect();
    let rows: Vec<(Uuid, i64)> = sqlx::query_as(
        "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, old_path, acl_node_id,
                              old_acl_node_id, content_sha256, size_bytes, actor, context)
         SELECT $1, $2, u.node_id, u.op, u.path, u.old_path, u.acl, u.old_acl, u.sha, u.size, $3, $4
         FROM unnest($5::uuid[], $6::text[], $7::text[], $8::text[], $9::uuid[], $10::uuid[], $11::bytea[], $12::bigint[])
              AS u(node_id, op, path, old_path, acl, old_acl, sha, size)
         RETURNING node_id, id",
    )
    .bind(tenant)
    .bind(request.operation_id)
    .bind(&request.actor)
    .bind(&request.context)
    .bind(&node_ids)
    .bind(&ops)
    .bind(&paths)
    .bind(&old_paths)
    .bind(&acls)
    .bind(&old_acls)
    .bind(&shas)
    .bind(&sizes)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().collect())
}
```

- [ ] **Step 7: Implement `store/batch.rs` (write part)**

```rust
use std::collections::{HashMap, HashSet};

use mindmount_proto::api::WriteBatchItem;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{Need, PermCache, check_cached};
use super::audit::{ChangeOp, ChangeRecord, RequestContext, SnapshotRecord, record_changes_batch, record_snapshot};
use super::locks::lock_paths;
use super::node::{NODE_COLUMNS, NODE_FROM, NodeRow};
use super::resolver::{Resolved, resolve_batch};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

const MAX_RESOLVE_RETRIES: usize = 3;

fn at(index: usize) -> impl Fn(AppError) -> AppError {
    move |error| error.with_item_index(index)
}

/// Request-shape checks that need no database: limits, duplicates, nesting inside the batch.
fn validate_items(items: &[WriteBatchItem], max_items: usize, inline_max: usize) -> AppResult<()> {
    if items.is_empty() {
        return Err(AppError::invalid_request("items must not be empty"));
    }
    if items.len() > max_items {
        return Err(AppError::too_large(format!("at most {max_items} items per batch")));
    }
    let paths: HashSet<&str> = items.iter().map(|i| i.path.as_str()).collect();
    let mut seen_paths = HashSet::new();
    let mut seen_keys = HashSet::new();
    for (index, item) in items.iter().enumerate() {
        if item.content.len() > inline_max {
            return Err(AppError::too_large(format!("item content exceeds {inline_max} bytes; use PUT")).with_item_index(index));
        }
        if !seen_paths.insert(item.path.as_str()) {
            return Err(AppError::invalid_request("duplicate path in batch").with_item_index(index));
        }
        if item.path.is_root() {
            return Err(AppError::is_a_directory(&item.path).with_item_index(index));
        }
        if item.path.ancestors().iter().any(|a| paths.contains(a.as_str())) {
            return Err(AppError::not_a_directory(&item.path).with_item_index(index));
        }
        if let Some(key) = &item.external_key {
            if !seen_keys.insert(key.as_str()) {
                return Err(AppError::invalid_request("duplicate external_key in batch").with_item_index(index));
            }
        }
    }
    Ok(())
}

/// Bounds are computed in Rust and passed as columns. Under row-level security an index
/// condition must compare against a parameter or column, never an expression like `p || '/'`
/// (`textcat` is not leakproof, so it would force a scan per path).
async fn new_paths_with_descendants(conn: &mut PgConnection, tenant: Uuid, paths: &[FsPath]) -> AppResult<HashSet<String>> {
    let (los, his): (Vec<String>, Vec<String>) = paths.iter().map(FsPath::descendant_bounds).unzip();
    let raw: Vec<&str> = paths.iter().map(FsPath::as_str).collect();
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT u.p FROM unnest($2::text[], $3::text[], $4::text[]) AS u(p, lo, hi)
         WHERE EXISTS (SELECT 1 FROM nodes n WHERE n.tenant_id = $1 AND n.path > u.lo AND n.path < u.hi)",
    )
    .bind(tenant)
    .bind(&raw)
    .bind(&los)
    .bind(&his)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().collect())
}

pub async fn write_batch(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    items: &[WriteBatchItem],
) -> AppResult<Vec<EntryMeta>> {
    let limits = &state.config.limits;
    let settings = state.settings(tenant).await?;
    validate_items(items, limits.write_batch_max_items, settings.inline_text_max_bytes)?;
    let paths: Vec<FsPath> = items.iter().map(|i| i.path.clone()).collect();

    for _ in 0..MAX_RESOLVE_RETRIES {
        let mut tx = state.db.tenant_tx(tenant).await?;
        let first = resolve_batch(&mut tx, tenant, &paths, limits.max_link_hops).await?;
        let exclusive: Vec<FsPath> = first.iter().map(|r| r.physical.clone()).collect();
        let shared: Vec<FsPath> = exclusive.iter().flat_map(FsPath::ancestors).collect();
        lock_paths(&mut tx, tenant, &exclusive, &shared).await?;
        let resolved = resolve_batch(&mut tx, tenant, &paths, limits.max_link_hops).await?;
        if resolved.iter().zip(&first).any(|(a, b)| a.physical != b.physical) {
            tx.rollback().await?;
            continue;
        }
        let entries = write_locked_batch(&mut tx, tenant, caller, request, items, &resolved).await?;
        tx.commit().await?;
        return Ok(entries);
    }
    Err(AppError::unavailable("paths kept changing during the batch; retry"))
}

/// Links can make two items nest physically although their requested paths do not
/// (`/alias/new` and `/target/new/child` with `/alias -> /target`). Inserting both would put a
/// file above another node (invariant 2), so the descendant item fails.
fn reject_physical_nesting(resolved: &[Resolved]) -> AppResult<()> {
    let physical: HashSet<&str> = resolved.iter().map(|r| r.physical.as_str()).collect();
    for (index, r) in resolved.iter().enumerate() {
        if r.physical.ancestors().iter().any(|a| physical.contains(a.as_str())) {
            return Err(AppError::not_a_directory(&r.requested).with_item_index(index));
        }
    }
    Ok(())
}

/// Another transaction can claim an `external_key` between the precheck and this write, and
/// the unique index then rejects ours. Report that as the conflict it is, naming the item
/// whose key appears in the violation detail (`Key (tenant_id, external_key)=(…, key)`).
fn external_key_race<'p>(batch: &'p [&'p Prepared<'p>]) -> impl Fn(sqlx::Error) -> AppError + 'p {
    move |error| {
        let Some(db) = error.as_database_error() else { return AppError::from(error) };
        let is_key_violation = db.is_unique_violation() && db.constraint().is_some_and(|c| c.contains("external_key"));
        if !is_key_violation {
            return AppError::from(error);
        }
        let detail = db.try_downcast_ref::<sqlx::postgres::PgDatabaseError>().and_then(|pg| pg.detail()).unwrap_or_default();
        let culprit = batch.iter().find_map(|p| {
            let key = p.item.external_key.as_deref()?;
            detail.contains(&format!(", {key})")).then_some((p.index, key))
        });
        match culprit {
            Some((index, key)) => AppError::external_key_conflict(key).with_item_index(index),
            None => AppError::external_key_conflict("claimed by a concurrent write"),
        }
    }
}

struct Prepared<'a> {
    index: usize,
    item: &'a WriteBatchItem,
    resolved: &'a Resolved,
    sha: [u8; 32],
    existing: Option<(Uuid, i64)>,
}

async fn write_locked_batch(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    items: &[WriteBatchItem],
    resolved: &[Resolved],
) -> AppResult<Vec<EntryMeta>> {
    let mut physical_seen = HashSet::new();
    let mut cache = PermCache::default();
    for (index, r) in resolved.iter().enumerate() {
        if !physical_seen.insert(r.physical.as_str()) {
            return Err(AppError::invalid_request("two items resolve to the same file").with_item_index(index));
        }
        check_cached(conn, tenant, caller, r, Need::Write, &mut cache).await.map_err(at(index))?;
        if r.node.as_ref().is_some_and(|n| n.kind != "file") {
            return Err(AppError::is_a_directory(&r.requested).with_item_index(index));
        }
    }
    reject_physical_nesting(resolved)?;

    let existing_ids: Vec<Uuid> = resolved.iter().filter_map(|r| r.node.as_ref().map(|n| n.id)).collect();
    let versions: HashMap<Uuid, i64> = sqlx::query_as::<_, (Uuid, i64)>(
        "SELECT id, version FROM nodes WHERE tenant_id = $1 AND id = ANY($2) FOR UPDATE",
    )
    .bind(tenant)
    .bind(&existing_ids)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();

    let new_paths: Vec<FsPath> = resolved.iter().filter(|r| r.node.is_none()).map(|r| r.physical.clone()).collect();
    let blocked = new_paths_with_descendants(conn, tenant, &new_paths).await?;
    let keys: Vec<String> = items.iter().filter_map(|i| i.external_key.clone()).collect();
    let key_holders: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT external_key, path FROM nodes WHERE tenant_id = $1 AND external_key = ANY($2)",
    )
    .bind(tenant)
    .bind(&keys)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();

    let mut prepared = Vec::with_capacity(items.len());
    for (index, (item, r)) in items.iter().zip(resolved).enumerate() {
        let existing = r.node.as_ref().map(|n| (n.id, versions[&n.id]));
        match (item.if_version, existing) {
            (Some(_), None) => return Err(AppError::version_conflict("file does not exist").with_item_index(index)),
            (Some(expected), Some((_, current))) if expected != current => {
                return Err(AppError::version_conflict("file changed since it was read").with_item_index(index));
            }
            _ => {}
        }
        if existing.is_none() && blocked.contains(r.physical.as_str()) {
            return Err(AppError::is_a_directory(&r.requested).with_item_index(index));
        }
        if let Some(key) = &item.external_key {
            if key_holders.get(key).is_some_and(|holder| holder != r.physical.as_str()) {
                return Err(AppError::external_key_conflict(key).with_item_index(index));
            }
        }
        let sha: [u8; 32] = Sha256::digest(item.content.as_bytes()).into();
        prepared.push(Prepared { index, item, resolved: r, sha, existing });
    }

    let (updates, inserts): (Vec<&Prepared>, Vec<&Prepared>) = prepared.iter().partition(|p| p.existing.is_some());
    apply_updates(conn, tenant, request, &updates).await?;
    let inserted_ids = apply_inserts(conn, tenant, request, &inserts).await?;

    let node_ids: Vec<Uuid> = prepared
        .iter()
        .map(|p| p.existing.map(|(id, _)| id).unwrap_or_else(|| inserted_ids[p.resolved.physical.as_str()]))
        .collect();
    let nodes: HashMap<Uuid, NodeRow> = sqlx::query_as::<_, NodeRow>(&format!(
        "SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND n.id = ANY($2)"
    ))
    .bind(tenant)
    .bind(&node_ids)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|n| (n.id, n))
    .collect();

    let records: Vec<ChangeRecord> = prepared
        .iter()
        .zip(&node_ids)
        .map(|(p, id)| ChangeRecord {
            node_id: *id,
            op: if p.existing.is_some() { ChangeOp::Write } else { ChangeOp::Create },
            path: &p.resolved.physical,
            old_path: None,
            acl_node_id: nodes[id].acl_node_id,
            old_acl_node_id: None,
            content_sha256: Some(&p.sha),
            size_bytes: Some(p.item.content.len() as i64),
        })
        .collect();
    let change_ids = record_changes_batch(conn, tenant, request, &records).await?;
    for (p, id) in prepared.iter().zip(&node_ids) {
        if p.resolved.snapshots {
            record_snapshot(
                conn,
                tenant,
                &SnapshotRecord {
                    change_id: change_ids[id],
                    node_id: *id,
                    acl_node_id: nodes[id].acl_node_id,
                    content: Some(&p.item.content),
                    blob_sha256: None,
                    content_sha256: &p.sha,
                    size_bytes: p.item.content.len() as i64,
                },
            )
            .await
            .map_err(at(p.index))?;
        }
    }
    Ok(prepared.iter().zip(&node_ids).map(|(p, id)| nodes[id].to_entry(&p.item.path, true)).collect())
}

fn media_type(item: &WriteBatchItem) -> Option<String> {
    item.media_type
        .clone()
        .or_else(|| mime_guess::from_path(item.path.name()).first().map(|m| m.essence_str().to_owned()))
}

async fn apply_updates(conn: &mut PgConnection, tenant: Uuid, request: &RequestContext, updates: &[&Prepared<'_>]) -> AppResult<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let ids: Vec<Uuid> = updates.iter().map(|p| p.existing.expect("update").0).collect();
    let contents: Vec<&str> = updates.iter().map(|p| p.item.content.as_str()).collect();
    let shas: Vec<Vec<u8>> = updates.iter().map(|p| p.sha.to_vec()).collect();
    let sizes: Vec<i64> = updates.iter().map(|p| p.item.content.len() as i64).collect();
    let media: Vec<Option<String>> = updates.iter().map(|p| media_type(p.item)).collect();
    let metadata: Vec<Option<serde_json::Value>> = updates.iter().map(|p| p.item.metadata.clone()).collect();
    let keys: Vec<Option<String>> = updates.iter().map(|p| p.item.external_key.clone()).collect();
    sqlx::query(
        "UPDATE nodes n SET content = u.content, blob_sha256 = NULL, content_sha256 = u.sha, size_bytes = u.size,
                media_type = coalesce(u.media, n.media_type), metadata = coalesce(u.meta, n.metadata),
                external_key = coalesce(u.ekey, n.external_key),
                version = n.version + 1, modified_by = $9, modified_at = now()
         FROM unnest($2::uuid[], $3::text[], $4::bytea[], $5::bigint[], $6::text[], $7::jsonb[], $8::text[])
              AS u(id, content, sha, size, media, meta, ekey)
         WHERE n.tenant_id = $1 AND n.id = u.id",
    )
    .bind(tenant)
    .bind(&ids)
    .bind(&contents)
    .bind(&shas)
    .bind(&sizes)
    .bind(&media)
    .bind(&metadata)
    .bind(&keys)
    .bind(&request.actor)
    .execute(&mut *conn)
    .await
    .map_err(external_key_race(updates))?;
    Ok(())
}

async fn apply_inserts(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    inserts: &[&Prepared<'_>],
) -> AppResult<HashMap<String, Uuid>> {
    if inserts.is_empty() {
        return Ok(HashMap::new());
    }
    let paths: Vec<&str> = inserts.iter().map(|p| p.resolved.physical.as_str()).collect();
    let carriers: Vec<Uuid> = inserts.iter().map(|p| p.resolved.carrier_id).collect();
    let contents: Vec<&str> = inserts.iter().map(|p| p.item.content.as_str()).collect();
    let shas: Vec<Vec<u8>> = inserts.iter().map(|p| p.sha.to_vec()).collect();
    let sizes: Vec<i64> = inserts.iter().map(|p| p.item.content.len() as i64).collect();
    let media: Vec<Option<String>> = inserts.iter().map(|p| media_type(p.item)).collect();
    let metadata: Vec<Option<serde_json::Value>> = inserts.iter().map(|p| p.item.metadata.clone()).collect();
    let keys: Vec<Option<String>> = inserts.iter().map(|p| p.item.external_key.clone()).collect();
    let rows: Vec<(String, Uuid)> = sqlx::query_as(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, external_key, content, content_sha256,
                            size_bytes, media_type, metadata, created_by, modified_by)
         SELECT $1, u.path, 'file', u.acl, u.ekey, u.content, u.sha, u.size, u.media, coalesce(u.meta, '{}'::jsonb), $10, $10
         FROM unnest($2::text[], $3::uuid[], $4::text[], $5::bytea[], $6::bigint[], $7::text[], $8::jsonb[], $9::text[])
              AS u(path, acl, content, sha, size, media, meta, ekey)
         RETURNING path, id",
    )
    .bind(tenant)
    .bind(&paths)
    .bind(&carriers)
    .bind(&contents)
    .bind(&shas)
    .bind(&sizes)
    .bind(&media)
    .bind(&metadata)
    .bind(&keys)
    .bind(&request.actor)
    .fetch_all(&mut *conn)
    .await
    .map_err(external_key_race(inserts))?;
    Ok(rows.into_iter().collect())
}
```

`AppError::external_key_conflict` maps to `409 external_key_conflict`. Each partition of the
`nodes_external_key` index gets its own index name derived from the parent's, so the
constraint name is matched with `contains("external_key")` rather than equality.

Add `pub mod batch;` to `store/mod.rs`.

- [ ] **Step 8: Add the handler, body limit and route**

`src/api/batch.rs`:

```rust
use mindmount_proto::api::{WriteBatchRequest, WriteBatchResponse};
use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;

use super::admin::request_context;
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::AppResult;
use crate::store::batch::write_batch;

pub async fn write_batch_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<WriteBatchRequest>,
) -> AppResult<Json<WriteBatchResponse>> {
    caller.require_write()?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    Ok(Json(WriteBatchResponse { items: write_batch(&state, tenant, &caller, &request, &body.items).await? }))
}
```

Change `api::routes` to take the limits and add the route with its own body limit:

```rust
use axum::extract::DefaultBodyLimit;

use crate::config::Limits;

pub fn routes(limits: &Limits) -> Router<AppState> {
    Router::new()
        // ...existing routes unchanged...
        .route(
            "/v1/write-batch",
            axum::routing::post(batch::write_batch_handler).layer(DefaultBodyLimit::max(limits.write_batch_max_bytes)),
        )
}
```

In `app.rs::router`, call `crate::api::routes(&state.config.limits)`. Add `pub mod batch;` to `api/mod.rs`.

- [ ] **Step 9: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test batch --test resolver`
Expected: 9 batch tests and 6 resolver tests pass.

- [ ] **Step 10: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): all-or-nothing write-batch with grouped resolution and audit

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 10: `read-batch` and `lookup`

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (add the read-batch and lookup types)
- Modify: `crates/mindmount-server/src/store/batch.rs` (add `read_batch`, `lookup`)
- Modify: `src/api/batch.rs`, `src/api/mod.rs`
- Modify: `crates/mindmount-server/tests/batch.rs` (append tests)

**Interfaces:**
- Consumes (Plan 1): `Db::tenant_read_tx(tenant)` (a `REPEATABLE READ READ ONLY` tenant transaction), `access::check_traversed_links(conn, tenant, caller, resolved) -> AppResult<()>` (`not_found` when a traversed link's carrier is unreadable), `files::has_descendants`.
- Produces:
  - Proto:
    - `ReadBatchRequest { paths: Option<Vec<FsPath>>, prefix: Option<FsPath>, max_bytes: Option<usize> }`: exactly one of `paths` or `prefix`.
    - `ReadBatchLine`, untagged: `Item(ReadBatchItem)` or `Summary(ReadBatchSummary)`.
    - `ReadBatchItem { path: FsPath, meta: Option<EntryMeta>, content: Option<String>, error: Option<ErrorCode> }`
    - `ReadBatchSummary { complete: bool }`
    - `LookupRequest { node_ids: Option<Vec<Uuid>>, external_keys: Option<Vec<String>> }`, `LookupResponse { entries: Vec<EntryMeta> }`
  - `store::batch::read_batch(state, tenant, caller, request: &ReadBatchRequest) -> AppResult<Vec<ReadBatchLine>>`
  - `store::batch::lookup(state, tenant, caller, request: &LookupRequest) -> AppResult<Vec<EntryMeta>>`
  - `POST /v1/read-batch` (`fs:read`) returns `application/x-ndjson`: one `ReadBatchItem` per line, then one `ReadBatchSummary`.
  - `POST /v1/lookup` (`fs:read`) returns `LookupResponse`.
- Rules:
  - **`paths` mode:** at most `limits.batch_max_paths` paths. Each item reports its own error and never fails the whole response: `not_found`, or `is_a_directory` for an anchor or an implicit folder.
  - **`prefix` mode:** returns readable files under the prefix in byte order. It does not descend into links; searching through links is `glob`/`grep` in Plan 3. Paths are shown under the requested prefix. Every link traversed to reach the prefix must be readable (`check_traversed_links`); otherwise the request is `not_found`, exactly like a normal read through that link. At most `limits.batch_max_paths` entries.
  - **Both modes:** blob files return `meta` without `content`. Each entry costs its content bytes plus its path bytes plus `ENTRY_OVERHEAD_BYTES` (256, for `meta` and JSON framing), so empty and blob files are not free. Output stops when the next entry would exceed `max_bytes` (default and cap: `limits.read_batch_max_bytes`) or the entry cap; the summary then says `complete: false`.
  - **Consistency:** both modes read inside `Db::tenant_read_tx` (`REPEATABLE READ READ ONLY`), so every entry's metadata and content come from one snapshot.
  - **`lookup`:** returns only nodes whose carrier the caller can read and whose physical path passes `paths`. It returns physical paths. At most `limits.batch_max_paths` ids or keys.

The response is assembled in memory up to `read_batch_max_bytes` (32 MiB by default) and
sent as one body. A truly streamed response can replace this later without changing the
wire format.

- [ ] **Step 1: Append the failing tests to `tests/batch.rs`**

```rust
use mindmount_proto::api::{AclEntry, LookupRequest, LookupResponse, PrincipalType, ReadBatchLine, ReadBatchRequest, SetAclRequest};
use mindmount_proto::error::ErrorCode;

async fn read_batch(actor: common::Actor<'_>, request: &ReadBatchRequest) -> Vec<ReadBatchLine> {
    let response = actor.request(Method::POST, "/v1/read-batch").json(request).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/x-ndjson");
    response.text().await.unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

#[tokio::test]
async fn read_batch_by_paths_reports_per_item_errors() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "alpha").await;
    app.root().put_text("/d/x.md", "x").await;
    app.root().request(Method::PUT, &common::Actor::file_url("/b.bin")).body(vec![0xff_u8; 10]).send().await.unwrap();
    let request = ReadBatchRequest {
        paths: Some(["/a.md", "/missing.md", "/b.bin", "/d"].iter().map(|p| FsPath::parse(p).unwrap()).collect()),
        prefix: None,
        max_bytes: None,
    };
    let lines = read_batch(app.root(), &request).await;
    let ReadBatchLine::Item(a) = &lines[0] else { panic!() };
    assert_eq!(a.content.as_deref(), Some("alpha"));
    let ReadBatchLine::Item(missing) = &lines[1] else { panic!() };
    assert_eq!(missing.error, Some(ErrorCode::NotFound));
    let ReadBatchLine::Item(blob) = &lines[2] else { panic!() };
    assert!(blob.meta.is_some() && blob.content.is_none());
    let ReadBatchLine::Item(folder) = &lines[3] else { panic!() };
    assert_eq!(folder.error, Some(ErrorCode::IsADirectory), "implicit folder");
    assert!(matches!(lines[4], ReadBatchLine::Summary(ref s) if s.complete));
}

#[tokio::test]
async fn read_batch_by_prefix_hides_unreadable_files_and_respects_the_budget() {
    let app = TestApp::spawn().await;
    for i in 0..5 {
        app.root().put_text(&format!("/kb/f{i}.md"), "0123456789").await;
    }
    app.root().put_text("/kb/secret/s.md", "hidden").await;
    let acl = SetAclRequest {
        path: FsPath::parse("/kb/secret").unwrap(),
        entries: vec![AclEntry { principal_type: PrincipalType::User, principal_id: "bob".into(), can_read: true, can_write: true }],
    };
    app.root().request(Method::PUT, "/v1/acl").json(&acl).send().await.unwrap();

    let all = ReadBatchRequest { paths: None, prefix: Some(FsPath::parse("/kb").unwrap()), max_bytes: None };
    let lines = read_batch(app.user("alice"), &all).await;
    assert_eq!(lines.len(), 6, "5 readable files + summary");

    // Each entry costs 256 (overhead) + 9 (path "/kb/fN.md") + 10 (content) = 275 bytes.
    let budget = ReadBatchRequest { paths: None, prefix: Some(FsPath::parse("/kb").unwrap()), max_bytes: Some(600) };
    let lines = read_batch(app.user("alice"), &budget).await;
    assert_eq!(lines.len(), 3, "2 entries fit in 600 bytes + summary");
    assert!(matches!(lines[2], ReadBatchLine::Summary(ref s) if !s.complete));
}

#[tokio::test]
async fn empty_files_still_consume_the_budget_and_the_entry_cap() {
    let app = TestApp::spawn_with(|config| config.limits.batch_max_paths = 10).await;
    let items: Vec<_> = (0..20).map(|i| item(&format!("/empty/e{i:02}.md"), "")).collect();
    assert_eq!(batch(&app, items).await.status(), 200);

    let capped = ReadBatchRequest { paths: None, prefix: Some(FsPath::parse("/empty").unwrap()), max_bytes: None };
    let lines = read_batch(app.root(), &capped).await;
    assert_eq!(lines.len(), 11, "10 entries (the cap) + summary");
    assert!(matches!(lines[10], ReadBatchLine::Summary(ref s) if !s.complete));

    let small = ReadBatchRequest { paths: None, prefix: Some(FsPath::parse("/empty").unwrap()), max_bytes: Some(1_000) };
    let lines = read_batch(app.root(), &small).await;
    assert_eq!(lines.len(), 4, "3 entries of 269 bytes (256 + 13-byte path) fit in 1,000 + summary");
    assert!(matches!(lines[3], ReadBatchLine::Summary(ref s) if !s.complete));
}

#[tokio::test]
async fn prefix_through_an_unreadable_link_is_not_found() {
    let app = TestApp::spawn().await;
    app.root().put_text("/shared/doc.md", "x").await;
    app.root().put_text("/private/own.md", "x").await;
    let link = CreateLinkRequest { path: FsPath::parse("/private/alias").unwrap(), target: FsPath::parse("/shared").unwrap(), traverse: false };
    app.root().request(Method::POST, "/v1/links").json(&link).send().await.unwrap();
    let acl = SetAclRequest {
        path: FsPath::parse("/private").unwrap(),
        entries: vec![AclEntry { principal_type: PrincipalType::User, principal_id: "bob".into(), can_read: true, can_write: true }],
    };
    app.root().request(Method::PUT, "/v1/acl").json(&acl).send().await.unwrap();

    let request = ReadBatchRequest { paths: None, prefix: Some(FsPath::parse("/private/alias").unwrap()), max_bytes: None };
    let response = app.user("alice").request(Method::POST, "/v1/read-batch").json(&request).send().await.unwrap();
    assert_eq!(response.status(), 404, "alice can read /shared but not the link that leads there");
    assert_eq!(read_batch(app.user("bob"), &request).await.len(), 2, "1 file + summary");
}

#[tokio::test]
async fn item_errors_do_not_reveal_unreadable_files() {
    let app = TestApp::spawn().await;
    app.root().put_text("/private/secret.md", "x").await;
    let acl = SetAclRequest {
        path: FsPath::parse("/private").unwrap(),
        entries: vec![AclEntry { principal_type: PrincipalType::User, principal_id: "bob".into(), can_read: true, can_write: true }],
    };
    app.root().request(Method::PUT, "/v1/acl").json(&acl).send().await.unwrap();

    let request = ReadBatchRequest { paths: Some(vec![FsPath::parse("/private/secret.md/x").unwrap()]), prefix: None, max_bytes: None };
    let error_of = |lines: Vec<ReadBatchLine>| match &lines[0] {
        ReadBatchLine::Item(item) => item.error,
        ReadBatchLine::Summary(_) => panic!("expected an item"),
    };
    assert_eq!(error_of(read_batch(app.user("alice"), &request).await), Some(ErrorCode::NotFound));
    assert_eq!(error_of(read_batch(app.user("bob"), &request).await), Some(ErrorCode::NotADirectory));
}

#[tokio::test]
async fn lookup_by_id_and_external_key_filters_unreadable() {
    let app = TestApp::spawn().await;
    let mut keyed = item("/kb/k.md", "x");
    keyed.external_key = Some("src:9".into());
    let written: WriteBatchResponse = batch(&app, vec![keyed, item("/private/p.md", "y")]).await.json().await.unwrap();
    let acl = SetAclRequest {
        path: FsPath::parse("/private").unwrap(),
        entries: vec![AclEntry { principal_type: PrincipalType::User, principal_id: "bob".into(), can_read: true, can_write: true }],
    };
    app.root().request(Method::PUT, "/v1/acl").json(&acl).send().await.unwrap();

    let request = LookupRequest {
        node_ids: Some(written.items.iter().map(|e| e.node_id.unwrap()).collect()),
        external_keys: Some(vec!["src:9".into()]),
    };
    let found: LookupResponse = app.user("alice").request(Method::POST, "/v1/lookup").json(&request)
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(found.entries.len(), 1);
    assert_eq!(found.entries[0].path.as_str(), "/kb/k.md");
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test batch read_batch lookup`
Expected: compile errors (types missing).

- [ ] **Step 3: Add the proto types**

```rust
use crate::error::ErrorCode;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadBatchRequest {
    pub paths: Option<Vec<FsPath>>,
    pub prefix: Option<FsPath>,
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadBatchItem {
    pub path: FsPath,
    pub meta: Option<EntryMeta>,
    pub content: Option<String>,
    pub error: Option<ErrorCode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadBatchSummary {
    pub complete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ReadBatchLine {
    Item(ReadBatchItem),
    Summary(ReadBatchSummary),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LookupRequest {
    pub node_ids: Option<Vec<Uuid>>,
    pub external_keys: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LookupResponse {
    pub entries: Vec<EntryMeta>,
}
```

- [ ] **Step 4: Implement `read_batch` and `lookup` in `store/batch.rs`**

```rust
use mindmount_proto::api::{LookupRequest, ReadBatchItem, ReadBatchLine, ReadBatchRequest, ReadBatchSummary};

use mindmount_proto::error::ErrorCode;

use super::access::{carrier_perm, check, check_traversed_links, paths_allow, readable_carrier_ids};
use super::files::{has_descendants, read_inline_content};
use super::resolver::{FollowFinal, resolve};

const PREFIX_PAGE: i64 = 200;
/// Per-entry cost on top of the path and content bytes: the `meta` object and JSON framing.
const ENTRY_OVERHEAD_BYTES: usize = 256;

#[derive(sqlx::FromRow)]
struct NodeWithContent {
    #[sqlx(flatten)]
    node: NodeRow,
    content: Option<String>,
}

struct Budget {
    remaining_bytes: usize,
    remaining_entries: usize,
    complete: bool,
}

impl Budget {
    /// False once the next entry no longer fits, by bytes or by count; the batch then stops
    /// and reports incomplete. Empty and blob files still cost their path and the overhead,
    /// so a prefix over many of them cannot grow the response without bound.
    fn take(&mut self, path: &FsPath, content: Option<&str>) -> bool {
        let cost = ENTRY_OVERHEAD_BYTES + path.as_str().len() + content.map_or(0, str::len);
        if cost > self.remaining_bytes || self.remaining_entries == 0 {
            self.complete = false;
            return false;
        }
        self.remaining_bytes -= cost;
        self.remaining_entries -= 1;
        true
    }
}

pub async fn read_batch(state: &AppState, tenant: Uuid, caller: &Caller, request: &ReadBatchRequest) -> AppResult<Vec<ReadBatchLine>> {
    let limits = &state.config.limits;
    let mut budget = Budget {
        remaining_bytes: request.max_bytes.unwrap_or(limits.read_batch_max_bytes).min(limits.read_batch_max_bytes),
        remaining_entries: limits.batch_max_paths,
        complete: true,
    };
    let mut lines = match (&request.paths, &request.prefix) {
        (Some(paths), None) => {
            if paths.len() > limits.batch_max_paths {
                return Err(AppError::too_large(format!("at most {} paths", limits.batch_max_paths)));
            }
            read_paths(state, tenant, caller, paths, &mut budget).await?
        }
        (None, Some(prefix)) => read_prefix(state, tenant, caller, prefix, &mut budget).await?,
        _ => return Err(AppError::invalid_request("set exactly one of paths or prefix")),
    };
    lines.push(ReadBatchLine::Summary(ReadBatchSummary { complete: budget.complete }));
    Ok(lines)
}

/// Per-item errors travel inside a 200 body, so the `conceal_obstructions` middleware never
/// sees them: a structural error caused by a node the caller cannot read becomes `not_found`
/// here instead.
async fn item_error_code(conn: &mut PgConnection, tenant: Uuid, caller: &Caller, error: &AppError) -> AppResult<ErrorCode> {
    let Some(carrier) = error.obstruction_carrier else {
        return Ok(error.code);
    };
    if carrier_perm(conn, tenant, caller, carrier).await?.read {
        Ok(error.code)
    } else {
        Ok(ErrorCode::NotFound)
    }
}

async fn read_paths(state: &AppState, tenant: Uuid, caller: &Caller, paths: &[FsPath], budget: &mut Budget) -> AppResult<Vec<ReadBatchLine>> {
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let mut lines = Vec::new();
    for path in paths {
        let failed = |code| ReadBatchLine::Item(ReadBatchItem { path: path.clone(), meta: None, content: None, error: Some(code) });
        let resolved = match resolve(&mut tx, tenant, path, FollowFinal::Yes, state.config.limits.max_link_hops).await {
            Ok(resolved) => resolved,
            Err(error) => {
                lines.push(failed(item_error_code(&mut tx, tenant, caller, &error).await?));
                continue;
            }
        };
        let perm = match check(&mut tx, tenant, caller, &resolved, Need::Read).await {
            Ok(perm) => perm,
            Err(error) => {
                lines.push(failed(error.code));
                continue;
            }
        };
        let node = match resolved.node {
            Some(node) if node.kind == "file" => node,
            Some(_) => {
                lines.push(failed(ErrorCode::IsADirectory));
                continue;
            }
            None if has_descendants(&mut tx, tenant, &resolved.physical).await? => {
                lines.push(failed(ErrorCode::IsADirectory));
                continue;
            }
            None => {
                lines.push(failed(ErrorCode::NotFound));
                continue;
            }
        };
        let content = if node.blob_sha256.is_none() { Some(read_inline_content(&mut tx, tenant, node.id).await?) } else { None };
        if !budget.take(path, content.as_deref()) {
            break;
        }
        lines.push(ReadBatchLine::Item(ReadBatchItem { path: path.clone(), meta: Some(node.to_entry(path, perm.write)), content, error: None }));
    }
    tx.commit().await?;
    Ok(lines)
}

async fn read_prefix(state: &AppState, tenant: Uuid, caller: &Caller, prefix: &FsPath, budget: &mut Budget) -> AppResult<Vec<ReadBatchLine>> {
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(&mut tx, tenant, prefix, FollowFinal::Yes, state.config.limits.max_link_hops).await?;
    if !paths_allow(caller, &[&resolved.requested, &resolved.physical]) {
        return Err(AppError::forbidden("path is outside the token's allowed paths"));
    }
    check_traversed_links(&mut tx, tenant, caller, &resolved).await?;
    let readable = readable_carrier_ids(&mut tx, tenant, caller).await?;
    let (lo, hi) = resolved.physical.descendant_bounds();
    let mut after = lo;
    let mut writable: HashMap<Uuid, bool> = HashMap::new();
    let mut lines = Vec::new();
    loop {
        let page: Vec<NodeWithContent> = sqlx::query_as(&format!(
            "SELECT {NODE_COLUMNS}, n.content FROM {NODE_FROM}
             WHERE n.tenant_id = $1 AND n.path > $2 AND n.path < $3 AND n.kind = 'file'
               AND ($4::uuid[] IS NULL OR n.acl_node_id = ANY($4))
             ORDER BY n.path LIMIT $5"
        ))
        .bind(tenant)
        .bind(&after)
        .bind(&hi)
        .bind(readable.as_deref())
        .bind(PREFIX_PAGE)
        .fetch_all(&mut *tx)
        .await?;
        let Some(last) = page.last() else { break };
        after = last.node.path.clone();
        let page_len = page.len() as i64;
        for row in page {
            let shown = row.node.fs_path().rebase(&resolved.physical, prefix);
            if !budget.take(&shown, row.content.as_deref()) {
                tx.commit().await?;
                return Ok(lines);
            }
            let can_write = match writable.get(&row.node.acl_node_id) {
                Some(&w) => w,
                None => {
                    let w = carrier_perm(&mut tx, tenant, caller, row.node.acl_node_id).await?.write;
                    writable.insert(row.node.acl_node_id, w);
                    w
                }
            };
            lines.push(ReadBatchLine::Item(ReadBatchItem {
                meta: Some(row.node.to_entry(&shown, can_write)),
                path: shown,
                content: row.content,
                error: None,
            }));
        }
        if page_len < PREFIX_PAGE {
            break;
        }
    }
    tx.commit().await?;
    Ok(lines)
}

pub async fn lookup(state: &AppState, tenant: Uuid, caller: &Caller, request: &LookupRequest) -> AppResult<Vec<EntryMeta>> {
    let ids = request.node_ids.clone().unwrap_or_default();
    let keys = request.external_keys.clone().unwrap_or_default();
    if ids.len() + keys.len() > state.config.limits.batch_max_paths {
        return Err(AppError::too_large(format!("at most {} ids and keys", state.config.limits.batch_max_paths)));
    }
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let readable = readable_carrier_ids(&mut tx, tenant, caller).await?;
    let rows: Vec<NodeRow> = sqlx::query_as(&format!(
        "SELECT {NODE_COLUMNS} FROM {NODE_FROM}
         WHERE n.tenant_id = $1 AND (n.id = ANY($2) OR n.external_key = ANY($3))
           AND ($4::uuid[] IS NULL OR n.acl_node_id = ANY($4))"
    ))
    .bind(tenant)
    .bind(&ids)
    .bind(&keys)
    .bind(readable.as_deref())
    .fetch_all(&mut *tx)
    .await?;
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let path = row.fs_path();
        if !paths_allow(caller, &[&path]) {
            continue;
        }
        let can_write = carrier_perm(&mut tx, tenant, caller, row.acl_node_id).await?.write;
        entries.push(row.to_entry(&path, can_write));
    }
    tx.commit().await?;
    Ok(entries)
}
```

`EntryMeta` and `HashMap` are already imported at the top of `store/batch.rs` from Task 9. Add `use super::access::Need;` if it is not already imported.

- [ ] **Step 5: Add the handlers and routes**

Append to `src/api/batch.rs`:

```rust
use mindmount_proto::api::{LookupRequest, LookupResponse, ReadBatchRequest};
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};

use crate::error::AppError;
use crate::store::batch::{lookup, read_batch};

const NDJSON: &str = "application/x-ndjson";

pub async fn read_batch_handler(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<ReadBatchRequest>,
) -> AppResult<Response> {
    caller.require_read()?;
    let tenant = state.tenant_id(&caller).await?;
    let lines = read_batch(&state, tenant, &caller, &body).await?;
    let mut ndjson = Vec::new();
    for line in &lines {
        serde_json::to_writer(&mut ndjson, line).map_err(|e| AppError::internal(e.to_string()))?;
        ndjson.push(b'\n');
    }
    let mut response = ndjson.into_response();
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(NDJSON));
    Ok(response)
}

pub async fn lookup_handler(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<LookupRequest>,
) -> AppResult<Json<LookupResponse>> {
    caller.require_read()?;
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(LookupResponse { entries: lookup(&state, tenant, &caller, &body).await? }))
}
```

Routes:

```rust
        .route("/v1/read-batch", axum::routing::post(batch::read_batch_handler))
        .route("/v1/lookup", axum::routing::post(batch::lookup_handler))
```

- [ ] **Step 6: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test batch`
Expected: 15 tests pass.

- [ ] **Step 7: Run the whole suite**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings && cargo test`
Expected: all green.

- [ ] **Step 8: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): read-batch (paths/prefix, NDJSON) and lookup by id or key

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

## Plan 2 Done When

- `cargo test` passes, including Plan 1's suites. Plan 1's suites exercise the refactored resolver and the extracted `delete_file_locked`.
- `assert_carrier_invariant` holds after every ACL, anchor and move test.
- Every endpoint in the spec's "Files" and "Admin" tables exists. The exceptions are `?at_change=` on `GET /v1/files`, the history endpoints, and the search endpoints, which come in Plan 3.

