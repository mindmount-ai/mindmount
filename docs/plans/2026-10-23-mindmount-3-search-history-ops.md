# mindmount Server, Plan 3 of 3: Search, History, and Operations — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Finish `mindmount` v1:
- link-aware glob, grep and tree;
- the history API (changes, versions, snapshot reads, restore) with history access rules;
- background jobs (blob sweeps, snapshot retention);
- the Rust client and CLI file commands;
- OpenAPI, metrics and tracing;
- query-plan tests, a benchmark harness, CI, and the README.

**Architecture:**
- **Search** runs in SQL. A recursive scope query follows only links with `traverse = true` whose target the caller can read. Each scope is then scanned with the ACL filter inside the scan, and Rust does the exact glob or regex matching.
- **History** reads `changes` and `snapshots`, authorized by the carrier recorded on each row.
- **Background jobs** run on the one instance holding a Postgres advisory lock.

**Tech Stack:** As Plans 1–2, plus `globset`, `regex`, `regex-syntax`, `utoipa`, `metrics` with `metrics-exporter-prometheus`, `opentelemetry-otlp` with `tracing-opentelemetry`, and `aws-sdk-s3` (CLI only, for the lifecycle rule).

**Spec:** `docs/specs/2026-10-23-mindmount-server-design.md`

**Prerequisites:** Plans 1 and 2 are complete. This plan uses:
- `Db::tenant_read_tx` (`REPEATABLE READ, READ ONLY`) for every read path;
- `resolve`, `resolve_and_lock`, `check`, `check_traversed_links`, `check_cached`, `PermCache`, `carrier_perm`, `paths_allow`, `readable_carrier_ids`;
- `list_children`, `has_readable_descendant`;
- `commit_write`, `WriteRequest` (with `op_override`), `Precondition`, `read_inline_content`, `blob_object_key`;
- `record_change`, `ChangeOp`, `RequestContext`;
- `BlobStore`, `EffectiveSettings`, `AppState::settings`;
- the request helpers `request_context`, `parse_query_path` and `entry_response`;
- the test harness (`TestApp`, `Actor`, `assert_carrier_invariant`).

## Global Constraints

Plans 1–2's constraints apply unchanged. The ones this plan leans on:
- **Index rule under row-level security.** An indexed column may only be compared to a literal, a `$n` parameter, or a column. Compute bounds in Rust, or materialize them as CTE columns.
- **The ACL filter** is `acl_node_id = ANY($n::uuid[])`. `None` means no filter (admin or root).
- **Reads use `tenant_read_tx`.** Search, tree and history read one snapshot of the tenant. They end with `rollback()`: the transaction is read-only, and rollback also clears a transaction aborted by a statement timeout.
- **A traversed link is checked before any descendant fallback.** "Readable because something under it is readable" never applies through an unreadable link (`check_traversed_links` first).
- **The token's `paths` restriction applies to every path a response reveals**, including history rows, snapshots and link targets, and to `fs:admin` tokens.
- **Dependencies** are added with `cargo add`. **Commit after every task**, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

Spec rules for this plan, verbatim:
- "Links get a `traverse` flag … defaulting to false … search doesn't descend into links."
- "It detects cycles (`CYCLE … SET is_cycle`) and stops at 4 link levels and 50 scopes."
- "Patterns use Rust `regex` syntax … `regex-syntax` extracts the literals every match must contain … the pre-filter never drops a true match, and only one regex engine decides."
- "Blob-stored files are counted in `skipped_blob_files` and never read."
- "Search returns partial results flagged `complete: false`, with `truncated_reason` set to `time`, `bytes`, `scopes` or `limit`, instead of failing."
- "A row is visible when the caller can read its `acl_node_id` … If that carrier no longer exists, the row is visible to `fs:admin` only."
- "Move rows … The side the caller cannot read is redacted."
- "`at_change={id}` succeeds only if `id` is a snapshot of the node currently at `path`."
- "Restore needs read access to the snapshot (by its recorded carrier) and write access at the destination path."
- Blob lifecycle: "delete the `blobs` rows … locking with `FOR UPDATE SKIP LOCKED` … Commit. Only then delete those objects from storage."

## Defaults

| Setting | Default |
|---|---|
| Search link depth / scopes | 4 / 50 |
| `glob` results | 1,000 max, 200 default |
| `grep` | 1,000 matches max (200 default); 10 s; 200 MB scanned without a literal; `context_lines` ≤ 10 |
| `tree` | depth 3 (max 10), 20 per folder, 500 total |
| `changes` page | 100 default, 1,000 max |
| Unreferenced-blob grace | 1 h since `last_used_at` |
| Orphan-object grace | 24 h |
| Job interval | 300 s |

## File Structure

```
crates/mindmount-proto/src/api.rs          # + search, tree, history, restore types
crates/mindmount-client/                   # new crate: async client over the HTTP API
crates/mindmount-server/src/
├── config.rs                             # + JobsConfig, search limits
├── store/
│   ├── search.rs                         # scopes, glob, grep
│   ├── tree.rs                           # tree walk
│   └── history.rs                        # changes, versions, snapshot reads, restore
├── jobs.rs                               # leader lock, blob sweeps, snapshot retention
├── telemetry.rs                          # metrics middleware + /metrics, OTel init
├── openapi.rs                            # utoipa document
└── api/{search.rs, history.rs}
crates/mindmount-server/tests/
├── search.rs  tree.rs  history.rs  jobs.rs  client.rs  openapi.rs
├── query_plans.rs                        # EXPLAIN as the RLS role
└── bench.rs                              # #[ignore] benchmark harness
crates/mindmount-cli/src/{main.rs, commands.rs, lifecycle.rs}
migrations/0003_blob_reference_indexes.sql
.github/workflows/mindmount.yml            # repo root
apps/mindmount/README.md
```

---

### Task 1: Search scopes through links, and `glob`

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (add `TruncatedReason`, `GlobRequest`, `GlobResponse`)
- Modify: `crates/mindmount-server/src/config.rs` (add search limits to `Limits`)
- Create: `crates/mindmount-server/src/store/search.rs`; modify `src/store/mod.rs`
- Create: `crates/mindmount-server/src/api/search.rs`; modify `src/api/mod.rs`
- Create: `crates/mindmount-server/tests/search.rs`

**Interfaces:**
- Produces:
  - Proto:
    - `TruncatedReason::{Time, Bytes, Scopes, Limit}` (snake_case)
    - `GlobRequest { path: FsPath, pattern: String, limit: Option<usize> }`
    - `GlobResponse { paths: Vec<FsPath>, complete: bool, truncated_reason: Option<TruncatedReason> }`
  - New `Limits` fields: `search_link_depth: i32` (4), `search_max_scopes: usize` (50), `glob_max: usize` (1,000), `glob_default: usize` (200), `search_time_budget_ms: u64` (10,000).
  - `store::search`:
    - `Scope { physical: FsPath, virtual_path: FsPath, lo: String, hi: String }`
    - `SearchRoot { resolved: Resolved, readable: Option<Vec<Uuid>> }`
    - `open_search_root(conn, tenant, caller, path, max_hops) -> AppResult<SearchRoot>`: resolve the path with links followed, require every traversed link to be readable, then check read on it, or accept it when something readable is under it.
    - `load_scopes(conn, tenant, caller, root: &SearchRoot, limits: &Limits) -> Result<(Vec<Scope>, bool /*truncated*/), sqlx::Error>`: returns the raw `sqlx::Error` so callers can tell a statement timeout apart.
    - `limit_statement_time(conn, deadline: Instant) -> AppResult<bool>`: sets `statement_timeout` (transaction-local) to the time left; `false` when the budget is already spent.
    - `within_budget<T>(result: Result<T, sqlx::Error>) -> AppResult<Option<T>>`: `None` when the query hit the statement timeout (SQLSTATE `57014`).
    - `budgeted_scopes(conn, tenant, caller, root, limits, deadline: Instant) -> AppResult<Option<(Vec<Scope>, bool)>>`: `load_scopes` under the budget; `None` when time ran out.
    - `literal_prefix(pattern: &str) -> Vec<String>`: the leading glob segments that contain no `*?[{`.
    - `glob(state, tenant, caller, request: &GlobRequest) -> AppResult<GlobResponse>`
    - `SCOPES_SQL`: a `pub const` (Task 9 runs `EXPLAIN` on it).
  - Route `POST /v1/glob` (`fs:read`).
- Rules:
  - The pattern is relative to `path`. It uses `globset` with `literal_separator(true)`, so `*` doesn't cross `/` and `**` does.
  - Results are virtual paths, sorted, and capped.
  - Only files are matched; file links are listed but never searched.
  - A pattern of the form `**/<name>` with no glob characters in `<name>` uses the `(tenant_id, name, path)` index.
  - The time budget bounds the database too: every scope and page query runs with `statement_timeout` set to the time left. A timeout ends the search with `truncated_reason = time` and the results found so far.

- [ ] **Step 1: Add dependencies**

```bash
cd crates/mindmount-server && cargo add globset && cd ../..
```

- [ ] **Step 2: Write the failing tests**

`tests/search.rs`:

```rust
mod common;

use mindmount_proto::api::{AclEntry, CreateLinkRequest, GlobRequest, GlobResponse, PrincipalType, SetAclRequest};
use mindmount_proto::path::FsPath;
use common::{Actor, TestApp};
use reqwest::Method;

pub fn p(raw: &str) -> FsPath {
    FsPath::parse(raw).unwrap()
}

pub async fn link(app: &TestApp, path: &str, target: &str, traverse: bool) {
    let body = CreateLinkRequest { path: p(path), target: p(target), traverse };
    let response = app.root().request(Method::POST, "/v1/links").json(&body).send().await.unwrap();
    assert_eq!(response.status(), 201);
}

pub async fn restrict(app: &TestApp, path: &str, user: &str) {
    let body = SetAclRequest {
        path: p(path),
        entries: vec![AclEntry { principal_type: PrincipalType::User, principal_id: user.into(), can_read: true, can_write: true }],
    };
    app.root().request(Method::PUT, "/v1/acl").json(&body).send().await.unwrap();
}

async fn glob(actor: Actor<'_>, path: &str, pattern: &str, limit: Option<usize>) -> GlobResponse {
    let body = GlobRequest { path: p(path), pattern: pattern.into(), limit };
    let response = actor.request(Method::POST, "/v1/glob").json(&body).send().await.unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

fn strs(paths: &[FsPath]) -> Vec<&str> {
    paths.iter().map(FsPath::as_str).collect()
}

#[tokio::test]
async fn globs_with_star_and_double_star() {
    let app = TestApp::spawn().await;
    for f in ["/kb/a.md", "/kb/b.txt", "/kb/x/c.md", "/kb/x/y/d.md", "/other/e.md"] {
        app.root().put_text(f, "x").await;
    }
    assert_eq!(strs(&glob(app.root(), "/kb", "*.md", None).await.paths), vec!["/kb/a.md"]);
    assert_eq!(
        strs(&glob(app.root(), "/kb", "**/*.md", None).await.paths),
        vec!["/kb/a.md", "/kb/x/c.md", "/kb/x/y/d.md"]
    );
    assert_eq!(strs(&glob(app.root(), "/kb", "x/**/*.md", None).await.paths), vec!["/kb/x/c.md", "/kb/x/y/d.md"]);
    assert_eq!(strs(&glob(app.root(), "/", "**/d.md", None).await.paths), vec!["/kb/x/y/d.md"]);
}

#[tokio::test]
async fn follows_only_traversable_readable_links_with_virtual_paths() {
    let app = TestApp::spawn().await;
    app.root().put_text("/conv/c1/t.md", "x").await;
    app.root().put_text("/conv/c2/t.md", "x").await;
    app.root().put_text("/crm/acme/info.md", "x").await;
    restrict(&app, "/conv/c2", "bob").await;
    link(&app, "/me/c1", "/conv/c1", true).await;
    link(&app, "/me/c2", "/conv/c2", true).await;
    link(&app, "/me/acme", "/crm/acme", false).await;
    let found = glob(app.user("alice"), "/me", "**/*.md", None).await;
    assert_eq!(strs(&found.paths), vec!["/me/c1/t.md"]);
    assert!(found.complete);
}

#[tokio::test]
async fn link_cycles_terminate() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a/f.md", "x").await;
    app.root().put_text("/b/g.md", "x").await;
    link(&app, "/a/to-b", "/b", true).await;
    link(&app, "/b/to-a", "/a", true).await;
    let found = glob(app.root(), "/a", "**/*.md", None).await;
    assert_eq!(strs(&found.paths), vec!["/a/f.md", "/a/to-b/g.md"]);
}

#[tokio::test]
async fn hides_unreadable_files_and_reports_truncation() {
    let app = TestApp::spawn().await;
    for i in 0..5 {
        app.root().put_text(&format!("/kb/f{i}.md"), "x").await;
    }
    app.root().put_text("/kb/secret/s.md", "x").await;
    restrict(&app, "/kb/secret", "bob").await;
    let found = glob(app.user("alice"), "/kb", "**/*.md", Some(3)).await;
    assert_eq!(strs(&found.paths), vec!["/kb/f0.md", "/kb/f1.md", "/kb/f2.md"]);
    assert!(!found.complete);
    assert_eq!(found.truncated_reason, Some(mindmount_proto::api::TruncatedReason::Limit));
}

#[tokio::test]
async fn an_unreadable_link_is_not_searchable_even_when_its_target_is_readable() {
    let app = TestApp::spawn().await;
    app.root().put_text("/shared/doc.md", "x").await;
    app.root().put_text("/private/own.md", "x").await;
    restrict(&app, "/private", "bob").await;
    link(&app, "/private/alias", "/shared", true).await;
    let body = GlobRequest { path: p("/private/alias"), pattern: "**/*.md".into(), limit: None };
    let through_hidden_link = app.user("alice").request(Method::POST, "/v1/glob").json(&body).send().await.unwrap();
    assert_eq!(through_hidden_link.status(), 404);
    assert_eq!(strs(&glob(app.user("alice"), "/shared", "**/*.md", None).await.paths), vec!["/shared/doc.md"]);
}

#[tokio::test]
async fn a_spent_time_budget_returns_partial_results() {
    let app = TestApp::spawn_with(|config| config.limits.search_time_budget_ms = 0).await;
    app.root().put_text("/kb/a.md", "x").await;
    let found = glob(app.root(), "/kb", "**/*.md", None).await;
    assert!(!found.complete);
    assert_eq!(found.truncated_reason, Some(mindmount_proto::api::TruncatedReason::Time));
}

#[tokio::test]
async fn a_statement_timeout_counts_as_an_exhausted_budget() {
    use mindmount_server::store::search::{limit_statement_time, within_budget};
    use std::time::{Duration, Instant};

    let app = TestApp::spawn().await;
    let mut tx = app.state.db.tenant_read_tx(app.tenant_uuid().await).await.unwrap();
    assert!(limit_statement_time(&mut tx, Instant::now() + Duration::from_millis(20)).await.unwrap());
    let slept = sqlx::query("SELECT pg_sleep(1)").execute(&mut *tx).await;
    assert!(within_budget(slept).unwrap().is_none());
    tx.rollback().await.unwrap();
}
```

In `link_cycles_terminate`, the scope query visits `/a`, then `/b` (as `/a/to-b`). The next step would revisit `/a`. Postgres still emits that row, but with `is_cycle = true`, and `WHERE NOT is_cycle` drops it. The walk ends with two scopes.

In `an_unreadable_link_is_not_searchable_even_when_its_target_is_readable`, the link sits in `/private`, so it inherits `/private`'s carrier, which Alice can't read. Without `check_traversed_links`, the "something under it is readable" fallback would accept `/private/alias` because `/shared/doc.md` is readable.

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test search`
Expected: compile errors (`GlobRequest` missing).

- [ ] **Step 4: Add the proto types and limits**

Append to `crates/mindmount-proto/src/api.rs`:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TruncatedReason {
    Time,
    Bytes,
    Scopes,
    Limit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobRequest {
    pub path: FsPath,
    pub pattern: String,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobResponse {
    pub paths: Vec<FsPath>,
    pub complete: bool,
    pub truncated_reason: Option<TruncatedReason>,
}
```

Add to `Limits` (and `Default`): `search_link_depth: i32 = 4`, `search_max_scopes: usize = 50`, `glob_max: usize = 1_000`, `glob_default: usize = 200`, `search_time_budget_ms: u64 = 10_000`.

- [ ] **Step 5: Implement the scopes and glob in `store/search.rs`**

```rust
use std::time::{Duration, Instant};

use mindmount_proto::api::{GlobRequest, GlobResponse, TruncatedReason};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::path::FsPath;
use globset::{GlobBuilder, GlobMatcher};
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{Need, check, check_traversed_links, paths_allow, readable_carrier_ids};
use super::listing::has_readable_descendant;
use super::resolver::{FollowFinal, Resolved, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::config::Limits;
use crate::error::{AppError, AppResult};

const GLOB_CHARS: &[char] = &['*', '?', '[', '{'];
const SCAN_PAGE: i64 = 1_000;
const STATEMENT_TIMEOUT_SQLSTATE: &str = "57014";

#[derive(Debug, Clone)]
pub struct Scope {
    pub physical: FsPath,
    pub virtual_path: FsPath,
    pub lo: String,
    pub hi: String,
}

pub struct SearchRoot {
    pub resolved: Resolved,
    pub readable: Option<Vec<Uuid>>,
}

/// Scopes reachable from the root through readable `traverse` links. `lo`/`hi` are carried
/// as columns so the link probe compares `l.path` to columns, not expressions (index rule
/// under RLS).
pub const SCOPES_SQL: &str = r#"
WITH RECURSIVE scopes (phys, virt, lo, hi, depth) AS (
    SELECT $2::text COLLATE "C", $3::text COLLATE "C", $4::text COLLATE "C", $5::text COLLATE "C", 0
  UNION ALL
    SELECT t.path COLLATE "C",
           ((CASE WHEN s.virt = '/' THEN '' ELSE s.virt END)
             || (CASE WHEN s.phys = '/' THEN l.path ELSE substr(l.path, length(s.phys) + 1) END)) COLLATE "C",
           (t.path || '/') COLLATE "C",
           (t.path || '0') COLLATE "C",
           s.depth + 1
    FROM scopes s
    CROSS JOIN LATERAL (
        SELECT l.path, l.target_id FROM nodes l
        WHERE l.tenant_id = $1 AND l.kind = 'link' AND l.traverse
          AND l.path > s.lo AND l.path < s.hi
          AND ($6::uuid[] IS NULL OR l.acl_node_id = ANY($6))
        OFFSET 0
    ) l
    JOIN nodes t ON t.tenant_id = $1 AND t.id = l.target_id AND t.kind = 'dir'
                AND ($6::uuid[] IS NULL OR t.acl_node_id = ANY($6))
    WHERE s.depth < $7
) CYCLE phys SET is_cycle USING visited
SELECT phys, virt, lo, hi FROM scopes WHERE NOT is_cycle LIMIT $8
"#;

/// Caps every following statement in this transaction at the time left in the search
/// budget, so a slow scan can't outlive it. `false` when the budget is already spent.
pub async fn limit_statement_time(conn: &mut PgConnection, deadline: Instant) -> AppResult<bool> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Ok(false);
    }
    let millis = left.as_millis().max(1).to_string();
    sqlx::query("SELECT set_config('statement_timeout', $1, true)").bind(millis).execute(&mut *conn).await?;
    Ok(true)
}

/// Tells a statement timeout (the budget ran out mid-query: `None`) apart from real errors.
/// After a timeout the transaction is aborted; the caller stops and rolls back.
pub fn within_budget<T>(result: Result<T, sqlx::Error>) -> AppResult<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.as_database_error().and_then(|e| e.code()).is_some_and(|code| code == STATEMENT_TIMEOUT_SQLSTATE) => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

pub async fn open_search_root(conn: &mut PgConnection, tenant: Uuid, caller: &Caller, path: &FsPath, max_hops: u8) -> AppResult<SearchRoot> {
    let resolved = resolve(conn, tenant, path, FollowFinal::Yes, max_hops).await?;
    if resolved.node.as_ref().is_some_and(|n| n.kind == "file") {
        return Err(AppError::not_a_directory(path));
    }
    check_traversed_links(conn, tenant, caller, &resolved).await?;
    let readable = readable_carrier_ids(conn, tenant, caller).await?;
    match check(conn, tenant, caller, &resolved, Need::Read).await {
        Ok(_) => {}
        Err(error) if error.code == ErrorCode::NotFound => {
            if !has_readable_descendant(conn, tenant, &resolved.physical, readable.as_deref()).await? {
                return Err(error);
            }
        }
        Err(error) => return Err(error),
    }
    Ok(SearchRoot { resolved, readable })
}

pub async fn load_scopes(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    root: &SearchRoot,
    limits: &Limits,
) -> Result<(Vec<Scope>, bool), sqlx::Error> {
    let (lo, hi) = root.resolved.physical.descendant_bounds();
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(SCOPES_SQL)
        .bind(tenant)
        .bind(root.resolved.physical.as_str())
        .bind(root.resolved.requested.as_str())
        .bind(lo)
        .bind(hi)
        .bind(root.readable.as_deref())
        .bind(limits.search_link_depth)
        .bind((limits.search_max_scopes + 1) as i64)
        .fetch_all(&mut *conn)
        .await?;
    let truncated = rows.len() > limits.search_max_scopes;
    let scopes = rows
        .into_iter()
        .take(limits.search_max_scopes)
        .filter_map(|(phys, virt, lo, hi)| {
            let physical = FsPath::parse(&phys).ok()?;
            let virtual_path = FsPath::parse(&virt).ok()?;
            paths_allow(caller, &[&physical, &virtual_path]).then_some(Scope { physical, virtual_path, lo, hi })
        })
        .collect();
    Ok((scopes, truncated))
}

/// `load_scopes` under the time budget. `None` when the budget ran out first.
pub async fn budgeted_scopes(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    root: &SearchRoot,
    limits: &Limits,
    deadline: Instant,
) -> AppResult<Option<(Vec<Scope>, bool)>> {
    if !limit_statement_time(conn, deadline).await? {
        return Ok(None);
    }
    within_budget(load_scopes(conn, tenant, caller, root, limits).await)
}

pub fn literal_prefix(pattern: &str) -> Vec<String> {
    let segments: Vec<&str> = pattern.split('/').collect();
    let literal: Vec<String> = segments
        .iter()
        .take(segments.len().saturating_sub(1))
        .take_while(|segment| !segment.contains(GLOB_CHARS))
        .map(|segment| (*segment).to_owned())
        .collect();
    literal
}

/// `**/<name>` with a literal name: answered from the basename index.
fn basename_only(pattern: &str) -> Option<&str> {
    let name = pattern.strip_prefix("**/")?;
    (!name.contains('/') && !name.contains(GLOB_CHARS)).then_some(name)
}

/// The path of `scope`'s virtual root relative to the search root ("" for the root scope).
fn relative_base(scope: &Scope, root: &FsPath) -> String {
    let virt = scope.virtual_path.as_str();
    let root_prefix = root.child_prefix();
    if scope.virtual_path == *root {
        String::new()
    } else {
        virt.strip_prefix(root_prefix.as_str()).unwrap_or(virt).to_owned()
    }
}

/// Narrows the physical scan range using the pattern's literal prefix. `None` means the
/// scope can't contain matches.
fn narrowed_bounds(scope: &Scope, base: &str, literal: &[String]) -> Option<(String, String)> {
    if literal.is_empty() {
        return Some((scope.lo.clone(), scope.hi.clone()));
    }
    let literal_path = literal.join("/");
    let inside = if base.is_empty() {
        Some(literal_path.clone())
    } else if let Some(rest) = literal_path.strip_prefix(&format!("{base}/")) {
        Some(rest.to_owned())
    } else if base == literal_path || base.starts_with(&format!("{literal_path}/")) {
        None
    } else {
        return None;
    };
    match inside {
        None => Some((scope.lo.clone(), scope.hi.clone())),
        Some(rest) => {
            let narrowed = scope.physical.join_relative(&rest)?;
            Some(narrowed.descendant_bounds())
        }
    }
}

fn to_relative(physical: &str, scope: &Scope, base: &str) -> String {
    let suffix = if scope.physical.is_root() { &physical[1..] } else { &physical[scope.physical.as_str().len() + 1..] };
    if base.is_empty() { suffix.to_owned() } else { format!("{base}/{suffix}") }
}

fn matcher(pattern: &str) -> AppResult<GlobMatcher> {
    Ok(GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map_err(|e| AppError::invalid_request(format!("invalid glob: {e}")))?
        .compile_matcher())
}

pub async fn glob(state: &AppState, tenant: Uuid, caller: &Caller, request: &GlobRequest) -> AppResult<GlobResponse> {
    caller.require_read()?;
    let limits = &state.config.limits;
    let limit = request.limit.unwrap_or(limits.glob_default).clamp(1, limits.glob_max);
    let matcher = matcher(&request.pattern)?;
    let literal = literal_prefix(&request.pattern);
    let deadline = Instant::now() + Duration::from_millis(limits.search_time_budget_ms);

    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let root = open_search_root(&mut tx, tenant, caller, &request.path, limits.max_link_hops).await?;
    let mut matches: Vec<FsPath> = Vec::new();
    let (scopes, mut reason) = match budgeted_scopes(&mut tx, tenant, caller, &root, limits, deadline).await? {
        Some((scopes, truncated)) => (scopes, truncated.then_some(TruncatedReason::Scopes)),
        None => (Vec::new(), Some(TruncatedReason::Time)),
    };

    'scopes: for scope in &scopes {
        let base = relative_base(scope, &root.resolved.requested);
        let Some((lo, hi)) = narrowed_bounds(scope, &base, &literal) else { continue };
        let mut scope_matches = 0;
        let mut after = lo;
        'pages: loop {
            if !limit_statement_time(&mut tx, deadline).await? {
                reason = Some(TruncatedReason::Time);
                break 'scopes;
            }
            let page: Result<Vec<String>, sqlx::Error> = match basename_only(&request.pattern) {
                Some(name) => sqlx::query_scalar(
                    "SELECT path FROM nodes WHERE tenant_id = $1 AND name = $2 AND path > $3 AND path < $4
                       AND kind = 'file' AND ($5::uuid[] IS NULL OR acl_node_id = ANY($5))
                     ORDER BY path LIMIT $6",
                )
                .bind(tenant)
                .bind(name),
                None => sqlx::query_scalar(
                    "SELECT path FROM nodes WHERE tenant_id = $1 AND $2::text IS NULL AND path > $3 AND path < $4
                       AND kind = 'file' AND ($5::uuid[] IS NULL OR acl_node_id = ANY($5))
                     ORDER BY path LIMIT $6",
                )
                .bind(tenant)
                .bind(Option::<String>::None),
            }
            .bind(&after)
            .bind(&hi)
            .bind(root.readable.as_deref())
            .bind(SCAN_PAGE)
            .fetch_all(&mut *tx)
            .await;
            let Some(page) = within_budget(page)? else {
                reason = Some(TruncatedReason::Time);
                break 'scopes;
            };
            let Some(last) = page.last() else { break };
            after = last.clone();
            let full_page = page.len() as i64 == SCAN_PAGE;
            for physical in page {
                let relative = to_relative(&physical, scope, &base);
                if matcher.is_match(&relative) {
                    matches.push(root.resolved.requested.join_relative(&relative).ok_or_else(|| AppError::internal("bad relative path"))?);
                    scope_matches += 1;
                    if scope_matches > limit {
                        break 'pages;
                    }
                }
            }
            if !full_page {
                break;
            }
        }
    }
    tx.rollback().await?;

    matches.sort();
    matches.dedup();
    if matches.len() > limit {
        matches.truncate(limit);
        reason = reason.or(Some(TruncatedReason::Limit));
    }
    Ok(GlobResponse { paths: matches, complete: reason.is_none(), truncated_reason: reason })
}
```

The non-basename branch binds a constant `NULL` as `$2`, so both queries share one parameter layout. `$2::text IS NULL` is constant-folded by the planner.

`statement_timeout` is set with `set_config(…, true)`, the parameterized form of `SET LOCAL`, so it ends with the transaction and never leaks to the pooled connection.

`FsPath` needs one more helper. Add to `crates/mindmount-proto/src/path.rs`:

```rust
    /// Appends a relative path ("a/b/c.md"); `None` if any segment is invalid.
    pub fn join_relative(&self, relative: &str) -> Option<FsPath> {
        if relative.is_empty() {
            return Some(self.clone());
        }
        FsPath::parse(&format!("{}{}", self.child_prefix(), relative)).ok()
    }
```

Add `pub mod search;` to `store/mod.rs`.

- [ ] **Step 6: Add the handler and route**

`src/api/search.rs`:

```rust
use mindmount_proto::api::{GlobRequest, GlobResponse};
use axum::Json;
use axum::extract::State;

use crate::app::AppState;
use crate::auth::Caller;
use crate::error::AppResult;
use crate::store::search::glob;

pub async fn glob_handler(State(state): State<AppState>, caller: Caller, Json(body): Json<GlobRequest>) -> AppResult<Json<GlobResponse>> {
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(glob(&state, tenant, &caller, &body).await?))
}
```

Route in `api/mod.rs` (add `pub mod search;`):

```rust
        .route("/v1/glob", axum::routing::post(search::glob_handler))
```

- [ ] **Step 7: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test search && cargo test -p mindmount-proto`
Expected: 7 search tests pass; proto tests still pass.

- [ ] **Step 8: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): link-aware search scopes and glob

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 2: `grep`

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (add `GrepOutput`, `GrepRequest`, `GrepLine`)
- Modify: `crates/mindmount-server/src/config.rs` (add grep limits)
- Modify: `crates/mindmount-server/src/store/search.rs` (add `required_literals`, `grep`)
- Modify: `src/api/search.rs`, `src/api/mod.rs`
- Modify: `crates/mindmount-server/tests/search.rs` (append tests)

**Interfaces:**
- Produces:
  - Proto:
    - `GrepOutput::{Files, Lines, Count}` (snake_case, default `Lines`)
    - `GrepRequest { path: FsPath, pattern: String, #[serde(default)] fixed: bool, #[serde(default)] case_insensitive: bool, include_glob: Option<String>, #[serde(default)] output: GrepOutput, #[serde(default)] context_lines: u32, limit: Option<usize> }`
    - `GrepLine` (internally tagged `"type"`, snake_case):
      - `Match { path, line_number: u64, line: String, context: bool }`
      - `File { path, count: Option<u64> }`
      - `Summary { complete: bool, truncated_reason: Option<TruncatedReason>, skipped_blob_files: u64, files_scanned: u64 }`
  - New `Limits` fields: `grep_max: usize` (1,000), `grep_default: usize` (200), `grep_max_scan_bytes: u64` (200,000,000), `grep_max_context: u32` (10), `regex_size_limit: usize` (10 MiB).
  - `store::search::required_literals(pattern: &str, case_insensitive: bool) -> Option<Vec<String>>`
  - `store::search::grep(state, tenant, caller, request: &GrepRequest) -> AppResult<Vec<GrepLine>>`: the last element is always `Summary`.
  - Route `POST /v1/grep` (`fs:read`) returns `application/x-ndjson`.
- Rules (spec "Search through links"):
  - Only inline files are read; blob files are counted in `skipped_blob_files`.
  - SQL keeps only candidate files containing one of the required literals. Rust's `regex` matches line by line.
  - The literal pre-filter is disabled when it would be unsafe:
    - the literal set is infinite or larger than 16;
    - a literal is shorter than 2 bytes;
    - the search is case-insensitive and a literal is non-ASCII (Postgres `lower()` under `COLLATE "C"` folds ASCII only).
  - Case-insensitive pre-filtering lowercases the content with `lower(translate(content, U&'\212A\017F', 'ks'))`. Rust's Unicode case folding maps the Kelvin sign (U+212A) to `k` and the long s (U+017F) to `s`, the only two non-ASCII characters that fold onto ASCII letters. Without the `translate`, `kiss` would match `\u{212A}iss` in Rust but be dropped by SQL.
  - Matching stops reading a file's lines once enough matches are found for the remaining limit, and context membership is a binary search, so the work per file is linear.
  - Without a pre-filter, the scan stops after `grep_max_scan_bytes` with `truncated_reason = bytes`.
  - `include_glob` matches the file name, or the path relative to the search root when the glob contains `/`.

- [ ] **Step 1: Add dependencies**

```bash
cd crates/mindmount-server && cargo add regex regex-syntax && cd ../..
```

- [ ] **Step 2: Write the failing tests**

Unit tests at the bottom of `src/store/search.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::{line_hits, required_literals};

    #[test]
    fn extracts_required_literals() {
        // Small classes are expanded: "error: 0" … "error: 9". All share the required prefix.
        let found = required_literals("error: [0-9]+", false).unwrap();
        assert!(!found.is_empty() && found.iter().all(|l| l.starts_with("error: ")), "{found:?}");
        let either = required_literals("foo.*bar", false).unwrap();
        assert!(either == vec!["foo".to_string()] || either == vec!["bar".to_string()]);
        assert_eq!(required_literals("(alpha|beta)x", false).unwrap().len(), 2);
    }

    #[test]
    fn refuses_unsafe_prefilters() {
        assert!(required_literals(r"\d{4}", false).is_none());
        assert!(required_literals("a|bc", false).is_none(), "1-byte literal");
        assert!(required_literals("Ünïcode", true).is_none(), "non-ASCII with case folding");
        assert_eq!(required_literals("Hello", true).unwrap(), vec!["hello".to_string()]);
    }
}
```

Append integration tests to `tests/search.rs`:

```rust
use mindmount_proto::api::{GrepLine, GrepOutput, GrepRequest, TruncatedReason};

fn grep_request(path: &str, pattern: &str) -> GrepRequest {
    GrepRequest {
        path: p(path),
        pattern: pattern.into(),
        fixed: false,
        case_insensitive: false,
        include_glob: None,
        output: GrepOutput::Lines,
        context_lines: 0,
        limit: None,
    }
}

async fn grep(actor: Actor<'_>, request: &GrepRequest) -> Vec<GrepLine> {
    let response = actor.request(Method::POST, "/v1/grep").json(request).send().await.unwrap();
    assert_eq!(response.status(), 200, "{:?}", response.text().await);
    response.text().await.unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn matches(lines: &[GrepLine]) -> Vec<(String, u64, String)> {
    lines
        .iter()
        .filter_map(|l| match l {
            GrepLine::Match { path, line_number, line, context: false } => Some((path.to_string(), *line_number, line.clone())),
            _ => None,
        })
        .collect()
}

fn summary(lines: &[GrepLine]) -> (bool, Option<TruncatedReason>, u64) {
    match lines.last().unwrap() {
        GrepLine::Summary { complete, truncated_reason, skipped_blob_files, .. } => (*complete, *truncated_reason, *skipped_blob_files),
        other => panic!("last line must be the summary, got {other:?}"),
    }
}

#[tokio::test]
async fn finds_lines_with_numbers_literal_and_regex() {
    let app = TestApp::spawn().await;
    app.root().put_text("/kb/a.md", "intro\nerror: 42 failed\nok").await;
    app.root().put_text("/kb/b.md", "year 2024\nnothing").await;
    let literal = grep(app.root(), &grep_request("/kb", "error: [0-9]+")).await;
    assert_eq!(matches(&literal), vec![("/kb/a.md".into(), 2, "error: 42 failed".into())]);
    let no_literal = grep(app.root(), &grep_request("/kb", r"\d{4}")).await;
    assert_eq!(matches(&no_literal), vec![("/kb/b.md".into(), 1, "year 2024".into())]);
}

#[tokio::test]
async fn honours_flags_outputs_and_context() {
    let app = TestApp::spawn().await;
    app.root().put_text("/kb/a.md", "one\nHELLO a.b\nthree\nhello axb").await;
    app.root().put_text("/kb/c.txt", "hello").await;

    let mut ci = grep_request("/kb", "hello");
    ci.case_insensitive = true;
    ci.include_glob = Some("*.md".into());
    assert_eq!(matches(&grep(app.root(), &ci).await).len(), 2);

    let mut fixed = grep_request("/kb", "a.b");
    fixed.fixed = true;
    assert_eq!(matches(&grep(app.root(), &fixed).await), vec![("/kb/a.md".into(), 2, "HELLO a.b".into())]);

    let mut files = grep_request("/kb", "hello");
    files.output = GrepOutput::Count;
    let counted = grep(app.root(), &files).await;
    assert!(counted.iter().any(|l| matches!(l, GrepLine::File { path, count: Some(1) } if path.as_str() == "/kb/a.md")));

    let mut context = grep_request("/kb", "three");
    context.context_lines = 1;
    let with_context = grep(app.root(), &context).await;
    assert_eq!(with_context.len(), 4, "before + match + after + summary");
}

#[tokio::test]
async fn grep_follows_traversable_links_and_skips_blobs_and_hidden_files() {
    let app = TestApp::spawn().await;
    app.root().put_text("/conv/c1/t.md", "pricing tiers").await;
    app.root().put_text("/conv/secret/s.md", "pricing secret").await;
    restrict(&app, "/conv/secret", "bob").await;
    link(&app, "/me/c1", "/conv/c1", true).await;
    app.root()
        .request(Method::PUT, &Actor::file_url("/me/blob.bin"))
        .body(vec![0xff_u8; 64])
        .send()
        .await
        .unwrap();
    let found = grep(app.user("alice"), &grep_request("/me", "pricing")).await;
    assert_eq!(matches(&found), vec![("/me/c1/t.md".into(), 1, "pricing tiers".into())]);
    assert_eq!(summary(&found), (true, None, 1));
    let everything = grep(app.user("alice"), &grep_request("/conv", "pricing")).await;
    assert_eq!(matches(&everything).len(), 1, "secret file is hidden");
}

#[tokio::test]
async fn grep_truncates_at_the_limit_and_rejects_bad_regex() {
    let app = TestApp::spawn().await;
    app.root().put_text("/kb/many.md", &"hit\n".repeat(10)).await;
    let mut limited = grep_request("/kb", "hit");
    limited.limit = Some(3);
    let found = grep(app.root(), &limited).await;
    assert_eq!(matches(&found).len(), 3);
    assert_eq!(summary(&found), (false, Some(TruncatedReason::Limit), 0));

    let bad = app.root().request(Method::POST, "/v1/grep").json(&grep_request("/kb", "(unclosed")).send().await.unwrap();
    assert_eq!(bad.status(), 400);
}

#[tokio::test]
async fn case_insensitive_prefilter_keeps_unicode_folds_onto_ascii() {
    let app = TestApp::spawn().await;
    app.root().put_text("/kb/kelvin.md", "\u{212A}iss me").await;
    let mut ci = grep_request("/kb", "kiss");
    ci.case_insensitive = true;
    assert_eq!(matches(&grep(app.root(), &ci).await), vec![("/kb/kelvin.md".into(), 1, "\u{212A}iss me".into())]);
}
```

A third unit test in the same `tests` module guards the per-file work bound (200,000 matching lines, 2 wanted):

```rust
    #[test]
    fn line_hits_stops_once_enough_matches_are_found() {
        let regex = regex::Regex::new("a").unwrap();
        let content = "a\n".repeat(200_000);
        assert_eq!(line_hits(&content, &regex, 0, 2).len(), 2);
    }
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --lib search && cargo test -p mindmount-server --test search`
Expected: compile errors (`GrepRequest`, `required_literals` missing).

- [ ] **Step 4: Add the proto types and limits**

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrepOutput {
    Files,
    #[default]
    Lines,
    Count,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrepRequest {
    pub path: FsPath,
    pub pattern: String,
    #[serde(default)]
    pub fixed: bool,
    #[serde(default)]
    pub case_insensitive: bool,
    pub include_glob: Option<String>,
    #[serde(default)]
    pub output: GrepOutput,
    #[serde(default)]
    pub context_lines: u32,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GrepLine {
    Match { path: FsPath, line_number: u64, line: String, context: bool },
    File { path: FsPath, count: Option<u64> },
    Summary { complete: bool, truncated_reason: Option<TruncatedReason>, skipped_blob_files: u64, files_scanned: u64 },
}
```

Add to `Limits` (and `Default`): `grep_max: usize = 1_000`, `grep_default: usize = 200`, `grep_max_scan_bytes: u64 = 200_000_000`, `grep_max_context: u32 = 10`, `regex_size_limit: usize = 10 * MIB`.

- [ ] **Step 5: Implement `required_literals` and `grep`**

Append to `src/store/search.rs` (above the tests module):

```rust
use std::collections::BTreeSet;

use mindmount_proto::api::{GrepLine, GrepOutput, GrepRequest};
use regex::{Regex, RegexBuilder};
use regex_syntax::ParserBuilder;
use regex_syntax::hir::literal::{ExtractKind, Extractor};

const MAX_PREFILTER_LITERALS: usize = 16;
const MIN_PREFILTER_LITERAL_BYTES: usize = 2;
const GREP_PAGE: i64 = 200;

/// Literals at least one of which every match contains, or `None` when no safe pre-filter
/// exists. Prefix and suffix sets are both tried, keeping the set whose shortest literal is
/// longest (it filters best).
pub fn required_literals(pattern: &str, case_insensitive: bool) -> Option<Vec<String>> {
    let hir = ParserBuilder::new().build().parse(pattern).ok()?;
    let candidates = [ExtractKind::Prefix, ExtractKind::Suffix].into_iter().filter_map(|kind| {
        let seq = Extractor::new().kind(kind).extract(&hir);
        let literals = seq.literals()?;
        if literals.is_empty() || literals.len() > MAX_PREFILTER_LITERALS {
            return None;
        }
        let mut strings = Vec::with_capacity(literals.len());
        for literal in literals {
            let text = String::from_utf8(literal.as_bytes().to_vec()).ok()?;
            if text.len() < MIN_PREFILTER_LITERAL_BYTES || (case_insensitive && !text.is_ascii()) {
                return None;
            }
            strings.push(if case_insensitive { text.to_ascii_lowercase() } else { text });
        }
        let unique: BTreeSet<String> = strings.into_iter().collect();
        Some(unique.into_iter().collect::<Vec<_>>())
    });
    candidates.max_by_key(|set: &Vec<String>| set.iter().map(String::len).min().unwrap_or(0))
}

fn build_regex(request: &GrepRequest, size_limit: usize) -> AppResult<Regex> {
    let source = if request.fixed { regex::escape(&request.pattern) } else { request.pattern.clone() };
    RegexBuilder::new(&source)
        .case_insensitive(request.case_insensitive)
        .size_limit(size_limit)
        .build()
        .map_err(|e| AppError::invalid_request(format!("invalid regex: {e}")))
}

struct IncludeFilter {
    matcher: GlobMatcher,
    on_path: bool,
}

impl IncludeFilter {
    fn new(glob: &str) -> AppResult<Self> {
        Ok(Self { matcher: matcher(glob)?, on_path: glob.contains('/') })
    }

    fn accepts(&self, relative: &str) -> bool {
        let target = if self.on_path { relative } else { relative.rsplit('/').next().unwrap_or(relative) };
        self.matcher.is_match(target)
    }
}

/// The first `max_matches` matching lines, with up to `context` lines around them; context
/// lines are flagged and never repeated. Stops scanning once `max_matches` are found.
fn line_hits(content: &str, regex: &Regex, context: usize, max_matches: usize) -> Vec<(u64, String, bool)> {
    let lines: Vec<&str> = content.lines().collect();
    let matched: Vec<usize> =
        lines.iter().enumerate().filter(|(_, l)| regex.is_match(l)).map(|(i, _)| i).take(max_matches).collect();
    let mut emitted = BTreeSet::new();
    let mut hits = Vec::new();
    for &index in &matched {
        let start = index.saturating_sub(context);
        let end = (index + context).min(lines.len().saturating_sub(1));
        for i in start..=end {
            if emitted.insert(i) {
                hits.push((i as u64 + 1, lines[i].to_owned(), matched.binary_search(&i).is_err()));
            }
        }
    }
    hits
}

struct GrepState {
    lines: Vec<GrepLine>,
    hits: usize,
    files_scanned: u64,
    skipped_blob_files: u64,
    bytes_scanned: u64,
    reason: Option<TruncatedReason>,
}

pub async fn grep(state: &AppState, tenant: Uuid, caller: &Caller, request: &GrepRequest) -> AppResult<Vec<GrepLine>> {
    caller.require_read()?;
    let limits = &state.config.limits;
    let limit = request.limit.unwrap_or(limits.grep_default).clamp(1, limits.grep_max);
    let context = request.context_lines.min(limits.grep_max_context) as usize;
    let regex = build_regex(request, limits.regex_size_limit)?;
    let include = request.include_glob.as_deref().map(IncludeFilter::new).transpose()?;
    let literal_source = if request.fixed { regex::escape(&request.pattern) } else { request.pattern.clone() };
    let literals = required_literals(&literal_source, request.case_insensitive);
    let deadline = Instant::now() + Duration::from_millis(limits.search_time_budget_ms);

    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let root = open_search_root(&mut tx, tenant, caller, &request.path, limits.max_link_hops).await?;
    let (scopes, reason) = match budgeted_scopes(&mut tx, tenant, caller, &root, limits, deadline).await? {
        Some((scopes, truncated)) => (scopes, truncated.then_some(TruncatedReason::Scopes)),
        None => (Vec::new(), Some(TruncatedReason::Time)),
    };
    let mut run = GrepState { lines: Vec::new(), hits: 0, files_scanned: 0, skipped_blob_files: 0, bytes_scanned: 0, reason };

    'scopes: for scope in &scopes {
        let base = relative_base(scope, &root.resolved.requested);
        if !limit_statement_time(&mut tx, deadline).await? {
            run.reason = Some(TruncatedReason::Time);
            break 'scopes;
        }
        let blob_count = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM nodes WHERE tenant_id = $1 AND path > $2 AND path < $3
               AND kind = 'file' AND blob_sha256 IS NOT NULL AND ($4::uuid[] IS NULL OR acl_node_id = ANY($4))",
        )
        .bind(tenant)
        .bind(&scope.lo)
        .bind(&scope.hi)
        .bind(root.readable.as_deref())
        .fetch_one(&mut *tx)
        .await;
        let Some(blob_count) = within_budget(blob_count)? else {
            run.reason = Some(TruncatedReason::Time);
            break 'scopes;
        };
        run.skipped_blob_files += blob_count as u64;

        let mut after = scope.lo.clone();
        loop {
            if !limit_statement_time(&mut tx, deadline).await? {
                run.reason = Some(TruncatedReason::Time);
                break 'scopes;
            }
            // `translate` maps the Kelvin sign and the long s, which Rust's Unicode case
            // folding turns into `k` and `s`; `lower()` under COLLATE "C" folds ASCII only.
            let page: Result<Vec<(String, String)>, sqlx::Error> = sqlx::query_as(
                "SELECT path, content FROM nodes
                 WHERE tenant_id = $1 AND path > $2 AND path < $3 AND kind = 'file' AND content IS NOT NULL
                   AND ($4::uuid[] IS NULL OR acl_node_id = ANY($4))
                   AND ($5::text[] IS NULL OR EXISTS (
                        SELECT 1 FROM unnest($5::text[]) AS lit
                        WHERE strpos(CASE WHEN $6 THEN lower(translate(content, U&'\\212A\\017F', 'ks')) ELSE content END, lit) > 0))
                 ORDER BY path LIMIT $7",
            )
            .bind(tenant)
            .bind(&after)
            .bind(&scope.hi)
            .bind(root.readable.as_deref())
            .bind(literals.as_deref())
            .bind(request.case_insensitive)
            .bind(GREP_PAGE)
            .fetch_all(&mut *tx)
            .await;
            let Some(page) = within_budget(page)? else {
                run.reason = Some(TruncatedReason::Time);
                break 'scopes;
            };
            let Some((last, _)) = page.last() else { break };
            after = last.clone();
            let full_page = page.len() as i64 == GREP_PAGE;
            for (physical, content) in page {
                let relative = to_relative(&physical, scope, &base);
                if include.as_ref().is_some_and(|f| !f.accepts(&relative)) {
                    continue;
                }
                run.files_scanned += 1;
                run.bytes_scanned += content.len() as u64;
                if literals.is_none() && run.bytes_scanned > limits.grep_max_scan_bytes {
                    run.reason = Some(TruncatedReason::Bytes);
                    break 'scopes;
                }
                let shown = root.resolved.requested.join_relative(&relative).ok_or_else(|| AppError::internal("bad relative path"))?;
                if emit_file(&mut run, &shown, &content, &regex, request.output, context, limit) {
                    run.reason = Some(TruncatedReason::Limit);
                    break 'scopes;
                }
            }
            if !full_page {
                break;
            }
        }
    }
    tx.rollback().await?;
    run.lines.push(GrepLine::Summary {
        complete: run.reason.is_none(),
        truncated_reason: run.reason,
        skipped_blob_files: run.skipped_blob_files,
        files_scanned: run.files_scanned,
    });
    Ok(run.lines)
}

/// Appends this file's output. Returns true once `limit` hits have been emitted (hits are
/// matched lines in `Lines` mode, files otherwise).
fn emit_file(run: &mut GrepState, path: &FsPath, content: &str, regex: &Regex, output: GrepOutput, context: usize, limit: usize) -> bool {
    match output {
        GrepOutput::Lines => {
            // One match past the remaining limit, so reaching it reports `truncated_reason = limit`.
            let wanted = limit - run.hits + 1;
            for (line_number, line, is_context) in line_hits(content, regex, context, wanted) {
                if !is_context {
                    if run.hits == limit {
                        return true;
                    }
                    run.hits += 1;
                }
                run.lines.push(GrepLine::Match { path: path.clone(), line_number, line, context: is_context });
            }
            false
        }
        GrepOutput::Files | GrepOutput::Count => {
            let count = content.lines().filter(|l| regex.is_match(l)).count() as u64;
            if count == 0 {
                return false;
            }
            if run.hits == limit {
                return true;
            }
            run.hits += 1;
            let count = (output == GrepOutput::Count).then_some(count);
            run.lines.push(GrepLine::File { path: path.clone(), count });
            false
        }
    }
}
```

The limit check runs before a hit is added. So `limit = 3` emits 3 matches, and the 4th sets `truncated_reason = limit`. That is what the truncation test expects. `run.hits` never exceeds `limit` (the search stops when it would), so `limit - run.hits + 1` can't underflow.

- [ ] **Step 6: Add the handler and route**

Append to `src/api/search.rs`:

```rust
use mindmount_proto::api::GrepRequest;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};

use crate::error::AppError;
use crate::store::search::grep;

pub fn ndjson<T: serde::Serialize>(lines: &[T]) -> AppResult<Response> {
    let mut body = Vec::new();
    for line in lines {
        serde_json::to_writer(&mut body, line).map_err(|e| AppError::internal(e.to_string()))?;
        body.push(b'\n');
    }
    let mut response = body.into_response();
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/x-ndjson"));
    Ok(response)
}

pub async fn grep_handler(State(state): State<AppState>, caller: Caller, Json(body): Json<GrepRequest>) -> AppResult<Response> {
    let tenant = state.tenant_id(&caller).await?;
    ndjson(&grep(&state, tenant, &caller, &body).await?)
}
```

Route:

```rust
        .route("/v1/grep", axum::routing::post(search::grep_handler))
```

Switch Plan 2's `read_batch_handler` to the shared `search::ndjson` helper as well, so there's one NDJSON writer.

- [ ] **Step 7: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --lib search && cargo test -p mindmount-server --test search --test batch`
Expected: the 3 unit tests, 12 search tests, and the batch tests pass.

- [ ] **Step 8: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): grep with literal pre-filter in SQL and exact Rust regex matching

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 3: `tree`

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (add `TreeEntry`, `TreeResponse`)
- Modify: `crates/mindmount-server/src/config.rs` (add tree limits)
- Create: `crates/mindmount-server/src/store/tree.rs`; modify `src/store/mod.rs`
- Modify: `src/api/search.rs`, `src/api/mod.rs`
- Modify: `crates/mindmount-server/tests/common/mod.rs` (shared search helpers, JWT helpers)
- Create: `crates/mindmount-server/tests/tree.rs`

**Interfaces:**
- Produces:
  - Proto:
    - `TreeEntry { path: FsPath, kind: NodeKind, implicit: bool, depth: u32, link_target: Option<FsPath>, size_bytes: Option<i64> }`
    - `TreeResponse { entries: Vec<TreeEntry>, more: Vec<FsPath>, complete: bool, truncated_reason: Option<TruncatedReason> }`. `more` lists the folders whose listing hit `per_dir`.
  - New `Limits` fields: `tree_default_depth: u32` (3), `tree_max_depth: u32` (10), `tree_per_dir: usize` (20), `tree_max_entries: usize` (500).
  - `store::tree::tree(state, tenant, caller, path, depth, per_dir, limit) -> AppResult<TreeResponse>`
  - Route `GET /v1/tree?path=&depth=&per_dir=&limit=` (`fs:read`).
- Rules:
  - Breadth-first, using Plan 1's `list_children` for each folder.
  - A link is listed only when its target is readable **and** inside the token's `paths`; otherwise it is skipped, so its target path is never revealed.
  - It descends into a link only when `traverse = true`, the target is a readable folder inside `paths`, and the target hasn't been visited yet (cycle guard).
  - Non-traversable links appear as leaves with `link_target`.
  - `depth = 1` means direct children only.
  - Children come from `list_children`, so they are in name order, and a folder is never lost to a sibling whose name extends it (`notes`, `notes-old.md`, `notes.md`).
  - The search time budget applies: before each folder's queries, `statement_timeout` is set to the time left. Running out ends the walk with `truncated_reason = time`.
- Test helpers (`tests/common/mod.rs`), used again in Task 5:
  - `ADMIN_SCOPES: &str` (`"fs:read fs:write fs:admin"`)
  - `TestApp::spawn_jwt() -> (TestApp, JwtMinter)`: an app in JWT mode trusting a fresh dev key pair
  - `JwtMinter::token(&self, scope: &str, paths: Option<&[&str]>) -> String`
  - `TestApp::bearer(&self, token: &str, method: Method, url_path: &str) -> reqwest::RequestBuilder`

- [ ] **Step 1: Move the shared search helpers into `common`, and add JWT helpers**

Move `p`, `link` and `restrict` from `tests/search.rs` into `tests/common/mod.rs` as `pub` functions, along with the `CreateLinkRequest`, `SetAclRequest`, `AclEntry` and `PrincipalType` imports they need. In `tests/search.rs`, replace their definitions with `use common::{link, p, restrict};`.

Open mode can't express a `paths` restriction, so tests that need one run the app in JWT mode. Add to `tests/common/mod.rs`:

```rust
use mindmount_server::auth::dev::{DevKeyPair, TokenRequest, generate_keypair, mint_token};
use mindmount_server::config::{AuthMode, IssuerConfig};

pub const ADMIN_SCOPES: &str = "fs:read fs:write fs:admin";
const JWT_ISSUER: &str = "test";
const JWT_AUDIENCE: &str = "mindmount";
const JWT_TTL_SECS: i64 = 300;

pub struct JwtMinter {
    keys: DevKeyPair,
    tenant: String,
}

impl JwtMinter {
    /// A token for subject "agent" in this app's tenant. `paths: None` means unrestricted.
    pub fn token(&self, scope: &str, paths: Option<&[&str]>) -> String {
        mint_token(&self.keys.private_pem, &TokenRequest {
            issuer: JWT_ISSUER.into(),
            audience: JWT_AUDIENCE.into(),
            tenant: self.tenant.clone(),
            subject: "agent".into(),
            groups: vec![],
            scope: scope.into(),
            paths: paths.map(|allowed| allowed.iter().map(|p| (*p).to_owned()).collect()),
            expires_at: chrono::Utc::now().timestamp() + JWT_TTL_SECS,
        })
        .unwrap()
    }
}

impl TestApp {
    pub async fn spawn_jwt() -> (TestApp, JwtMinter) {
        let keys = generate_keypair();
        let key_file = std::env::temp_dir().join(format!("mindmount-{}.pub", Uuid::new_v4()));
        std::fs::write(&key_file, &keys.public_pem).unwrap();
        let app = TestApp::spawn_with(|config| {
            config.auth.mode = AuthMode::Jwt;
            config.auth.issuers = vec![IssuerConfig {
                issuer: JWT_ISSUER.into(),
                audience: JWT_AUDIENCE.into(),
                jwks_url: None,
                public_key_file: Some(key_file.clone()),
                hs256_secret_env: None,
            }];
        })
        .await;
        (app, JwtMinter { keys, tenant: format!("jwt-{}", Uuid::new_v4()) })
    }

    pub fn bearer(&self, token: &str, method: Method, url_path: &str) -> reqwest::RequestBuilder {
        self.client.request(method, self.url(url_path)).bearer_auth(token)
    }
}
```

Run `cargo test -p mindmount-server --test search`; it must still pass.

- [ ] **Step 2: Write the failing tests**

`tests/tree.rs`:

```rust
mod common;

use mindmount_proto::api::{CreateLinkRequest, TreeResponse, TruncatedReason};
use mindmount_proto::types::NodeKind;
use common::{ADMIN_SCOPES, Actor, TestApp, link, p, restrict};
use reqwest::Method;

async fn tree(actor: Actor<'_>, path: &str, depth: u32, per_dir: usize, limit: usize) -> TreeResponse {
    let query = [("path", path.to_owned()), ("depth", depth.to_string()), ("per_dir", per_dir.to_string()), ("limit", limit.to_string())];
    let response = actor.request(Method::GET, "/v1/tree").query(&query).send().await.unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

fn paths(tree: &TreeResponse) -> Vec<&str> {
    tree.entries.iter().map(|e| e.path.as_str()).collect()
}

#[tokio::test]
async fn walks_breadth_first_with_depth_and_caps() {
    let app = TestApp::spawn().await;
    for f in ["/t/a.md", "/t/d/b.md", "/t/d/e/c.md", "/t/z.md"] {
        app.root().put_text(f, "x").await;
    }
    assert_eq!(paths(&tree(app.root(), "/t", 1, 20, 500).await), vec!["/t/a.md", "/t/d", "/t/z.md"]);
    assert_eq!(
        paths(&tree(app.root(), "/t", 2, 20, 500).await),
        vec!["/t/a.md", "/t/d", "/t/z.md", "/t/d/b.md", "/t/d/e"]
    );
    let capped = tree(app.root(), "/t", 3, 2, 500).await;
    assert_eq!(capped.more.iter().map(|p| p.as_str()).collect::<Vec<_>>(), vec!["/t"]);
    let limited = tree(app.root(), "/t", 3, 20, 2).await;
    assert_eq!(limited.entries.len(), 2);
    assert_eq!(limited.truncated_reason, Some(TruncatedReason::Limit));
}

#[tokio::test]
async fn descends_only_into_traversable_readable_links() {
    let app = TestApp::spawn().await;
    app.root().put_text("/conv/c1/t.md", "x").await;
    app.root().put_text("/crm/acme/info.md", "x").await;
    app.root().put_text("/conv/c2/t.md", "x").await;
    restrict(&app, "/conv/c2", "bob").await;
    link(&app, "/me/c1", "/conv/c1", true).await;
    link(&app, "/me/acme", "/crm/acme", false).await;
    link(&app, "/me/c2", "/conv/c2", true).await;
    let walked = tree(app.user("alice"), "/me", 3, 20, 500).await;
    assert_eq!(paths(&walked), vec!["/me/acme", "/me/c1", "/me/c1/t.md"]);
    assert_eq!(walked.entries[0].kind, NodeKind::Link);
    assert_eq!(walked.entries[0].link_target.as_ref().unwrap().as_str(), "/crm/acme");
}

#[tokio::test]
async fn a_folder_sorts_before_siblings_whose_names_extend_it() {
    let app = TestApp::spawn().await;
    for f in ["/n/notes/a.md", "/n/notes-old.md", "/n/notes.md"] {
        app.root().put_text(f, "x").await;
    }
    assert_eq!(paths(&tree(app.root(), "/n", 1, 1, 500).await), vec!["/n/notes"]);
    assert_eq!(paths(&tree(app.root(), "/n", 1, 3, 500).await), vec!["/n/notes", "/n/notes-old.md", "/n/notes.md"]);
}

#[tokio::test]
async fn links_to_targets_outside_the_token_paths_are_not_listed() {
    let (app, jwt) = TestApp::spawn_jwt().await;
    let admin = jwt.token(ADMIN_SCOPES, None);
    for f in ["/private/plan.md", "/work/notes.md"] {
        app.bearer(&admin, Method::PUT, &Actor::file_url(f)).body("x").send().await.unwrap();
    }
    let body = CreateLinkRequest { path: p("/work/private"), target: p("/private"), traverse: false };
    assert_eq!(app.bearer(&admin, Method::POST, "/v1/links").json(&body).send().await.unwrap().status(), 201);

    let fenced = jwt.token(ADMIN_SCOPES, Some(&["/work"]));
    let walked: TreeResponse =
        app.bearer(&fenced, Method::GET, "/v1/tree").query(&[("path", "/work")]).send().await.unwrap().json().await.unwrap();
    assert_eq!(paths(&walked), vec!["/work/notes.md"], "the link would reveal /private");
}
```

`a_folder_sorts_before_siblings_whose_names_extend_it` is the tree side of Plan 1's listing fix: in path order `/n/notes-old.md` and `/n/notes.md` come before `/n/notes/a.md`, so a walk that stopped after one probe would miss the folder.

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test tree`
Expected: compile errors (`TreeResponse` missing).

- [ ] **Step 4: Add the proto types and limits**

```rust
use crate::types::NodeKind;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeEntry {
    pub path: FsPath,
    pub kind: NodeKind,
    pub implicit: bool,
    pub depth: u32,
    pub link_target: Option<FsPath>,
    pub size_bytes: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeResponse {
    pub entries: Vec<TreeEntry>,
    pub more: Vec<FsPath>,
    pub complete: bool,
    pub truncated_reason: Option<TruncatedReason>,
}
```

Add to `Limits` (and `Default`): `tree_default_depth: u32 = 3`, `tree_max_depth: u32 = 10`, `tree_per_dir: usize = 20`, `tree_max_entries: usize = 500`.

- [ ] **Step 5: Implement `store/tree.rs`**

```rust
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use mindmount_proto::api::{TreeEntry, TreeResponse, TruncatedReason};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use uuid::Uuid;

use super::access::paths_allow;
use super::listing::list_children;
use super::node::{NODE_COLUMNS, NODE_FROM, NodeRow};
use super::search::{limit_statement_time, open_search_root, within_budget};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

struct Folder {
    physical: FsPath,
    shown: FsPath,
    level: u32,
}

#[derive(sqlx::FromRow)]
struct LinkTarget {
    id: Uuid,
    path: String,
    kind: String,
    acl_node_id: Uuid,
}

pub async fn tree(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    path: &FsPath,
    depth: u32,
    per_dir: usize,
    limit: usize,
) -> AppResult<TreeResponse> {
    caller.require_read()?;
    let deadline = Instant::now() + Duration::from_millis(state.config.limits.search_time_budget_ms);
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let root = open_search_root(&mut tx, tenant, caller, path, state.config.limits.max_link_hops).await?;
    let readable = root.readable.clone();
    let is_readable = |carrier: &Uuid| readable.as_ref().is_none_or(|ids| ids.contains(carrier));

    let mut entries = Vec::new();
    let mut more = Vec::new();
    let mut reason = None;
    let mut visited: HashSet<String> = HashSet::from([root.resolved.physical.as_str().to_owned()]);
    let mut queue = VecDeque::from([Folder { physical: root.resolved.physical.clone(), shown: path.clone(), level: 1 }]);

    'walk: while let Some(folder) = queue.pop_front() {
        if !limit_statement_time(&mut tx, deadline).await? {
            reason = Some(TruncatedReason::Time);
            break 'walk;
        }
        // `list_children` returns an `AppError`, which drops the SQLSTATE. A failure once the
        // budget has run out is the statement timeout firing at the deadline.
        let mut children = match list_children(&mut tx, tenant, &folder.physical, readable.as_deref(), None, per_dir).await {
            Ok(children) => children,
            Err(_) if Instant::now() >= deadline => {
                reason = Some(TruncatedReason::Time);
                break 'walk;
            }
            Err(error) => return Err(error),
        };
        if children.len() > per_dir {
            more.push(folder.shown.clone());
            children.truncate(per_dir);
        }
        let explicit: Vec<String> = children
            .iter()
            .filter(|c| c.explicit_kind.is_some())
            .map(|c| format!("{}{}", folder.physical.child_prefix(), c.name))
            .collect();
        let rows = sqlx::query_as::<_, NodeRow>(&format!(
            "SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND n.path = ANY($2)"
        ))
        .bind(tenant)
        .bind(&explicit)
        .fetch_all(&mut *tx)
        .await;
        let Some(rows) = within_budget(rows)? else {
            reason = Some(TruncatedReason::Time);
            break 'walk;
        };
        let rows: HashMap<String, NodeRow> = rows.into_iter().map(|r| (r.fs_path().name().to_owned(), r)).collect();
        let target_ids: Vec<Uuid> = rows.values().filter_map(|r| r.target_id).collect();
        let targets = sqlx::query_as::<_, LinkTarget>(
            "SELECT id, path, kind, acl_node_id FROM nodes WHERE tenant_id = $1 AND id = ANY($2)",
        )
        .bind(tenant)
        .bind(&target_ids)
        .fetch_all(&mut *tx)
        .await;
        let Some(targets) = within_budget(targets)? else {
            reason = Some(TruncatedReason::Time);
            break 'walk;
        };
        let targets: HashMap<Uuid, LinkTarget> = targets.into_iter().map(|t| (t.id, t)).collect();

        for child in &children {
            if entries.len() == limit {
                reason = Some(TruncatedReason::Limit);
                break 'walk;
            }
            let shown = folder.shown.join(&child.name).map_err(AppError::invalid_path)?;
            let physical = folder.physical.join(&child.name).map_err(AppError::invalid_path)?;
            let descend = folder.level < depth;
            let entry = |kind, implicit, link_target, size_bytes| TreeEntry {
                path: shown.clone(),
                kind,
                implicit,
                depth: folder.level,
                link_target,
                size_bytes,
            };
            match rows.get(&child.name) {
                None => {
                    entries.push(entry(NodeKind::Dir, true, None, None));
                    if descend {
                        queue.push_back(Folder { physical, shown: shown.clone(), level: folder.level + 1 });
                    }
                }
                Some(row) if row.kind == "dir" => {
                    entries.push(entry(NodeKind::Dir, false, None, None));
                    if descend {
                        queue.push_back(Folder { physical, shown: shown.clone(), level: folder.level + 1 });
                    }
                }
                Some(row) if row.kind == "file" => entries.push(entry(NodeKind::File, false, None, row.size_bytes)),
                Some(row) => {
                    let Some(target) = row.target_id.and_then(|id| targets.get(&id)) else { continue };
                    if !is_readable(&target.acl_node_id) {
                        continue;
                    }
                    let target_path = FsPath::parse(&target.path).map_err(AppError::invalid_path)?;
                    if !paths_allow(caller, &[&target_path]) {
                        continue;
                    }
                    entries.push(entry(NodeKind::Link, false, Some(target_path.clone()), None));
                    let traversable = row.traverse == Some(true) && target.kind == "dir";
                    if traversable && descend && visited.insert(target.path.clone()) {
                        queue.push_back(Folder { physical: target_path, shown: shown.clone(), level: folder.level + 1 });
                    }
                }
            }
        }
    }
    tx.rollback().await?;
    Ok(TreeResponse { entries, more, complete: reason.is_none(), truncated_reason: reason })
}
```

Add `pub mod tree;` to `store/mod.rs`.

- [ ] **Step 6: Add the handler and route**

Append to `src/api/search.rs`:

```rust
use mindmount_proto::api::TreeResponse;
use mindmount_proto::path::FsPath;
use axum::extract::Query;
use serde::Deserialize;

use crate::store::tree::tree;

#[derive(Deserialize)]
pub struct TreeQuery {
    pub path: String,
    pub depth: Option<u32>,
    pub per_dir: Option<usize>,
    pub limit: Option<usize>,
}

pub async fn tree_handler(State(state): State<AppState>, caller: Caller, Query(query): Query<TreeQuery>) -> AppResult<Json<TreeResponse>> {
    let limits = &state.config.limits;
    let path = FsPath::parse(&query.path).map_err(AppError::invalid_path)?;
    let depth = query.depth.unwrap_or(limits.tree_default_depth).clamp(1, limits.tree_max_depth);
    let per_dir = query.per_dir.unwrap_or(limits.tree_per_dir).clamp(1, limits.list_max);
    let limit = query.limit.unwrap_or(limits.tree_max_entries).clamp(1, limits.tree_max_entries);
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(tree(&state, tenant, &caller, &path, depth, per_dir, limit).await?))
}
```

Route:

```rust
        .route("/v1/tree", get(search::tree_handler))
```

- [ ] **Step 7: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test tree --test search`
Expected: 4 tree tests and 12 search tests pass.

- [ ] **Step 8: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): breadth-first tree with per-folder caps and traversable links

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4: The change log (`GET /v1/changes`) with history access rules

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (add `ChangeEntry`, `ChangesResponse`)
- Create: `crates/mindmount-server/src/store/history.rs`; modify `src/store/mod.rs`
- Create: `crates/mindmount-server/src/api/history.rs`; modify `src/api/mod.rs`
- Create: `crates/mindmount-server/tests/history.rs`

**Interfaces:**
- Produces:
  - Proto:
    - `ChangeEntry` fields: `id: i64`, `operation_id: Uuid`, `node_id: Uuid`, `op: String`, `path: Option<FsPath>`, `old_path: Option<FsPath>`, `redacted: bool`, `content_sha256: Option<String>`, `size_bytes: Option<i64>`, `actor: String`, `context: Option<Value>`, `created_at: DateTime<Utc>`, `has_snapshot: bool`
    - `ChangesResponse { changes: Vec<ChangeEntry>, next_cursor: Option<i64> }`
  - `store::history::CHANGES_SQL` (`pub const`, used again in Task 9)
  - `store::history::ChangesFilter { path: FsPath, recursive: bool, since: Option<DateTime<Utc>>, until: Option<DateTime<Utc>>, actor: Option<String>, op: Option<String>, cursor: Option<i64>, limit: usize }`
  - `store::history::list_changes(state, tenant, caller, filter: &ChangesFilter) -> AppResult<ChangesResponse>`
  - Route `GET /v1/changes?path=&recursive=&since=&until=&actor=&op=&cursor=&limit=` (`fs:read`). `limit` defaults to 100, max 1,000.
- **History access rule** (the spec's "History access", tightened):
  - A row is visible when the caller can read its recorded `acl_node_id` **and**, if the node still exists, the node's current carrier.
  - The second condition makes restricting a folder later, by giving it a new carrier, also hide history written before the restriction. The recorded carrier alone would leave that history readable.
  - Move rows are judged per side:
    - the **new** side is visible when its recorded carrier is readable and, if the node still exists, its current carrier is too;
    - the **old** side is visible when `old_acl_node_id` is readable;
    - the row is visible when either side is. The hidden side is redacted (`path` or `old_path` is `null`, `redacted: true`). A move into a restricted folder therefore shows that the file left, not where it went.
  - A side whose path is outside the token's `paths` is redacted the same way.
  - `acl` and `policy` rows are visible to `fs:admin` only.
  - A row whose recorded carrier no longer exists has no readable entries, so it is admin only.
- Paths in the log are physical paths: history is stored where the data lived.

- [ ] **Step 1: Write the failing tests**

`tests/history.rs`:

```rust
mod common;

use mindmount_proto::api::{AclEntry, ChangesResponse, EditRequest, MoveRequest, PrincipalType, SetAclRequest};
use common::{Actor, TestApp, p};
use reqwest::Method;

async fn changes(actor: Actor<'_>, path: &str, recursive: bool) -> ChangesResponse {
    let query = [("path", path.to_owned()), ("recursive", recursive.to_string())];
    let response = actor.request(Method::GET, "/v1/changes").query(&query).send().await.unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

fn ops(log: &ChangesResponse) -> Vec<&str> {
    log.changes.iter().map(|c| c.op.as_str()).collect()
}

async fn set_acl(app: &TestApp, path: &str, users: &[&str]) {
    let entries = users
        .iter()
        .map(|u| AclEntry { principal_type: PrincipalType::User, principal_id: (*u).into(), can_read: true, can_write: true })
        .collect();
    let body = SetAclRequest { path: p(path), entries };
    app.root().request(Method::PUT, "/v1/acl").json(&body).send().await.unwrap();
}

#[tokio::test]
async fn file_and_folder_logs_newest_first_including_moves() {
    let app = TestApp::spawn().await;
    app.root().put_text("/f/a.md", "one").await;
    app.root().put_text("/f/a.md", "two").await;
    let edit = EditRequest { path: p("/f/a.md"), old: "two".into(), new: "three".into(), replace_all: false, if_version: None };
    app.root().request(Method::POST, "/v1/edit").json(&edit).send().await.unwrap();
    assert_eq!(ops(&changes(app.root(), "/f/a.md", false).await), vec!["edit", "write", "create"]);

    let mv = MoveRequest { from: p("/f/a.md"), to: p("/g/a.md"), overwrite: false };
    app.root().request(Method::POST, "/v1/move").json(&mv).send().await.unwrap();
    let folder = changes(app.root(), "/f", true).await;
    assert_eq!(folder.changes[0].op, "move");
    assert_eq!(folder.changes[0].old_path.as_ref().unwrap().as_str(), "/f/a.md");
    assert_eq!(folder.changes[0].path.as_ref().unwrap().as_str(), "/g/a.md");
}

#[tokio::test]
async fn revoking_access_hides_history_even_through_a_new_carrier() {
    let app = TestApp::spawn().await;
    app.root().put_text("/team/x.md", "x").await;
    assert_eq!(changes(app.user("alice"), "/team", true).await.changes.len(), 1);
    set_acl(&app, "/team", &["bob"]).await;
    assert!(changes(app.user("alice"), "/team", true).await.changes.is_empty());
    assert_eq!(changes(app.user("bob"), "/team", true).await.changes.len(), 1, "acl row hidden from non-admins");
}

#[tokio::test]
async fn moves_out_of_a_restricted_folder_are_redacted() {
    let app = TestApp::spawn().await;
    app.root().put_text("/team/x.md", "x").await;
    set_acl(&app, "/team", &["bob"]).await;
    let mv = MoveRequest { from: p("/team/x.md"), to: p("/pub/x.md"), overwrite: false };
    app.root().request(Method::POST, "/v1/move").json(&mv).send().await.unwrap();
    let log = changes(app.user("alice"), "/pub", true).await;
    let moved = log.changes.iter().find(|c| c.op == "move").unwrap();
    assert!(moved.redacted);
    assert!(moved.old_path.is_none());
    assert_eq!(moved.path.as_ref().unwrap().as_str(), "/pub/x.md");
}

#[tokio::test]
async fn moves_into_a_restricted_folder_show_the_departure_only() {
    let app = TestApp::spawn().await;
    app.root().put_text("/pub/y.md", "y").await;
    set_acl(&app, "/team", &["bob"]).await;
    let mv = MoveRequest { from: p("/pub/y.md"), to: p("/team/y.md"), overwrite: false };
    app.root().request(Method::POST, "/v1/move").json(&mv).send().await.unwrap();
    let log = changes(app.user("alice"), "/pub", true).await;
    let moved = log.changes.iter().find(|c| c.op == "move").expect("the departure stays visible");
    assert!(moved.redacted);
    assert!(moved.path.is_none());
    assert_eq!(moved.old_path.as_ref().unwrap().as_str(), "/pub/y.md");
    assert!(!ops(&log).contains(&"create"), "the file's earlier rows follow its current carrier");
}

#[tokio::test]
async fn acl_rows_are_admin_only_and_pages_chain() {
    let app = TestApp::spawn().await;
    for i in 0..5 {
        app.root().put_text(&format!("/d/f{i}.md"), "x").await;
    }
    set_acl(&app, "/d", &["alice"]).await;
    assert!(!ops(&changes(app.user("alice"), "/d", true).await).contains(&"acl"));
    assert!(ops(&changes(app.root(), "/d", true).await).contains(&"acl"));

    let first: ChangesResponse = app.root().request(Method::GET, "/v1/changes")
        .query(&[("path", "/d"), ("recursive", "true"), ("limit", "2")]).send().await.unwrap().json().await.unwrap();
    let cursor = first.next_cursor.unwrap();
    let second: ChangesResponse = app.root().request(Method::GET, "/v1/changes")
        .query(&[("path", "/d".to_owned()), ("recursive", "true".to_owned()), ("limit", "2".to_owned()), ("cursor", cursor.to_string())])
        .send().await.unwrap().json().await.unwrap();
    assert!(second.changes.iter().all(|c| c.id < cursor));
}
```

This requires `common::p` from Task 3, Step 1.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test history`
Expected: compile errors (`ChangesResponse` missing).

- [ ] **Step 3: Add the proto types**

```rust
use chrono::{DateTime, Utc};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangeEntry {
    pub id: i64,
    pub operation_id: Uuid,
    pub node_id: Uuid,
    pub op: String,
    pub path: Option<FsPath>,
    pub old_path: Option<FsPath>,
    pub redacted: bool,
    pub content_sha256: Option<String>,
    pub size_bytes: Option<i64>,
    pub actor: String,
    pub context: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
    pub has_snapshot: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangesResponse {
    pub changes: Vec<ChangeEntry>,
    pub next_cursor: Option<i64>,
}
```

- [ ] **Step 4: Implement `store/history.rs` (changes)**

```rust
use mindmount_proto::api::{ChangeEntry, ChangesResponse};
use mindmount_proto::path::FsPath;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::access::{paths_allow, readable_carrier_ids};
use super::resolver::{FollowFinal, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

/// `$11` is the caller's readable carriers (`NULL` = admin). The new side of a row is
/// visible when its recorded carrier is readable AND the node's current carrier is readable
/// when the node still exists. The old side of a move is visible when its recorded carrier
/// is readable. A row is returned when either side is visible; Rust redacts the other side.
pub const CHANGES_SQL: &str = r#"
SELECT c.id, c.operation_id, c.node_id, c.op, c.path, c.old_path, c.acl_node_id, c.old_acl_node_id,
       n.acl_node_id AS current_acl,
       c.content_sha256, c.size_bytes, c.actor, c.context, c.created_at,
       EXISTS (SELECT 1 FROM snapshots s WHERE s.tenant_id = c.tenant_id AND s.change_id = c.id) AS has_snapshot
FROM changes c
LEFT JOIN nodes n ON n.tenant_id = c.tenant_id AND n.id = c.node_id
WHERE c.tenant_id = $1
  AND (c.path = $2 OR ($3 AND c.path > $4 AND c.path < $5)
       OR c.old_path = $2 OR ($3 AND c.old_path > $4 AND c.old_path < $5))
  AND ($6::timestamptz IS NULL OR c.created_at >= $6)
  AND ($7::timestamptz IS NULL OR c.created_at < $7)
  AND ($8::text IS NULL OR c.actor = $8)
  AND ($9::text IS NULL OR c.op = $9)
  AND ($10::bigint IS NULL OR c.id < $10)
  AND ($11::uuid[] IS NULL OR (
        c.op NOT IN ('acl', 'policy')
        AND ((c.acl_node_id = ANY($11) AND (n.id IS NULL OR n.acl_node_id = ANY($11)))
             OR (c.op = 'move' AND c.old_acl_node_id = ANY($11)))))
ORDER BY c.id DESC
LIMIT $12
"#;

pub struct ChangesFilter {
    pub path: FsPath,
    pub recursive: bool,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub actor: Option<String>,
    pub op: Option<String>,
    pub cursor: Option<i64>,
    pub limit: usize,
}

#[derive(sqlx::FromRow)]
struct ChangeRow {
    id: i64,
    operation_id: Uuid,
    node_id: Uuid,
    op: String,
    path: String,
    old_path: Option<String>,
    acl_node_id: Uuid,
    old_acl_node_id: Option<Uuid>,
    current_acl: Option<Uuid>,
    content_sha256: Option<Vec<u8>>,
    size_bytes: Option<i64>,
    actor: String,
    context: Option<serde_json::Value>,
    created_at: DateTime<Utc>,
    has_snapshot: bool,
}

pub async fn list_changes(state: &AppState, tenant: Uuid, caller: &Caller, filter: &ChangesFilter) -> AppResult<ChangesResponse> {
    caller.require_read()?;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(&mut tx, tenant, &filter.path, FollowFinal::Yes, state.config.limits.max_link_hops).await?;
    if !paths_allow(caller, &[&resolved.requested, &resolved.physical]) {
        return Err(AppError::forbidden("path is outside the token's allowed paths"));
    }
    let readable = readable_carrier_ids(&mut tx, tenant, caller).await?;
    let (lo, hi) = resolved.physical.descendant_bounds();
    let rows: Vec<ChangeRow> = sqlx::query_as(CHANGES_SQL)
        .bind(tenant)
        .bind(resolved.physical.as_str())
        .bind(filter.recursive)
        .bind(lo)
        .bind(hi)
        .bind(filter.since)
        .bind(filter.until)
        .bind(&filter.actor)
        .bind(&filter.op)
        .bind(filter.cursor)
        .bind(readable.as_deref())
        .bind((filter.limit + 1) as i64)
        .fetch_all(&mut *tx)
        .await?;
    tx.rollback().await?;

    let has_more = rows.len() > filter.limit;
    let can_read = |carrier: Uuid| readable.as_ref().is_none_or(|ids| ids.contains(&carrier));
    let mut changes = Vec::new();
    for row in rows.into_iter().take(filter.limit) {
        let path = FsPath::parse(&row.path).ok();
        let old_path = row.old_path.as_deref().and_then(|p| FsPath::parse(p).ok());
        let show_path = can_read(row.acl_node_id)
            && row.current_acl.is_none_or(can_read)
            && path.as_ref().is_some_and(|p| paths_allow(caller, &[p]));
        let show_old = row.old_acl_node_id.is_none_or(can_read) && old_path.as_ref().is_none_or(|p| paths_allow(caller, &[p]));
        if !show_path && !(row.op == "move" && show_old && old_path.is_some()) {
            continue;
        }
        changes.push(ChangeEntry {
            id: row.id,
            operation_id: row.operation_id,
            node_id: row.node_id,
            redacted: !show_path || (old_path.is_some() && !show_old),
            path: path.filter(|_| show_path),
            old_path: old_path.filter(|_| show_old),
            op: row.op,
            content_sha256: row.content_sha256.as_deref().map(hex::encode),
            size_bytes: row.size_bytes,
            actor: row.actor,
            context: row.context,
            created_at: row.created_at,
            has_snapshot: row.has_snapshot,
        });
    }
    let next_cursor = if has_more { changes.last().map(|c| c.id) } else { None };
    Ok(ChangesResponse { changes, next_cursor })
}
```

Add `pub mod history;` to `store/mod.rs`.

- [ ] **Step 5: Add the handler and route**

`src/api/history.rs`:

```rust
use mindmount_proto::api::ChangesResponse;
use mindmount_proto::path::FsPath;
use axum::Json;
use axum::extract::{Query, State};
use chrono::{DateTime, Utc};
use serde::Deserialize;

use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::store::history::{ChangesFilter, list_changes};

const DEFAULT_CHANGES_LIMIT: usize = 100;
const MAX_CHANGES_LIMIT: usize = 1_000;

#[derive(Deserialize)]
pub struct ChangesQuery {
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub actor: Option<String>,
    pub op: Option<String>,
    pub cursor: Option<i64>,
    pub limit: Option<usize>,
}

pub async fn changes_handler(State(state): State<AppState>, caller: Caller, Query(query): Query<ChangesQuery>) -> AppResult<Json<ChangesResponse>> {
    let filter = ChangesFilter {
        path: FsPath::parse(&query.path).map_err(AppError::invalid_path)?,
        recursive: query.recursive,
        since: query.since,
        until: query.until,
        actor: query.actor,
        op: query.op,
        cursor: query.cursor,
        limit: query.limit.unwrap_or(DEFAULT_CHANGES_LIMIT).clamp(1, MAX_CHANGES_LIMIT),
    };
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(list_changes(&state, tenant, &caller, &filter).await?))
}
```

In `api/mod.rs`, add `pub mod history;` and:

```rust
        .route("/v1/changes", get(history::changes_handler))
```

- [ ] **Step 6: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test history`
Expected: 5 tests pass.

- [ ] **Step 7: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): change log with history access rules and move redaction

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 5: Versions, snapshot reads (`?at_change=`), and restore

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (add `VersionEntry`, `VersionsResponse`, `RestoreRequest`)
- Modify: `crates/mindmount-server/src/store/files.rs`: add `Precondition::IfVersion(i64)` and handle it in `check_precondition`.
- Modify: `crates/mindmount-server/src/store/history.rs` (add `SnapshotRow`, `load_snapshot`, `list_versions`, `restore`)
- Modify: `src/api/files.rs` (add `at_change` to `ReadQuery`; `FileRead` carries `etag` and `size`)
- Modify: `src/api/history.rs`, `src/api/mod.rs`
- Modify: `crates/mindmount-server/tests/history.rs` (append tests)

**Interfaces:**
- Produces:
  - Proto:
    - `VersionEntry { change_id: i64, op: String, created_at: DateTime<Utc>, actor: String, size_bytes: i64, content_sha256: String }`
    - `VersionsResponse { node_id: Uuid, versions: Vec<VersionEntry> }` (newest first)
    - `RestoreRequest { change_id: i64, path: Option<FsPath>, if_version: Option<i64> }`
  - `Precondition::IfVersion(i64)`: the target must exist at exactly that version.
  - `store::history::SnapshotRow` fields: `change_id`, `node_id`, `acl_node_id`, `recorded_path: String`, `content: Option<String>`, `blob_sha256: Option<Vec<u8>>`, `content_sha256: Vec<u8>`, `size_bytes: i64`, `current_acl: Option<Uuid>`
  - `store::history::load_snapshot(conn, tenant, caller, change_id) -> AppResult<SnapshotRow>`: `not_found` when missing, not visible under the history access rule, or recorded at a path outside the token's `paths` (for every caller, `fs:admin` included).
  - `store::history::touch_snapshot_blob(conn, tenant, sha256: &[u8]) -> AppResult<BlobKey>`: bumps the blob's `last_used_at` and returns its key.
  - `store::history::list_versions(state, tenant, caller, path: Option<&FsPath>, node_id: Option<Uuid>) -> AppResult<VersionsResponse>`
  - `store::history::restore(state, tenant, caller, request, body: &RestoreRequest) -> AppResult<EntryMeta>`
  - Routes (`fs:read` unless noted):
    - `GET /v1/versions?path=|node_id=`
    - `GET /v1/files/{*path}?at_change={id}`. The snapshot ETag is `"{node_id}:c{change_id}"`.
    - `POST /v1/restore` (`fs:write`), returning `EntryMeta`.
- Rules (spec "History access"):
  - Snapshots are bound to the node: `at_change` must be a snapshot of the node now at `path`.
  - A deleted file's versions are reached by `node_id`.
  - Restore needs a readable snapshot and write access at the destination. It runs through `commit_write`, with `op_override = Restore`.
  - A blob snapshot is restored by reusing its blob (`claim_blob` returns the existing key), so nothing is re-uploaded.
  - Restore reads the snapshot and writes the destination in two transactions. In between, retention could prune the snapshot and the sweep could collect its blob. The first transaction therefore bumps the blob's `last_used_at`; the sweep's one-hour grace then keeps the blob until `commit_write` references it again.
  - The token's `paths` restriction applies to the snapshot's recorded path (versions, snapshot reads, restore), as well as to the destination.
  - Snapshot reads honour `If-None-Match` with the snapshot's own ETag.

- [ ] **Step 1: Append the failing tests to `tests/history.rs`**

```rust
use mindmount_proto::api::{PutAnchorRequest, RestoreRequest, VersionsResponse};
use mindmount_proto::types::EntryMeta;
use common::ADMIN_SCOPES;

async fn kept_anchor(app: &TestApp) {
    let anchor = PutAnchorRequest { path: p("/kept"), snapshots: Some(true) };
    app.root().request(Method::PUT, "/v1/anchors").json(&anchor).send().await.unwrap();
}

async fn versions(actor: Actor<'_>, query: &[(&str, String)]) -> reqwest::Response {
    actor.request(Method::GET, "/v1/versions").query(query).send().await.unwrap()
}

async fn restore(actor: Actor<'_>, body: &RestoreRequest) -> reqwest::Response {
    actor.request(Method::POST, "/v1/restore").json(body).send().await.unwrap()
}

#[tokio::test]
async fn lists_versions_and_reads_a_snapshot() {
    let app = TestApp::spawn().await;
    kept_anchor(&app).await;
    app.root().put_text("/kept/a.md", "v1").await;
    app.root().put_text("/kept/a.md", "v2").await;
    let listed: VersionsResponse = versions(app.root(), &[("path", "/kept/a.md".into())]).await.json().await.unwrap();
    assert_eq!(listed.versions.len(), 2);
    let first = listed.versions.last().unwrap().change_id;
    let old = app.root()
        .request(Method::GET, &format!("{}?at_change={first}", Actor::file_url("/kept/a.md")))
        .send()
        .await
        .unwrap();
    assert_eq!(old.text().await.unwrap(), "v1");
}

#[tokio::test]
async fn snapshots_of_a_previous_file_at_the_same_path_are_not_served() {
    let app = TestApp::spawn().await;
    kept_anchor(&app).await;
    app.root().put_text("/kept/a.md", "old file").await;
    let old: VersionsResponse = versions(app.root(), &[("path", "/kept/a.md".into())]).await.json().await.unwrap();
    let old_change = old.versions[0].change_id;
    app.root().delete_file("/kept/a.md").await;
    app.root().put_text("/kept/a.md", "new file").await;
    let response = app.root()
        .request(Method::GET, &format!("{}?at_change={old_change}", Actor::file_url("/kept/a.md")))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
}

#[tokio::test]
async fn deleted_files_are_found_by_node_id_and_restored() {
    let app = TestApp::spawn().await;
    kept_anchor(&app).await;
    let created: EntryMeta = app.root().put_text("/kept/gone.md", "precious").await.json().await.unwrap();
    app.root().delete_file("/kept/gone.md").await;
    let listed: VersionsResponse = versions(app.root(), &[("node_id", created.node_id.unwrap().to_string())])
        .await.json().await.unwrap();
    let change_id = listed.versions[0].change_id;

    let no_path = restore(app.root(), &RestoreRequest { change_id, path: None, if_version: None }).await;
    assert_eq!(no_path.status(), 400);
    let restored = restore(app.root(), &RestoreRequest { change_id, path: Some(p("/kept/back.md")), if_version: None }).await;
    assert_eq!(restored.status(), 200);
    assert_eq!(app.root().get_file("/kept/back.md").await.text().await.unwrap(), "precious");
    assert!(ops(&changes(app.root(), "/kept/back.md", false).await).contains(&"restore"));
}

#[tokio::test]
async fn restore_checks_versions_write_access_and_snapshot_visibility() {
    let app = TestApp::spawn().await;
    kept_anchor(&app).await;
    app.root().put_text("/kept/a.md", "v1").await;
    app.root().put_text("/kept/a.md", "v2").await;
    let listed: VersionsResponse = versions(app.root(), &[("path", "/kept/a.md".into())]).await.json().await.unwrap();
    let first = listed.versions.last().unwrap().change_id;

    let stale = restore(app.root(), &RestoreRequest { change_id: first, path: None, if_version: Some(1) }).await;
    assert_eq!(stale.status(), 412);
    let reader = restore(app.user("alice").scope("fs:read"), &RestoreRequest { change_id: first, path: None, if_version: None }).await;
    assert_eq!(reader.status(), 403);

    set_acl(&app, "/kept", &["bob"]).await;
    let hidden = restore(app.user("alice"), &RestoreRequest { change_id: first, path: Some(p("/mine.md")), if_version: None }).await;
    assert_eq!(hidden.status(), 404);
    let ok = restore(app.root(), &RestoreRequest { change_id: first, path: None, if_version: Some(2) }).await;
    assert_eq!(ok.status(), 200);
    assert_eq!(app.root().get_file("/kept/a.md").await.text().await.unwrap(), "v1");
}

#[tokio::test]
async fn snapshot_reads_honour_if_none_match() {
    let app = TestApp::spawn().await;
    kept_anchor(&app).await;
    app.root().put_text("/kept/a.md", "v1").await;
    app.root().put_text("/kept/a.md", "v2").await;
    let listed: VersionsResponse = versions(app.root(), &[("path", "/kept/a.md".into())]).await.json().await.unwrap();
    let first = listed.versions.last().unwrap().change_id;
    let url = format!("{}?at_change={first}", Actor::file_url("/kept/a.md"));
    let fresh = app.root().request(Method::GET, &url).send().await.unwrap();
    let etag = fresh.headers()["etag"].to_str().unwrap().to_owned();
    let cached = app.root().request(Method::GET, &url).header("if-none-match", &etag).send().await.unwrap();
    assert_eq!(cached.status(), 304);
}

#[tokio::test]
async fn snapshots_outside_the_token_paths_are_unreachable_even_for_admin() {
    let (app, jwt) = TestApp::spawn_jwt().await;
    let full = jwt.token(ADMIN_SCOPES, None);
    let fenced = jwt.token(ADMIN_SCOPES, Some(&["/kept/allowed"]));
    let anchor = PutAnchorRequest { path: p("/kept"), snapshots: Some(true) };
    app.bearer(&full, Method::PUT, "/v1/anchors").json(&anchor).send().await.unwrap();
    let put = |token: &str, path: &str, body: &'static str| app.bearer(token, Method::PUT, &Actor::file_url(path)).body(body).send();
    let live: EntryMeta = put(&full, "/kept/outside/live.md", "live secret").await.unwrap().json().await.unwrap();
    let gone: EntryMeta = put(&full, "/kept/outside/gone.md", "gone secret").await.unwrap().json().await.unwrap();
    put(&fenced, "/kept/allowed/own.md", "mine").await.unwrap();
    let versions_of = |token: &str, node: &EntryMeta| {
        app.bearer(token, Method::GET, "/v1/versions").query(&[("node_id", node.node_id.unwrap().to_string())]).send()
    };
    let live_change = versions_of(&full, &live).await.unwrap().json::<VersionsResponse>().await.unwrap().versions[0].change_id;
    let gone_change = versions_of(&full, &gone).await.unwrap().json::<VersionsResponse>().await.unwrap().versions[0].change_id;
    app.bearer(&full, Method::DELETE, &Actor::file_url("/kept/outside/gone.md")).send().await.unwrap();

    for (node, change_id) in [(&live, live_change), (&gone, gone_change)] {
        assert_eq!(versions_of(&fenced, node).await.unwrap().status(), 404);
        let body = RestoreRequest { change_id, path: Some(p("/kept/allowed/copy.md")), if_version: None };
        assert_eq!(app.bearer(&fenced, Method::POST, "/v1/restore").json(&body).send().await.unwrap().status(), 404);
    }
    let snapshot_url = format!("{}?at_change={live_change}", Actor::file_url("/kept/outside/live.md"));
    assert_eq!(app.bearer(&fenced, Method::GET, &snapshot_url).send().await.unwrap().status(), 403);

    let own = app.bearer(&fenced, Method::GET, "/v1/versions").query(&[("path", "/kept/allowed/own.md")]).send().await.unwrap();
    let own_change = own.json::<VersionsResponse>().await.unwrap().versions[0].change_id;
    let body = RestoreRequest { change_id: own_change, path: Some(p("/kept/allowed/copy.md")), if_version: None };
    assert_eq!(app.bearer(&fenced, Method::POST, "/v1/restore").json(&body).send().await.unwrap().status(), 200);
}
```

The fenced token is `fs:admin`, which bypasses the ACL but not `paths`. Change ids are sequential, so without the recorded-path check it could restore any snapshot in the tenant into its own folder. The snapshot read at the outside path is `403` because the requested path itself is outside `paths`; the other probes are `404` so they don't confirm that a change id exists.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test history`
Expected: compile errors (`RestoreRequest` missing).

- [ ] **Step 3: Add the proto types**

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionEntry {
    pub change_id: i64,
    pub op: String,
    pub created_at: DateTime<Utc>,
    pub actor: String,
    pub size_bytes: i64,
    pub content_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionsResponse {
    pub node_id: Uuid,
    pub versions: Vec<VersionEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreRequest {
    pub change_id: i64,
    pub path: Option<FsPath>,
    pub if_version: Option<i64>,
}
```

- [ ] **Step 4: Add `Precondition::IfVersion`**

In `store/files.rs`, add the variant `IfVersion(i64)` and two arms to `check_precondition`, before the catch-all:

```rust
        (Precondition::IfVersion(_), None) => Err(AppError::version_conflict("file does not exist")),
        (Precondition::IfVersion(expected), Some((_, current))) if expected != current => {
            Err(AppError::version_conflict("file changed since it was read"))
        }
```

- [ ] **Step 5: Implement snapshots, versions and restore in `store/history.rs`**

```rust
use mindmount_proto::api::{RestoreRequest, VersionEntry, VersionsResponse};
use mindmount_proto::types::EntryMeta;
use sqlx::PgConnection;

use super::access::{Need, carrier_perm, check};
use super::audit::{ChangeOp, RequestContext};
use super::files::{Precondition, WriteRequest, commit_write};
use crate::blobs::BlobKey;
use crate::ingest::{Ingested, Stored};

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SnapshotRow {
    pub change_id: i64,
    pub node_id: Uuid,
    pub acl_node_id: Uuid,
    pub recorded_path: String,
    pub content: Option<String>,
    pub blob_sha256: Option<Vec<u8>>,
    pub content_sha256: Vec<u8>,
    pub size_bytes: i64,
    pub current_acl: Option<Uuid>,
}

const SNAPSHOT_SQL: &str = "SELECT s.change_id, s.node_id, s.acl_node_id, c.path AS recorded_path, s.content, s.blob_sha256,
        s.content_sha256, s.size_bytes, n.acl_node_id AS current_acl
 FROM snapshots s
 JOIN changes c ON c.tenant_id = s.tenant_id AND c.id = s.change_id
 LEFT JOIN nodes n ON n.tenant_id = s.tenant_id AND n.id = s.node_id
 WHERE s.tenant_id = $1 AND s.change_id = $2";

/// Whether the token's `paths` restriction covers where the snapshot was taken. Applies to
/// `fs:admin` too: admin bypasses the ACL, never `paths`.
fn recorded_path_allowed(caller: &Caller, recorded_path: &str) -> bool {
    FsPath::parse(recorded_path).is_ok_and(|path| paths_allow(caller, &[&path]))
}

pub async fn load_snapshot(conn: &mut PgConnection, tenant: Uuid, caller: &Caller, change_id: i64) -> AppResult<SnapshotRow> {
    let snapshot: SnapshotRow = sqlx::query_as(SNAPSHOT_SQL)
        .bind(tenant)
        .bind(change_id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| AppError::not_found(format!("change {change_id}")))?;
    if !recorded_path_allowed(caller, &snapshot.recorded_path) {
        return Err(AppError::not_found(format!("change {change_id}")));
    }
    let recorded = carrier_perm(conn, tenant, caller, snapshot.acl_node_id).await?.read;
    let current = match snapshot.current_acl {
        Some(carrier) => carrier_perm(conn, tenant, caller, carrier).await?.read,
        None => true,
    };
    if !(recorded && current) {
        return Err(AppError::not_found(format!("change {change_id}")));
    }
    Ok(snapshot)
}

#[derive(sqlx::FromRow)]
struct VersionRow {
    change_id: i64,
    op: String,
    recorded_path: String,
    created_at: DateTime<Utc>,
    actor: String,
    size_bytes: i64,
    content_sha256: Vec<u8>,
}

pub async fn list_versions(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    path: Option<&FsPath>,
    node_id: Option<Uuid>,
) -> AppResult<VersionsResponse> {
    caller.require_read()?;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let node_id = match (path, node_id) {
        (Some(path), None) => {
            let resolved = resolve(&mut tx, tenant, path, FollowFinal::Yes, state.config.limits.max_link_hops).await?;
            check(&mut tx, tenant, caller, &resolved, Need::Read).await?;
            resolved.node.filter(|n| n.kind == "file").map(|n| n.id).ok_or_else(|| AppError::not_found(path))?
        }
        (None, Some(id)) => id,
        _ => return Err(AppError::invalid_request("set exactly one of path or node_id")),
    };
    let readable = readable_carrier_ids(&mut tx, tenant, caller).await?;
    let rows: Vec<VersionRow> = sqlx::query_as(
        "SELECT s.change_id, c.op, c.path AS recorded_path, s.created_at, c.actor, s.size_bytes, s.content_sha256
         FROM snapshots s
         JOIN changes c ON c.tenant_id = s.tenant_id AND c.id = s.change_id
         LEFT JOIN nodes n ON n.tenant_id = s.tenant_id AND n.id = s.node_id
         WHERE s.tenant_id = $1 AND s.node_id = $2
           AND ($3::uuid[] IS NULL OR (s.acl_node_id = ANY($3) AND (n.id IS NULL OR n.acl_node_id = ANY($3))))
         ORDER BY s.change_id DESC",
    )
    .bind(tenant)
    .bind(node_id)
    .bind(readable.as_deref())
    .fetch_all(&mut *tx)
    .await?;
    tx.rollback().await?;
    let rows: Vec<VersionRow> = rows.into_iter().filter(|r| recorded_path_allowed(caller, &r.recorded_path)).collect();
    if rows.is_empty() && path.is_none() {
        return Err(AppError::not_found(format!("node {node_id}")));
    }
    Ok(VersionsResponse {
        node_id,
        versions: rows
            .into_iter()
            .map(|r| VersionEntry {
                change_id: r.change_id,
                op: r.op,
                created_at: r.created_at,
                actor: r.actor,
                size_bytes: r.size_bytes,
                content_sha256: hex::encode(r.content_sha256),
            })
            .collect(),
    })
}

pub async fn restore(state: &AppState, tenant: Uuid, caller: &Caller, request: &RequestContext, body: &RestoreRequest) -> AppResult<EntryMeta> {
    caller.require_write()?;
    let mut tx = state.db.tenant_tx(tenant).await?;
    let snapshot = load_snapshot(&mut tx, tenant, caller, body.change_id).await?;
    let destination = match &body.path {
        Some(path) => path.clone(),
        None => {
            let current: Option<String> = sqlx::query_scalar("SELECT path FROM nodes WHERE tenant_id = $1 AND id = $2")
                .bind(tenant)
                .bind(snapshot.node_id)
                .fetch_optional(&mut *tx)
                .await?;
            let current = current.ok_or_else(|| AppError::invalid_request("the file was deleted; set path"))?;
            FsPath::parse(&current).map_err(AppError::invalid_path)?
        }
    };
    let stored = match (&snapshot.content, &snapshot.blob_sha256) {
        (Some(text), _) => Stored::Inline(text.clone()),
        (None, Some(sha)) => Stored::Blob(touch_snapshot_blob(&mut tx, tenant, sha).await?),
        (None, None) => return Err(AppError::internal("snapshot has no content")),
    };
    tx.commit().await?;

    let sha256: [u8; 32] = snapshot.content_sha256.as_slice().try_into().map_err(|_| AppError::internal("bad snapshot hash"))?;
    let ingested = Ingested { stored, sha256, size: snapshot.size_bytes as u64 };
    let write = WriteRequest {
        path: &destination,
        content: &ingested,
        media_type: None,
        metadata: None,
        external_key: None,
        precondition: body.if_version.map_or(Precondition::None, Precondition::IfVersion),
        op_override: Some(ChangeOp::Restore),
    };
    let outcome = commit_write(state, tenant, caller, request, &write).await?;
    Ok(outcome.node.to_entry(&destination, true))
}

/// Restore reads the snapshot and writes the destination in separate transactions. Between
/// them, retention may prune the snapshot and leave its blob unreferenced. Bumping
/// `last_used_at` here puts the blob inside the unreferenced sweep's grace period, so it
/// survives until `commit_write` references it again.
pub async fn touch_snapshot_blob(conn: &mut PgConnection, tenant: Uuid, sha256: &[u8]) -> AppResult<BlobKey> {
    let key: String = sqlx::query_scalar(
        "UPDATE blobs SET last_used_at = now() WHERE tenant_id = $1 AND sha256 = $2 RETURNING object_key",
    )
    .bind(tenant)
    .bind(sha256)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| AppError::internal("snapshot blob row is missing"))?;
    Ok(BlobKey::from_stored(key))
}
```

`commit_write`'s `claim_blob` returns the same key, so `orphaned_upload` is `None`.

- [ ] **Step 6: Serve `?at_change=` in `api/files.rs`**

1. Add `pub at_change: Option<i64>` to `ReadQuery`.

2. Plan 1 already gives `FileRead` a `size: u64` and has `file_headers(response, &FileRead, range)`. Add one field, `etag: String`, and make `file_headers` set the `ETag` header from `read.etag` instead of the node's version. For a normal read, set `etag: etag(node.id, node.version)`.

3. Extract the live read's `If-None-Match` block in `load_file` into a helper, and call it there with the live ETag:

```rust
/// `304 Not Modified` when the client already holds `tag`.
fn not_modified(headers: &HeaderMap, tag: &str) -> Option<Response> {
    if headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) != Some(tag) {
        return None;
    }
    let mut response = StatusCode::NOT_MODIFIED.into_response();
    response.headers_mut().insert(header::ETAG, HeaderValue::from_str(tag).expect("etag is ASCII"));
    Some(response)
}
```

The live branch becomes `if let Some(response) = not_modified(headers, &tag) { return Ok(Err(response)); }`.

4. In `load_file`, right after `node.kind != "file"` is checked and before the live ETag is handled, branch on snapshots. The snapshot's ETag is computed first, so a conditional request never loads content:

```rust
    if let Some(change_id) = query.at_change {
        let snapshot = crate::store::history::load_snapshot(&mut tx, tenant, caller, change_id).await?;
        if snapshot.node_id != node.id {
            return Err(AppError::not_found(path));
        }
        let etag = format!("\"{}:c{change_id}\"", node.id);
        if let Some(response) = not_modified(headers, &etag) {
            tx.rollback().await?;
            return Ok(Err(response));
        }
        let recorded_size = snapshot.size_bytes as u64;
        let (payload, size) = match (want_body, snapshot.content, snapshot.blob_sha256) {
            (false, _, _) => (Payload::Headers, recorded_size),
            (true, Some(text), _) => {
                let size = text.len() as u64;
                (Payload::Inline(text), size)
            }
            (true, None, Some(sha)) => {
                let key = blob_object_key(&mut tx, tenant, &sha).await?;
                if query.redirect.as_deref() == Some(PRESIGNED_REDIRECT) {
                    let ttl = std::time::Duration::from_secs(state.config.limits.presign_ttl_secs);
                    (Payload::Redirect(state.blobs.presign_get(&key, ttl).await?), recorded_size)
                } else {
                    (Payload::Blob(key), recorded_size)
                }
            }
            (true, None, None) => return Err(AppError::internal("snapshot has no content")),
        };
        tx.rollback().await?;
        let range = byte_range(headers, size);
        return Ok(Ok(FileRead { node, payload, size, range, etag }));
    }
```

As in Plan 1's live branch, `size` is the length of the representation actually loaded and the range is computed from it after loading. `load_file` runs in Plan 1's `tenant_read_tx`, so the snapshot, the node and the blob key come from one snapshot of the database; the read-only transaction ends with `rollback()`.

5. `get_file` and `head_file` keep calling `file_headers(&mut response, &read, …)` as in Plan 1; the ETag now comes from `read.etag`.

- [ ] **Step 7: Add the handlers and routes**

Append to `src/api/history.rs`:

```rust
use mindmount_proto::api::{RestoreRequest, VersionsResponse};
use axum::http::HeaderMap;
use axum::response::Response;
use uuid::Uuid;

use super::admin::request_context;
use super::tree_ops::entry_response;
use crate::store::history::{list_versions, restore};

#[derive(Deserialize)]
pub struct VersionsQuery {
    pub path: Option<String>,
    pub node_id: Option<Uuid>,
}

pub async fn versions_handler(State(state): State<AppState>, caller: Caller, Query(query): Query<VersionsQuery>) -> AppResult<Json<VersionsResponse>> {
    let path = query.path.as_deref().map(FsPath::parse).transpose().map_err(AppError::invalid_path)?;
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(list_versions(&state, tenant, &caller, path.as_ref(), query.node_id).await?))
}

pub async fn restore_handler(State(state): State<AppState>, caller: Caller, headers: HeaderMap, Json(body): Json<RestoreRequest>) -> AppResult<Response> {
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    Ok(entry_response(restore(&state, tenant, &caller, &request, &body).await?))
}
```

Routes:

```rust
        .route("/v1/versions", get(history::versions_handler))
        .route("/v1/restore", axum::routing::post(history::restore_handler))
```

- [ ] **Step 8: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test history --test files_read`
Expected: 11 history tests pass; the Plan 1 read tests still pass after the `FileRead` change.

- [ ] **Step 9: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): versions, snapshot reads, and restore through the locked write path

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 6: Background jobs (blob sweeps, snapshot retention)

**Files:**
- Create: `apps/mindmount/migrations/0003_blob_reference_indexes.sql`
- Modify: `crates/mindmount-server/src/config.rs` (add `JobsConfig` to `Config`)
- Modify: `crates/mindmount-server/src/blobs/mod.rs`, `blobs/s3.rs` (add `list_older_than`)
- Create: `crates/mindmount-server/src/jobs.rs`; modify `src/lib.rs`, `src/app.rs` (spawn in `serve`)
- Modify: `crates/mindmount-server/tests/common/mod.rs` (`test_config` sets `jobs.enabled = false`)
- Create: `crates/mindmount-server/tests/jobs.rs`

**Interfaces:**
- Produces:
  - `config::JobsConfig { enabled: bool (true), interval_secs: u64 (300), unreferenced_grace_secs: u64 (3600), orphan_grace_secs: u64 (86400) }`, added as `Config.jobs` (`#[serde(default)]`)
  - `BlobStore::list_older_than(&self, prefix: &str, older_than: SystemTime) -> Result<Vec<BlobKey>, BlobError>`
  - `jobs::{try_lead, release_lead, sweep_unreferenced_blobs, sweep_orphan_objects, prune_snapshots, run_once, spawn}`:
    - `try_lead(db: &Db) -> AppResult<Option<PoolConnection<Postgres>>>`: holds a session advisory lock while the connection is held
    - `release_lead(conn) -> AppResult<()>`
    - `sweep_unreferenced_blobs(state, tenant, grace: Duration) -> AppResult<usize>`
    - `sweep_orphan_objects(state, tenant, grace: Duration) -> AppResult<usize>`
    - `prune_snapshots(state, tenant) -> AppResult<u64>`
    - `run_once(state) -> AppResult<()>`: all tenants, all jobs
    - `spawn(state: AppState)`: the periodic loop; only `app::serve` calls it, never `TestApp`
- Rules (spec "Blob lifecycle" and "Background jobs"):
  - The unreferenced sweep deletes rows first, using `FOR UPDATE SKIP LOCKED`, commits, and only then deletes the objects.
  - The orphan sweep deletes objects that have no `blobs` row and are older than 24 h.
  - Retention keeps the last `snapshot_keep_last` snapshots per file, and deletes older ones past `snapshot_retention_days`.
  - The leader lock is a session-level advisory lock and must be released before its connection returns to the pool.
  - The grace period also covers restore's gap between its two transactions: Task 5's `touch_snapshot_blob` refreshes `last_used_at`, so a blob whose snapshot is pruned mid-restore survives the sweep. A test pins this.

- [ ] **Step 1: Add the indexes**

The sweep's `NOT EXISTS` checks, the foreign-key checks when a `blobs` row is deleted, and the orphan check by `object_key` all need indexes that the spec did not list.

`migrations/0003_blob_reference_indexes.sql`:

```sql
CREATE INDEX nodes_blob ON nodes (tenant_id, blob_sha256) WHERE blob_sha256 IS NOT NULL;
CREATE INDEX snapshots_blob ON snapshots (tenant_id, blob_sha256) WHERE blob_sha256 IS NOT NULL;
CREATE INDEX blobs_object_key ON blobs (tenant_id, object_key);
```

- [ ] **Step 2: Write the failing tests**

`tests/jobs.rs`:

```rust
mod common;

use std::time::Duration;

use mindmount_proto::api::{PutAnchorRequest, TenantSettings};
use mindmount_server::blobs::BlobKey;
use mindmount_server::jobs::{prune_snapshots, release_lead, sweep_orphan_objects, sweep_unreferenced_blobs, try_lead};
use mindmount_server::store::blob_rows::claim_blob;
use mindmount_server::store::history::touch_snapshot_blob;
use bytes::Bytes;
use common::{Actor, TestApp, p};
use reqwest::Method;

async fn put_blob(app: &TestApp, path: &str, fill: u8) {
    app.root().request(Method::PUT, &Actor::file_url(path)).body(vec![fill; 300_000]).send().await.unwrap();
}

async fn blob_keys(app: &TestApp) -> Vec<String> {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT object_key FROM blobs").fetch_all(&mut *tx).await.unwrap()
}

#[tokio::test]
async fn unreferenced_blobs_are_swept_rows_first_then_objects() {
    let app = TestApp::spawn().await;
    put_blob(&app, "/keep.bin", 1).await;
    put_blob(&app, "/drop.bin", 2).await;
    let before = blob_keys(&app).await;
    app.root().delete_file("/drop.bin").await;

    let tenant = app.tenant_uuid().await;
    assert_eq!(sweep_unreferenced_blobs(&app.state, tenant, Duration::ZERO).await.unwrap(), 1);
    let after = blob_keys(&app).await;
    assert_eq!(after.len(), 1);
    let dropped = before.iter().find(|k| !after.contains(k)).unwrap();
    assert!(app.state.blobs.head(&BlobKey::from_stored(dropped.clone())).await.unwrap().is_none());
    assert_eq!(app.root().get_file("/keep.bin").await.status(), 200);
}

#[tokio::test]
async fn a_blob_being_reclaimed_by_a_writer_is_skipped() {
    let app = TestApp::spawn().await;
    put_blob(&app, "/f.bin", 3).await;
    let tenant = app.tenant_uuid().await;
    let (sha, key): (Vec<u8>, String) = {
        let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
        sqlx::query_as("SELECT sha256, object_key FROM blobs").fetch_one(&mut *tx).await.unwrap()
    };
    app.root().delete_file("/f.bin").await;

    let mut writer = app.state.db.tenant_tx(tenant).await.unwrap();
    claim_blob(&mut writer, tenant, &sha, &BlobKey::from_stored("unused".into()), 300_000).await.unwrap();
    assert_eq!(sweep_unreferenced_blobs(&app.state, tenant, Duration::ZERO).await.unwrap(), 0, "locked row skipped");
    writer.commit().await.unwrap();
    assert!(app.state.blobs.head(&BlobKey::from_stored(key)).await.unwrap().is_some());
}

#[tokio::test]
async fn orphan_objects_without_rows_are_deleted() {
    let app = TestApp::spawn().await;
    put_blob(&app, "/kept.bin", 4).await;
    let tenant = app.tenant_uuid().await;
    let orphan = BlobKey::for_new_blob(&app.state.config.blobs.prefix, tenant);
    let mut upload = app.state.blobs.start_upload(&orphan).await.unwrap();
    upload.write(Bytes::from_static(b"orphan")).await.unwrap();
    upload.finish().await.unwrap();

    assert_eq!(sweep_orphan_objects(&app.state, tenant, Duration::ZERO).await.unwrap(), 1);
    assert!(app.state.blobs.head(&orphan).await.unwrap().is_none());
    assert_eq!(app.root().get_file("/kept.bin").await.status(), 200);
}

#[tokio::test]
async fn retention_keeps_the_last_n_snapshots() {
    let app = TestApp::spawn().await;
    let anchor = PutAnchorRequest { path: p("/kept"), snapshots: Some(true) };
    app.root().request(Method::PUT, "/v1/anchors").json(&anchor).send().await.unwrap();
    let settings = TenantSettings { inline_text_max_bytes: None, snapshot_retention_days: Some(0), snapshot_keep_last: Some(2) };
    app.root().request(Method::PUT, "/v1/tenant/settings").json(&settings).send().await.unwrap();
    for i in 0..5 {
        app.root().put_text("/kept/a.md", &format!("v{i}")).await;
    }
    let tenant = app.tenant_uuid().await;
    assert_eq!(prune_snapshots(&app.state, tenant).await.unwrap(), 3);
}

/// Restore's window: its first transaction touched the snapshot's blob, then retention
/// pruned the snapshot before `commit_write` ran. The sweep must keep the blob.
#[tokio::test]
async fn a_blob_touched_by_restore_survives_pruning_and_the_sweep() {
    let app = TestApp::spawn().await;
    let anchor = PutAnchorRequest { path: p("/kept"), snapshots: Some(true) };
    app.root().request(Method::PUT, "/v1/anchors").json(&anchor).send().await.unwrap();
    put_blob(&app, "/kept/r.bin", 5).await;
    put_blob(&app, "/kept/r.bin", 6).await;
    let tenant = app.tenant_uuid().await;
    let (sha, key): (Vec<u8>, String) = {
        let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
        sqlx::query_as(
            "SELECT b.sha256, b.object_key FROM blobs b
             WHERE NOT EXISTS (SELECT 1 FROM nodes n WHERE n.tenant_id = b.tenant_id AND n.blob_sha256 = b.sha256)",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap()
    };
    let age_blobs = "UPDATE blobs SET last_used_at = now() - interval '2 hours' WHERE tenant_id = $1";
    let grace = Duration::from_secs(app.state.config.jobs.unreferenced_grace_secs);

    app.owner_sql(age_blobs).await;
    let mut restoring = app.state.db.tenant_tx(tenant).await.unwrap();
    touch_snapshot_blob(&mut restoring, tenant, &sha).await.unwrap();
    restoring.commit().await.unwrap();
    app.owner_sql("DELETE FROM snapshots WHERE tenant_id = $1").await;
    assert_eq!(sweep_unreferenced_blobs(&app.state, tenant, grace).await.unwrap(), 0);
    assert!(app.state.blobs.head(&BlobKey::from_stored(key.clone())).await.unwrap().is_some());

    app.owner_sql(age_blobs).await;
    assert_eq!(sweep_unreferenced_blobs(&app.state, tenant, grace).await.unwrap(), 1, "control: an untouched blob is swept");
}

#[tokio::test]
async fn only_one_instance_leads() {
    let app = TestApp::spawn().await;
    let leader = try_lead(&app.state.db).await.unwrap().expect("first caller leads");
    assert!(try_lead(&app.state.db).await.unwrap().is_none());
    release_lead(leader).await.unwrap();
    let again = try_lead(&app.state.db).await.unwrap().expect("lock released");
    release_lead(again).await.unwrap();
}
```

`only_one_instance_leads` uses a lock shared by every test in the binary. If another test in `jobs.rs` ever takes the leader lock, mark this test `#[serial]` or give it its own key. Today no other test takes it.

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test jobs`
Expected: compile errors (`jobs` module missing).

- [ ] **Step 4: Add `JobsConfig` and `list_older_than`**

`config.rs`:

```rust
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct JobsConfig {
    pub enabled: bool,
    pub interval_secs: u64,
    pub unreferenced_grace_secs: u64,
    pub orphan_grace_secs: u64,
}

impl Default for JobsConfig {
    fn default() -> Self {
        Self { enabled: true, interval_secs: 300, unreferenced_grace_secs: 3_600, orphan_grace_secs: 86_400 }
    }
}
```

Add `#[serde(default)] pub jobs: JobsConfig` to `Config`. In `tests/common/mod.rs::test_config`, set `jobs: JobsConfig { enabled: false, ..Default::default() }`.

`blobs/mod.rs`, in the trait:

```rust
    async fn list_older_than(&self, prefix: &str, older_than: std::time::SystemTime) -> Result<Vec<BlobKey>, BlobError>;
```

`blobs/s3.rs`:

```rust
    async fn list_older_than(&self, prefix: &str, older_than: std::time::SystemTime) -> Result<Vec<BlobKey>, BlobError> {
        let cutoff: chrono::DateTime<chrono::Utc> = older_than.into();
        let objects: Vec<object_store::ObjectMeta> =
            self.store.list(Some(&Path::from(prefix))).try_collect().await.map_err(map_error)?;
        Ok(objects
            .into_iter()
            .filter(|meta| meta.last_modified < cutoff)
            .map(|meta| BlobKey::from_stored(meta.location.to_string()))
            .collect())
    }
```

`object_store::path::Path` normalizes away a trailing slash, so pass the prefix without one.

- [ ] **Step 5: Implement `jobs.rs`**

```rust
use std::time::{Duration, SystemTime};

use sqlx::Postgres;
use sqlx::pool::PoolConnection;
use uuid::Uuid;

use crate::app::AppState;
use crate::blobs::BlobKey;
use crate::db::Db;
use crate::error::AppResult;

/// "mindmnt1" (ASCII bytes): the session advisory lock that elects the job runner.
const LEADER_LOCK_KEY: i64 = 0x6D69_6E64_6D6E_7431;
const SWEEP_BATCH: i64 = 1_000;
const ORPHAN_CHECK_CHUNK: usize = 1_000;

pub async fn try_lead(db: &Db) -> AppResult<Option<PoolConnection<Postgres>>> {
    let mut conn = db.pool().acquire().await?;
    let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(LEADER_LOCK_KEY)
        .fetch_one(&mut *conn)
        .await?;
    Ok(acquired.then_some(conn))
}

/// Session locks survive transaction end, so the lock must be released before the
/// connection goes back to the pool.
pub async fn release_lead(mut conn: PoolConnection<Postgres>) -> AppResult<()> {
    sqlx::query("SELECT pg_advisory_unlock($1)").bind(LEADER_LOCK_KEY).execute(&mut *conn).await?;
    Ok(())
}

/// Rows first (skipping rows a writer holds), commit, then objects.
pub async fn sweep_unreferenced_blobs(state: &AppState, tenant: Uuid, grace: Duration) -> AppResult<usize> {
    let mut tx = state.db.tenant_tx(tenant).await?;
    let keys: Vec<String> = sqlx::query_scalar(
        "DELETE FROM blobs WHERE tenant_id = $1 AND sha256 IN (
             SELECT b.sha256 FROM blobs b
             WHERE b.tenant_id = $1 AND b.last_used_at < now() - make_interval(secs => $2)
               AND NOT EXISTS (SELECT 1 FROM nodes n WHERE n.tenant_id = $1 AND n.blob_sha256 = b.sha256)
               AND NOT EXISTS (SELECT 1 FROM snapshots s WHERE s.tenant_id = $1 AND s.blob_sha256 = b.sha256)
             LIMIT $3
             FOR UPDATE SKIP LOCKED)
         RETURNING object_key",
    )
    .bind(tenant)
    .bind(grace.as_secs_f64())
    .bind(SWEEP_BATCH)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    for key in &keys {
        if let Err(error) = state.blobs.delete(&BlobKey::from_stored(key.clone())).await {
            tracing::warn!(%error, key, "object delete failed; the orphan sweep will retry");
        }
    }
    Ok(keys.len())
}

pub async fn sweep_orphan_objects(state: &AppState, tenant: Uuid, grace: Duration) -> AppResult<usize> {
    let prefix = format!("{}/tenants/{tenant}/blobs", state.config.blobs.prefix);
    let candidates = state.blobs.list_older_than(&prefix, SystemTime::now() - grace).await?;
    let mut deleted = 0;
    for chunk in candidates.chunks(ORPHAN_CHECK_CHUNK) {
        let keys: Vec<&str> = chunk.iter().map(BlobKey::as_str).collect();
        let mut tx = state.db.tenant_tx(tenant).await?;
        let known: Vec<String> = sqlx::query_scalar("SELECT object_key FROM blobs WHERE tenant_id = $1 AND object_key = ANY($2)")
            .bind(tenant)
            .bind(&keys)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        for key in chunk.iter().filter(|k| !known.iter().any(|known| known == k.as_str())) {
            state.blobs.delete(key).await?;
            deleted += 1;
        }
    }
    Ok(deleted)
}

pub async fn prune_snapshots(state: &AppState, tenant: Uuid) -> AppResult<u64> {
    let settings = state.settings(tenant).await?;
    let mut tx = state.db.tenant_tx(tenant).await?;
    let pruned = sqlx::query(
        "DELETE FROM snapshots s
         WHERE s.tenant_id = $1
           AND s.created_at < now() - make_interval(days => $2)
           AND s.change_id NOT IN (
               SELECT change_id FROM (
                   SELECT change_id, row_number() OVER (PARTITION BY node_id ORDER BY change_id DESC) AS rank
                   FROM snapshots WHERE tenant_id = $1) ranked
               WHERE rank <= $3)",
    )
    .bind(tenant)
    .bind(settings.snapshot_retention_days as i32)
    .bind(settings.snapshot_keep_last as i64)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(pruned)
}

pub async fn run_once(state: &AppState) -> AppResult<()> {
    let tenants: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM tenants").fetch_all(state.db.pool()).await?;
    let jobs = &state.config.jobs;
    for tenant in tenants {
        let pruned = prune_snapshots(state, tenant).await?;
        let swept = sweep_unreferenced_blobs(state, tenant, Duration::from_secs(jobs.unreferenced_grace_secs)).await?;
        let orphans = sweep_orphan_objects(state, tenant, Duration::from_secs(jobs.orphan_grace_secs)).await?;
        if pruned + swept as u64 + orphans as u64 > 0 {
            tracing::info!(%tenant, pruned, swept, orphans, "background jobs");
        }
    }
    Ok(())
}

pub fn spawn(state: AppState) {
    if !state.config.jobs.enabled {
        return;
    }
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(state.config.jobs.interval_secs));
        loop {
            interval.tick().await;
            match try_lead(&state.db).await {
                Ok(Some(leader)) => {
                    if let Err(error) = run_once(&state).await {
                        tracing::warn!(%error, "background jobs failed");
                    }
                    if let Err(error) = release_lead(leader).await {
                        tracing::warn!(%error, "failed to release the job leader lock");
                    }
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "could not try the job leader lock"),
            }
        }
    });
}
```

Prune runs before the unreferenced sweep, so blobs freed by pruning are collected after their grace period.

Add `pub mod jobs;` to `lib.rs`. In `app::serve`, build the state, call `crate::jobs::spawn(state.clone())`, then `serve_on(listener, state)`.

- [ ] **Step 6: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test jobs`
Expected: 6 tests pass.

- [ ] **Step 7: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): leader-elected background jobs for blob sweeps and snapshot retention

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 7: The `mindmount-client` crate and the CLI file commands

**Files:**
- Create: `crates/mindmount-client/Cargo.toml` (via `cargo new --lib`), `crates/mindmount-client/src/lib.rs`
- Create: `crates/mindmount-server/tests/client.rs` (client integration tests against `TestApp`)
- Create: `crates/mindmount-cli/src/commands.rs`, `crates/mindmount-cli/src/lifecycle.rs`; modify `crates/mindmount-cli/src/main.rs`

**Interfaces:**
- Produces (`mindmount_client`):
  - `Auth::{Bearer(String), Open { tenant: String, principal: Option<String>, groups: Vec<String>, scope: Option<String> }}`
  - `ClientError::{Api { status: u16, error: Option<ApiError> }, Http(reqwest::Error)}`, with `ClientError::code(&self) -> Option<ErrorCode>`
  - `Client::new(base_url, auth)`
  - Methods: `put`, `read`, `stat`, `list`, `delete`, `move_path`, `edit`, `glob`, `grep`, `changes`, `write_batch`. Each mirrors its endpoint and returns the proto type.
- CLI: `mindmount [--server URL] [--token T | --tenant T] <ls|cat|put|mv|rm|grep|glob|log> …`
  - `--server` reads `MINDMOUNT_SERVER` (default `http://localhost:7070`).
  - `--token` reads `MINDMOUNT_TOKEN`; `--tenant` reads `MINDMOUNT_TENANT`. Without a token the CLI uses open mode.
- CLI: `mindmount migrate --s3-lifecycle --config <file>` also installs the bucket rule "abort incomplete multipart uploads after 1 day" on the blob prefix. It merges with existing rules and replaces any older rule with the same id. Only a `NoSuchLifecycleConfiguration` answer counts as "no existing rules"; any other read failure aborts before the PUT, which would otherwise erase the bucket's other rules.

- [ ] **Step 1: Create the crate and add dependencies**

```bash
cargo new --lib crates/mindmount-client
cd crates/mindmount-client
cargo add mindmount-proto --path ../mindmount-proto
cargo add reqwest --features json,stream
cargo add bytes serde serde_json thiserror futures
cd ../mindmount-server
cargo add --dev mindmount-client --path ../mindmount-client
cd ../..
```

Use the workspace `edition`, `license` and `publish` keys.

- [ ] **Step 2: Write the failing client tests**

`crates/mindmount-server/tests/client.rs`:

```rust
mod common;

use mindmount_client::{Auth, Client};
use mindmount_proto::api::{EditRequest, GlobRequest, GrepLine, GrepOutput, GrepRequest};
use mindmount_proto::error::ErrorCode;
use common::{TestApp, p};

fn client(app: &TestApp) -> Client {
    Client::new(app.base_url.clone(), Auth::Open { tenant: app.tenant.clone(), principal: None, groups: vec![], scope: None })
}

#[tokio::test]
async fn round_trips_every_file_operation() {
    let app = TestApp::spawn().await;
    let fs = client(&app);
    let created = fs.put(&p("/docs/a.md"), "hello world", Some("text/markdown")).await.unwrap();
    assert_eq!(created.version, Some(1));
    assert_eq!(fs.read(&p("/docs/a.md")).await.unwrap().as_ref(), b"hello world");
    assert_eq!(fs.stat(&p("/docs/a.md")).await.unwrap().size_bytes, Some(11));
    assert_eq!(fs.list(&p("/docs"), None, None).await.unwrap().entries.len(), 1);

    let edit = EditRequest { path: p("/docs/a.md"), old: "world".into(), new: "agents".into(), replace_all: false, if_version: None };
    assert_eq!(fs.edit(&edit).await.unwrap().version, Some(2));
    fs.move_path(&p("/docs/a.md"), &p("/docs/b.md"), false).await.unwrap();

    let globbed = fs.glob(&GlobRequest { path: p("/docs"), pattern: "*.md".into(), limit: None }).await.unwrap();
    assert_eq!(globbed.paths, vec![p("/docs/b.md")]);
    let grep = GrepRequest {
        path: p("/docs"),
        pattern: "agents".into(),
        fixed: true,
        case_insensitive: false,
        include_glob: None,
        output: GrepOutput::Files,
        context_lines: 0,
        limit: None,
    };
    let lines = fs.grep(&grep).await.unwrap();
    assert!(matches!(&lines[0], GrepLine::File { path, .. } if *path == p("/docs/b.md")));
    assert!(fs.changes(&p("/docs"), true, None).await.unwrap().changes.len() >= 3);

    fs.delete(&p("/docs/b.md")).await.unwrap();
    let missing = fs.read(&p("/docs/b.md")).await.unwrap_err();
    assert_eq!(missing.code(), Some(ErrorCode::NotFound));
}
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test client`
Expected: compile errors (`mindmount_client` is empty).

- [ ] **Step 4: Implement the client**

`crates/mindmount-client/src/lib.rs`:

```rust
use mindmount_proto::api::{
    ChangesResponse, EditRequest, GlobRequest, GlobResponse, GrepLine, GrepRequest, MoveRequest, MoveResponse,
    WriteBatchItem, WriteBatchRequest, WriteBatchResponse,
};
use mindmount_proto::error::{ApiError, ErrorCode};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, ListResponse};
use bytes::Bytes;
use reqwest::{Method, RequestBuilder, Response};
use serde::de::DeserializeOwned;

const TENANT_HEADER: &str = "x-mindmount-tenant";
const PRINCIPAL_HEADER: &str = "x-mindmount-principal";
const GROUPS_HEADER: &str = "x-mindmount-groups";
const SCOPE_HEADER: &str = "x-mindmount-scope";

#[derive(Debug, Clone)]
pub enum Auth {
    Bearer(String),
    /// Open mode (`MINDMOUNT_AUTH_MODE=none`). Without a principal the server treats the caller as root.
    Open { tenant: String, principal: Option<String>, groups: Vec<String>, scope: Option<String> },
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("mindmount returned {status}: {}", error.as_ref().map_or("", |e| e.message.as_str()))]
    Api { status: u16, error: Option<ApiError> },
    #[error(transparent)]
    Http(#[from] reqwest::Error),
}

impl ClientError {
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Api { error: Some(error), .. } => Some(error.code),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;

#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    auth: Auth,
}

impl Client {
    pub fn new(base_url: impl Into<String>, auth: Auth) -> Self {
        Self { http: reqwest::Client::new(), base_url: base_url.into().trim_end_matches('/').to_owned(), auth }
    }

    fn request(&self, method: Method, path_and_query: &str) -> RequestBuilder {
        let builder = self.http.request(method, format!("{}{}", self.base_url, path_and_query));
        match &self.auth {
            Auth::Bearer(token) => builder.bearer_auth(token),
            Auth::Open { tenant, principal, groups, scope } => {
                let mut builder = builder.header(TENANT_HEADER, tenant);
                if let Some(principal) = principal {
                    builder = builder.header(PRINCIPAL_HEADER, principal);
                }
                if !groups.is_empty() {
                    builder = builder.header(GROUPS_HEADER, groups.join(","));
                }
                if let Some(scope) = scope {
                    builder = builder.header(SCOPE_HEADER, scope);
                }
                builder
            }
        }
    }

    fn file_url(path: &FsPath) -> String {
        format!("/v1/files/{}", path.to_url_tail())
    }

    async fn checked(response: Response) -> Result<Response> {
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status().as_u16();
        Err(ClientError::Api { status, error: response.json().await.ok() })
    }

    async fn json<T: DeserializeOwned>(builder: RequestBuilder) -> Result<T> {
        Ok(Self::checked(builder.send().await?).await?.json().await?)
    }

    async fn ndjson<T: DeserializeOwned>(builder: RequestBuilder) -> Result<Vec<T>> {
        let text = Self::checked(builder.send().await?).await?.text().await?;
        text.lines()
            .map(|line| serde_json::from_str(line).map_err(|e| ClientError::Api { status: 200, error: Some(bad_line(e)) }))
            .collect()
    }

    pub async fn put(&self, path: &FsPath, body: impl Into<reqwest::Body>, content_type: Option<&str>) -> Result<EntryMeta> {
        let mut builder = self.request(Method::PUT, &Self::file_url(path)).body(body);
        if let Some(content_type) = content_type {
            builder = builder.header(reqwest::header::CONTENT_TYPE, content_type);
        }
        Self::json(builder).await
    }

    pub async fn read(&self, path: &FsPath) -> Result<Bytes> {
        Ok(Self::checked(self.request(Method::GET, &Self::file_url(path)).send().await?).await?.bytes().await?)
    }

    /// The raw response, for streaming large files with `bytes_stream()`.
    pub async fn read_response(&self, path: &FsPath) -> Result<Response> {
        Self::checked(self.request(Method::GET, &Self::file_url(path)).send().await?).await
    }

    pub async fn stat(&self, path: &FsPath) -> Result<EntryMeta> {
        Self::json(self.request(Method::GET, "/v1/stat").query(&[("path", path.as_str())])).await
    }

    pub async fn list(&self, path: &FsPath, cursor: Option<&str>, limit: Option<usize>) -> Result<ListResponse> {
        let mut query = vec![("path", path.as_str().to_owned())];
        if let Some(cursor) = cursor {
            query.push(("cursor", cursor.to_owned()));
        }
        if let Some(limit) = limit {
            query.push(("limit", limit.to_string()));
        }
        Self::json(self.request(Method::GET, "/v1/list").query(&query)).await
    }

    pub async fn delete(&self, path: &FsPath) -> Result<()> {
        Self::checked(self.request(Method::DELETE, &Self::file_url(path)).send().await?).await?;
        Ok(())
    }

    pub async fn move_path(&self, from: &FsPath, to: &FsPath, overwrite: bool) -> Result<MoveResponse> {
        let body = MoveRequest { from: from.clone(), to: to.clone(), overwrite };
        Self::json(self.request(Method::POST, "/v1/move").json(&body)).await
    }

    pub async fn edit(&self, request: &EditRequest) -> Result<EntryMeta> {
        Self::json(self.request(Method::POST, "/v1/edit").json(request)).await
    }

    pub async fn glob(&self, request: &GlobRequest) -> Result<GlobResponse> {
        Self::json(self.request(Method::POST, "/v1/glob").json(request)).await
    }

    pub async fn grep(&self, request: &GrepRequest) -> Result<Vec<GrepLine>> {
        Self::ndjson(self.request(Method::POST, "/v1/grep").json(request)).await
    }

    pub async fn changes(&self, path: &FsPath, recursive: bool, limit: Option<usize>) -> Result<ChangesResponse> {
        let mut query = vec![("path", path.as_str().to_owned()), ("recursive", recursive.to_string())];
        if let Some(limit) = limit {
            query.push(("limit", limit.to_string()));
        }
        Self::json(self.request(Method::GET, "/v1/changes").query(&query)).await
    }

    pub async fn write_batch(&self, items: Vec<WriteBatchItem>) -> Result<WriteBatchResponse> {
        Self::json(self.request(Method::POST, "/v1/write-batch").json(&WriteBatchRequest { items })).await
    }
}

fn bad_line(error: serde_json::Error) -> ApiError {
    ApiError {
        code: ErrorCode::Internal,
        message: format!("malformed NDJSON line: {error}"),
        path: None,
        request_id: String::new(),
        item_index: None,
        redacted: None,
    }
}
```

- [ ] **Step 5: Run the client tests to verify they pass**

Run: `cargo test -p mindmount-server --test client`
Expected: 1 test passes.

- [ ] **Step 6: Add the CLI file commands**

```bash
cd crates/mindmount-cli
cargo add mindmount-client --path ../mindmount-client
cargo add mindmount-proto --path ../mindmount-proto
cargo add tokio-util --features io
cargo add futures
cd ../..
```

`crates/mindmount-cli/src/commands.rs`:

```rust
use std::io::Write;
use std::path::PathBuf;

use mindmount_client::{Auth, Client};
use mindmount_proto::api::{GlobRequest, GrepLine, GrepOutput, GrepRequest};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use clap::{Args, Subcommand};
use futures::StreamExt;

const STDIN_MARKER: &str = "-";

#[derive(Args)]
pub struct Connection {
    #[arg(long, env = "MINDMOUNT_SERVER", default_value = "http://localhost:7070")]
    pub server: String,
    #[arg(long, env = "MINDMOUNT_TOKEN")]
    pub token: Option<String>,
    /// Open mode only (no token): the tenant to act in.
    #[arg(long, env = "MINDMOUNT_TENANT", default_value = "default")]
    pub tenant: String,
}

impl Connection {
    pub fn client(&self) -> Client {
        let auth = match &self.token {
            Some(token) => Auth::Bearer(token.clone()),
            None => Auth::Open { tenant: self.tenant.clone(), principal: None, groups: vec![], scope: None },
        };
        Client::new(self.server.clone(), auth)
    }
}

#[derive(Subcommand)]
pub enum FileCommand {
    /// List a folder.
    Ls { path: String },
    /// Print a file to stdout.
    Cat { path: String },
    /// Upload a local file ("-" for stdin).
    Put { local: String, remote: String },
    /// Move or rename.
    Mv { from: String, to: String, #[arg(long)] overwrite: bool },
    /// Delete a file.
    Rm { path: String },
    /// Search file contents.
    Grep {
        pattern: String,
        path: String,
        #[arg(short = 'i')]
        ignore_case: bool,
        #[arg(short = 'F')]
        fixed: bool,
        #[arg(short = 'l')]
        files_only: bool,
        #[arg(short = 'c')]
        count: bool,
        #[arg(long)]
        include: Option<String>,
    },
    /// Find paths by glob.
    Glob { pattern: String, path: String },
    /// Show the change log.
    Log { path: String, #[arg(short = 'r')] recursive: bool, #[arg(short = 'n', default_value_t = 50)] limit: usize },
}

fn fs_path(raw: &str) -> anyhow::Result<FsPath> {
    FsPath::parse(raw).map_err(|e| anyhow::anyhow!("{raw}: {e}"))
}

pub async fn run(connection: &Connection, command: FileCommand) -> anyhow::Result<()> {
    let client = connection.client();
    let mut out = std::io::stdout().lock();
    match command {
        FileCommand::Ls { path } => {
            let listing = client.list(&fs_path(&path)?, None, None).await?;
            for entry in listing.entries {
                let kind = match entry.kind {
                    NodeKind::File => "file",
                    NodeKind::Link => "link",
                    NodeKind::Dir => "dir",
                };
                writeln!(out, "{kind}\t{}\t{}", entry.size_bytes.map_or("-".into(), |s| s.to_string()), entry.name)?;
            }
        }
        FileCommand::Cat { path } => {
            let mut stream = client.read_response(&fs_path(&path)?).await?.bytes_stream();
            while let Some(chunk) = stream.next().await {
                out.write_all(&chunk?)?;
            }
        }
        FileCommand::Put { local, remote } => {
            let body = if local == STDIN_MARKER {
                reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(tokio::io::stdin()))
            } else {
                let file = tokio::fs::File::open(PathBuf::from(&local)).await?;
                reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(file))
            };
            let entry = client.put(&fs_path(&remote)?, body, None).await?;
            writeln!(out, "{} (version {})", entry.path, entry.version.unwrap_or(0))?;
        }
        FileCommand::Mv { from, to, overwrite } => {
            let moved = client.move_path(&fs_path(&from)?, &fs_path(&to)?, overwrite).await?;
            writeln!(out, "moved {} node(s)", moved.moved)?;
        }
        FileCommand::Rm { path } => client.delete(&fs_path(&path)?).await?,
        FileCommand::Grep { pattern, path, ignore_case, fixed, files_only, count, include } => {
            let output = if count { GrepOutput::Count } else if files_only { GrepOutput::Files } else { GrepOutput::Lines };
            let request = GrepRequest {
                path: fs_path(&path)?,
                pattern,
                fixed,
                case_insensitive: ignore_case,
                include_glob: include,
                output,
                context_lines: 0,
                limit: None,
            };
            for line in client.grep(&request).await? {
                match line {
                    GrepLine::Match { path, line_number, line, .. } => writeln!(out, "{path}:{line_number}:{line}")?,
                    GrepLine::File { path, count: Some(n) } => writeln!(out, "{path}:{n}")?,
                    GrepLine::File { path, count: None } => writeln!(out, "{path}")?,
                    GrepLine::Summary { complete: false, truncated_reason, .. } => {
                        eprintln!("results truncated: {truncated_reason:?}");
                    }
                    GrepLine::Summary { .. } => {}
                }
            }
        }
        FileCommand::Glob { pattern, path } => {
            let found = client.glob(&GlobRequest { path: fs_path(&path)?, pattern, limit: None }).await?;
            for path in found.paths {
                writeln!(out, "{path}")?;
            }
        }
        FileCommand::Log { path, recursive, limit } => {
            for change in client.changes(&fs_path(&path)?, recursive, Some(limit)).await?.changes {
                let shown = change.path.map_or("<redacted>".into(), |p| p.to_string());
                writeln!(out, "{}\t{}\t{}\t{shown}", change.created_at.to_rfc3339(), change.actor, change.op)?;
            }
        }
    }
    Ok(())
}
```

`crates/mindmount-cli/src/lifecycle.rs`:

```bash
cd crates/mindmount-cli && cargo add aws-config aws-sdk-s3 && cd ../..
```

```rust
use mindmount_server::config::BlobConfig;
use aws_sdk_s3::error::ProvideErrorMetadata;
use aws_sdk_s3::types::{
    AbortIncompleteMultipartUpload, BucketLifecycleConfiguration, ExpirationStatus, LifecycleRule, LifecycleRuleFilter,
};

const RULE_ID: &str = "mindmount-abort-incomplete-uploads";
const ABORT_AFTER_DAYS: i32 = 1;
const NO_LIFECYCLE_CONFIGURATION: &str = "NoSuchLifecycleConfiguration";

/// Only S3's explicit "no configuration" answer means there are no rules to keep. Any
/// other failure (access denied, throttling, a network error) must stop the install: the
/// PUT below replaces every rule on the bucket.
fn is_missing_configuration(code: Option<&str>) -> bool {
    code == Some(NO_LIFECYCLE_CONFIGURATION)
}

/// Installs (or replaces) the "abort incomplete multipart uploads" rule on the blob prefix,
/// keeping every other rule on the bucket.
pub async fn ensure_abort_incomplete_rule(blobs: &BlobConfig) -> anyhow::Result<()> {
    let shared = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
    let mut s3_config = aws_sdk_s3::config::Builder::from(&shared).force_path_style(blobs.force_path_style);
    if let Some(endpoint) = &blobs.endpoint {
        s3_config = s3_config.endpoint_url(endpoint);
    }
    let client = aws_sdk_s3::Client::from_conf(s3_config.build());

    let existing = match client.get_bucket_lifecycle_configuration().bucket(&blobs.bucket).send().await {
        Ok(output) => output.rules.unwrap_or_default(),
        Err(error) if is_missing_configuration(error.as_service_error().and_then(|e| e.code())) => Vec::new(),
        Err(error) => return Err(anyhow::Error::new(error).context("reading the bucket's lifecycle rules")),
    };
    let mut rules: Vec<LifecycleRule> = existing.into_iter().filter(|r| r.id.as_deref() != Some(RULE_ID)).collect();
    rules.push(
        LifecycleRule::builder()
            .id(RULE_ID)
            .status(ExpirationStatus::Enabled)
            .filter(LifecycleRuleFilter::builder().prefix(format!("{}/", blobs.prefix)).build())
            .abort_incomplete_multipart_upload(
                AbortIncompleteMultipartUpload::builder().days_after_initiation(ABORT_AFTER_DAYS).build(),
            )
            .build()?,
    );
    client
        .put_bucket_lifecycle_configuration()
        .bucket(&blobs.bucket)
        .lifecycle_configuration(BucketLifecycleConfiguration::builder().set_rules(Some(rules)).build()?)
        .send()
        .await?;
    Ok(())
}
```

If the resolved `aws-sdk-s3` exposes `LifecycleRuleFilter` as an enum (older SDKs), use `LifecycleRuleFilter::Prefix(...)` instead. Check with `cargo doc -p aws-sdk-s3 --open`.

At the bottom of `lifecycle.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::is_missing_configuration;

    #[test]
    fn only_a_missing_configuration_counts_as_no_rules() {
        assert!(is_missing_configuration(Some("NoSuchLifecycleConfiguration")));
        assert!(!is_missing_configuration(Some("AccessDenied")));
        assert!(!is_missing_configuration(Some("SlowDown")));
        assert!(!is_missing_configuration(None), "a network error has no service code");
    }
}
```

Wire both into `main.rs`:

```rust
mod commands;
mod lifecycle;

#[derive(Parser)]
#[command(name = "mindmount", about = "Multi-tenant file service for agents")]
struct Cli {
    #[command(flatten)]
    connection: commands::Connection,
    #[command(subcommand)]
    command: Command,
}
```

Add `#[command(flatten)] File(commands::FileCommand)` as a variant of `Command`, and extend `Migrate`:

```rust
    Migrate {
        #[arg(long, env = "MINDMOUNT_MIGRATE_DATABASE_URL")]
        database_url: String,
        /// Also install the abort-incomplete-multipart-uploads lifecycle rule (needs --config).
        #[arg(long)]
        s3_lifecycle: bool,
        #[arg(long, env = "MINDMOUNT_CONFIG")]
        config: Option<PathBuf>,
    },
```

Match arms:

```rust
        Command::File(command) => commands::run(&cli.connection, command).await,
        Command::Migrate { database_url, s3_lifecycle, config } => {
            let pool = sqlx::PgPool::connect(&database_url).await?;
            mindmount_server::db::MIGRATOR.run(&pool).await?;
            println!("migrations applied");
            if s3_lifecycle {
                let config = Config::load(config.as_deref())?;
                lifecycle::ensure_abort_incomplete_rule(&config.blobs).await?;
                println!("lifecycle rule installed on s3://{}/{}/", config.blobs.bucket, config.blobs.prefix);
            }
            Ok(())
        }
```

Because `main` now binds `let cli = Cli::parse();` and matches on `cli.command`, update the existing arms to match.

Add a CLI definition test at the bottom of `main.rs`:

```rust
#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        super::Cli::command().debug_assert();
    }
}
```

- [ ] **Step 7: Verify the CLI**

Run: `cargo test -p mindmount-cli`
Expected: `cli_definition_is_valid` and `only_a_missing_configuration_counts_as_no_rules` pass.

Manual check, from `apps/mindmount`:
1. Run `docker compose up -d`.
2. Run `cargo run -p mindmount-cli -- put Cargo.toml /docs/cargo.toml`, then `ls /docs`, `cat /docs/cargo.toml`, `grep workspace /docs`, `log /docs -r`.
3. Expected: each command prints the corresponding results, and `log` shows the `create` row.

- [ ] **Step 8: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): Rust client, CLI file commands, S3 lifecycle rule installer

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 8: OpenAPI document, Prometheus metrics, OpenTelemetry tracing

**Files:**
- Modify: `crates/mindmount-proto/Cargo.toml` (optional `openapi` feature), and every proto type (`ToSchema`)
- Create: `crates/mindmount-server/src/openapi.rs`, `src/telemetry.rs`; modify `src/lib.rs`, `src/app.rs`
- Modify: every handler in `src/api/*.rs` (add a `#[utoipa::path]` annotation)
- Modify: `crates/mindmount-cli/src/main.rs` (`telemetry::init_tracing`)
- Create: `crates/mindmount-server/tests/openapi.rs`

**Interfaces:**
- Produces:
  - `GET /v1/openapi.json`: the OpenAPI 3.1 document listing all 29 operations below.
  - `GET /metrics`: Prometheus text format, with `mindmount_http_requests_total{method,route,status}` and `mindmount_http_request_duration_seconds{method,route,status}`.
  - `telemetry::metrics_handle() -> &'static PrometheusHandle`: the recorder is installed once per process.
  - `telemetry::track_requests`: a middleware used as a `route_layer`, so `MatchedPath` is set.
  - `telemetry::init_tracing() -> anyhow::Result<Option<SdkTracerProvider>>`: a JSON-capable fmt layer, plus OTLP export when `OTEL_EXPORTER_OTLP_ENDPOINT` is set.

The 29 operations (method, path, handler):

| Method | Path | Handler |
|---|---|---|
| GET, HEAD, PUT, DELETE | `/v1/files/{path}` | `files::get_file`, `head_file`, `put_file`, `delete_file_handler` |
| GET | `/v1/stat` | `browse::stat` |
| GET | `/v1/list` | `browse::list` |
| GET, PUT | `/v1/tenant/settings` | `admin::get_settings`, `put_settings` |
| GET, PUT, DELETE | `/v1/acl` | `admin::read_acl`, `put_acl`, `delete_acl` |
| GET | `/v1/acl/readable-ids` | `admin::readable_ids` |
| PUT, DELETE | `/v1/anchors` | `admin::put_anchor_handler`, `delete_anchor_handler` |
| POST, DELETE | `/v1/links` | `admin::create_link_handler`, `delete_link_handler` |
| POST | `/v1/move` | `tree_ops::move_handler` |
| POST | `/v1/delete-folder` | `tree_ops::delete_folder_handler` |
| POST | `/v1/edit` | `tree_ops::edit_handler` |
| PATCH | `/v1/metadata` | `tree_ops::metadata_handler` |
| POST | `/v1/write-batch` | `batch::write_batch_handler` |
| POST | `/v1/read-batch` | `batch::read_batch_handler` |
| POST | `/v1/lookup` | `batch::lookup_handler` |
| POST | `/v1/glob` | `search::glob_handler` |
| POST | `/v1/grep` | `search::grep_handler` |
| GET | `/v1/tree` | `search::tree_handler` |
| GET | `/v1/changes` | `history::changes_handler` |
| GET | `/v1/versions` | `history::versions_handler` |
| POST | `/v1/restore` | `history::restore_handler` |

- [ ] **Step 1: Add dependencies**

```bash
cd crates/mindmount-proto && cargo add utoipa --optional --features chrono,uuid && cd ../..
cd crates/mindmount-server
cargo add utoipa --features axum_extras,chrono,uuid
cargo add mindmount-proto --path ../mindmount-proto --features openapi
cargo add metrics metrics-exporter-prometheus
cargo add opentelemetry opentelemetry-otlp tracing-opentelemetry
cargo add opentelemetry_sdk --features rt-tokio
cd ../..
```

In `crates/mindmount-proto/Cargo.toml`, add:

```toml
[features]
openapi = ["dep:utoipa"]
```

If `opentelemetry-otlp`'s defaults don't include an HTTP exporter, add its HTTP feature: `cargo add opentelemetry-otlp --features http-proto,reqwest-client`. Feature names vary by release, so check `cargo info opentelemetry-otlp`.

- [ ] **Step 2: Write the failing test**

`tests/openapi.rs`:

```rust
mod common;

const EXPECTED_PATHS: [&str; 21] = [
    "/v1/files/{path}", "/v1/stat", "/v1/list", "/v1/tenant/settings", "/v1/acl", "/v1/acl/readable-ids",
    "/v1/anchors", "/v1/links", "/v1/move", "/v1/delete-folder", "/v1/edit", "/v1/metadata", "/v1/write-batch",
    "/v1/read-batch", "/v1/lookup", "/v1/glob", "/v1/grep", "/v1/tree", "/v1/changes", "/v1/versions",
    "/v1/restore",
];

#[tokio::test]
async fn openapi_lists_every_operation() {
    let app = common::TestApp::spawn().await;
    let document: serde_json::Value = app.client.get(app.url("/v1/openapi.json")).send().await.unwrap().json().await.unwrap();
    let paths = document["paths"].as_object().unwrap();
    for path in EXPECTED_PATHS {
        assert!(paths.contains_key(path), "missing {path}");
    }
    let operations: usize = paths.values().map(|ops| ops.as_object().unwrap().len()).sum();
    assert_eq!(operations, 29);
}

#[tokio::test]
async fn metrics_count_requests_by_route() {
    let app = common::TestApp::spawn().await;
    app.root().put_text("/m.md", "x").await;
    let body = app.client.get(app.url("/metrics")).send().await.unwrap().text().await.unwrap();
    assert!(body.contains("mindmount_http_requests_total"));
    assert!(body.contains(r#"route="/v1/files/{*path}""#));
}
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test openapi`
Expected: failures (`/v1/openapi.json` and `/metrics` return 404).

- [ ] **Step 4: Derive schemas on the proto types**

Annotate every public struct and enum in `path.rs`, `types.rs`, `error.rs` and `api.rs`:

```rust
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
```

`FsPath` is serialized as a string, so it also gets `#[cfg_attr(feature = "openapi", schema(value_type = String))]`.

- [ ] **Step 5: Annotate the handlers**

Every handler in the table gets a `#[utoipa::path]` attribute. These three cover each shape; annotate the rest the same way, using the method, path, request body and response type from the table and from each handler's signature:

```rust
/// Stream a file's content.
#[utoipa::path(
    get, path = "/v1/files/{path}",
    params(("path" = String, Path, description = "File path without the leading slash, percent-encoded per segment"),
           ("redirect" = Option<String>, Query, description = "`presigned` for a short-lived S3 URL"),
           ("at_change" = Option<i64>, Query, description = "Read a snapshot")),
    responses((status = 200, description = "File content"), (status = 206, description = "Range"),
              (status = 304), (status = 302), (status = 404, body = mindmount_proto::error::ApiError)),
    tag = "files"
)]
pub async fn get_file(/* unchanged */) -> AppResult<Response> { /* unchanged */ }

#[utoipa::path(
    post, path = "/v1/move",
    request_body = mindmount_proto::api::MoveRequest,
    responses((status = 200, body = mindmount_proto::api::MoveResponse), (status = 409, body = mindmount_proto::error::ApiError)),
    tag = "tree"
)]
pub async fn move_handler(/* unchanged */) -> AppResult<Json<MoveResponse>> { /* unchanged */ }

#[utoipa::path(
    get, path = "/v1/changes",
    params(("path" = String, Query), ("recursive" = Option<bool>, Query), ("since" = Option<String>, Query),
           ("until" = Option<String>, Query), ("actor" = Option<String>, Query), ("op" = Option<String>, Query),
           ("cursor" = Option<i64>, Query), ("limit" = Option<usize>, Query)),
    responses((status = 200, body = mindmount_proto::api::ChangesResponse)),
    tag = "history"
)]
pub async fn changes_handler(/* unchanged */) -> AppResult<Json<ChangesResponse>> { /* unchanged */ }
```

Use the tags `files`, `browse`, `admin`, `tree`, `batch`, `search` and `history`, matching the module names. NDJSON endpoints (`read-batch`, `grep`) declare `content_type = "application/x-ndjson"` on their 200 response.

- [ ] **Step 6: Build the document and the telemetry module**

`src/openapi.rs`:

```rust
use utoipa::OpenApi;

use crate::api::{admin, batch, browse, files, history, search, tree_ops};

#[derive(OpenApi)]
#[openapi(
    info(title = "mindmount", description = "Multi-tenant file service for agents"),
    paths(
        files::get_file, files::head_file, files::put_file, files::delete_file_handler,
        browse::stat, browse::list,
        admin::get_settings, admin::put_settings, admin::read_acl, admin::put_acl, admin::delete_acl,
        admin::readable_ids, admin::put_anchor_handler, admin::delete_anchor_handler,
        admin::create_link_handler, admin::delete_link_handler,
        tree_ops::move_handler, tree_ops::delete_folder_handler, tree_ops::edit_handler, tree_ops::metadata_handler,
        batch::write_batch_handler, batch::read_batch_handler, batch::lookup_handler,
        search::glob_handler, search::grep_handler, search::tree_handler,
        history::changes_handler, history::versions_handler, history::restore_handler,
    )
)]
pub struct ApiDoc;

pub async fn openapi_json() -> axum::Json<utoipa::openapi::OpenApi> {
    axum::Json(ApiDoc::openapi())
}
```

`src/telemetry.rs`:

```rust
use std::sync::OnceLock;
use std::time::Instant;

use axum::extract::{MatchedPath, Request};
use axum::middleware::Next;
use axum::response::Response;
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, fmt};

const REQUESTS_TOTAL: &str = "mindmount_http_requests_total";
const REQUEST_DURATION: &str = "mindmount_http_request_duration_seconds";
const DURATION_BUCKETS: [f64; 11] = [0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 10.0];
const OTLP_ENDPOINT_ENV: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";
const SERVICE_NAME: &str = "mindmount";
const UNMATCHED_ROUTE: &str = "unmatched";

static METRICS: OnceLock<PrometheusHandle> = OnceLock::new();

/// Installs the global recorder on first use (once per process, so many test servers can share it).
pub fn metrics_handle() -> &'static PrometheusHandle {
    METRICS.get_or_init(|| {
        PrometheusBuilder::new()
            .set_buckets_for_metric(Matcher::Full(REQUEST_DURATION.into()), &DURATION_BUCKETS)
            .expect("valid buckets")
            .install_recorder()
            .expect("install metrics recorder")
    })
}

/// Must run as a `route_layer`, after routing, so `MatchedPath` is available.
pub async fn track_requests(request: Request, next: Next) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| UNMATCHED_ROUTE.to_owned(), |p| p.as_str().to_owned());
    let method = request.method().to_string();
    let started = Instant::now();
    let response = next.run(request).await;
    let labels = [("method", method), ("route", route), ("status", response.status().as_u16().to_string())];
    metrics::counter!(REQUESTS_TOTAL, &labels).increment(1);
    metrics::histogram!(REQUEST_DURATION, &labels).record(started.elapsed().as_secs_f64());
    response
}

pub async fn render_metrics() -> String {
    metrics_handle().render()
}

/// Console logs always; OTLP traces when `OTEL_EXPORTER_OTLP_ENDPOINT` is set. The caller
/// shuts the returned provider down on exit to flush spans.
pub fn init_tracing() -> anyhow::Result<Option<SdkTracerProvider>> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let registry = tracing_subscriber::registry().with(filter).with(fmt::layer());
    if std::env::var_os(OTLP_ENDPOINT_ENV).is_none() {
        registry.init();
        return Ok(None);
    }
    let exporter = opentelemetry_otlp::SpanExporter::builder().with_http().build()?;
    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(Resource::builder().with_service_name(SERVICE_NAME).build())
        .build();
    registry.with(tracing_opentelemetry::layer().with_tracer(provider.tracer(SERVICE_NAME))).init();
    Ok(Some(provider))
}
```

The OpenTelemetry crates rename builder methods between releases. If these names don't resolve, check `cargo doc -p opentelemetry-otlp` and adjust the 4 lines in `init_tracing`. Its behaviour stays the same.

Add `pub mod openapi;` and `pub mod telemetry;` to `lib.rs`, and add `tracing-subscriber` to the server crate (`cargo add tracing-subscriber --features env-filter`).

In `app.rs`:
- Call `crate::telemetry::metrics_handle();` once in `build_state`.
- Change `router` to:

```rust
pub fn router(state: AppState) -> Router {
    let api = crate::api::routes(&state.config.limits)
        .route("/v1/openapi.json", get(crate::openapi::openapi_json))
        .route_layer(middleware::from_fn(crate::telemetry::track_requests));
    Router::new()
        .route("/health", get(health))
        .route("/metrics", get(crate::telemetry::render_metrics))
        .merge(api)
        .layer(middleware::from_fn(request_id))
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .with_state(state)
}
```

In the CLI `main.rs`, replace the `tracing_subscriber::fmt()…init()` line with:

```rust
    let tracer_provider = mindmount_server::telemetry::init_tracing()?;
```

At the end of `main`, before returning, flush spans:

```rust
    let result = /* the existing match */;
    if let Some(provider) = tracer_provider {
        provider.shutdown()?;
    }
    result
```

- [ ] **Step 7: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test openapi && cargo test`
Expected: 2 openapi/metrics tests pass, and the whole suite passes.

Manual check:
1. From the repo root, run `docker compose -f docker-compose.infra.yaml up -d otel-collector` (OTLP HTTP on port 4318).
2. From `apps/mindmount`, run `OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318 cargo run -p mindmount-cli -- serve --config mindmount.example.toml`.
3. Expected: request spans appear in `docker compose -f docker-compose.infra.yaml logs otel-collector`.

- [ ] **Step 8: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): OpenAPI document, Prometheus metrics, OTLP tracing

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 9: Query-plan tests under row-level security

**Files:**
- Modify: `crates/mindmount-server/src/store/resolver.rs` (add `pub fn chain_sql() -> String`, used by `chain_rows` and `resolve_batch`)
- Modify: `crates/mindmount-server/src/store/files.rs` (add `pub const HAS_DESCENDANTS_SQL`, `pub const READ_CONTENT_SQL`, used by `has_descendants` and `read_inline_content`)
- Modify: `crates/mindmount-server/tests/common/mod.rs` (add `owner_raw`)
- Create: `crates/mindmount-server/tests/query_plans.rs`

**Interfaces:**
- Produces:
  - SQL exposed for tests: `resolver::chain_sql()`, `files::HAS_DESCENDANTS_SQL`, `files::READ_CONTENT_SQL`. Already `pub`: `listing::LIST_CHILDREN_SQL` and `listing::EXISTING_FOLDERS_SQL` (Plan 1), `moves::LINKS_IN_SUBTREE_SQL` and `moves::LINKS_INTO_SUBTREE_SQL` (Plan 2), `history::CHANGES_SQL`, `search::SCOPES_SQL`.
  - `TestApp::owner_raw(sql)`: runs SQL as the owner with no parameters, for `ANALYZE`.
- Rule: running as the RLS role, none of these queries may plan a `Seq Scan` on a `nodes_p*` or `changes_p*` partition. This is the guard for the index rule (spec "Index-usage rules").

- [ ] **Step 1: Expose the SQL**

Replace the inline SQL in `chain_rows` and `resolve_batch` with `chain_sql()`:

```rust
pub fn chain_sql() -> String {
    format!("SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND n.path = ANY($2)")
}
```

In `files.rs`:

```rust
pub const HAS_DESCENDANTS_SQL: &str =
    "SELECT EXISTS (SELECT 1 FROM nodes WHERE tenant_id = $1 AND path > $2 AND path < $3)";
pub const READ_CONTENT_SQL: &str = "SELECT content FROM nodes WHERE tenant_id = $1 AND id = $2";
```

Use them in `has_descendants` and `read_inline_content`. Run `cargo test -p mindmount-server`; behaviour is unchanged.

Add to `TestApp` in `tests/common/mod.rs`:

```rust
    /// Owner SQL without parameters (`ANALYZE`, DDL).
    pub async fn owner_raw(&self, sql: &str) {
        let pool = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
        sqlx::raw_sql(sql).execute(&pool).await.unwrap();
        pool.close().await;
    }
```

- [ ] **Step 2: Write the plan tests**

`tests/query_plans.rs`:

```rust
mod common;

use mindmount_proto::path::FsPath;
use mindmount_server::store::files::{HAS_DESCENDANTS_SQL, READ_CONTENT_SQL};
use mindmount_server::store::history::CHANGES_SQL;
use mindmount_server::store::listing::{EXISTING_FOLDERS_SQL, LIST_CHILDREN_SQL};
use mindmount_server::store::moves::{LINKS_INTO_SUBTREE_SQL, LINKS_IN_SUBTREE_SQL};
use mindmount_server::store::resolver::chain_sql;
use mindmount_server::store::search::SCOPES_SQL;
use common::TestApp;
use serde_json::Value;
use sqlx::postgres::PgArguments;
use sqlx::query::QueryScalar;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

const SEEDED_FILES: i64 = 20_000;
const GUARDED_TABLES: [&str; 2] = ["nodes_p", "changes_p"];

async fn seeded() -> (TestApp, Uuid, Uuid) {
    let app = TestApp::spawn().await;
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content, content_sha256, size_bytes, created_by, modified_by)
         SELECT $1, '/kb/f' || (i / 200) || '/doc' || i || '.md', 'file',
                (SELECT id FROM nodes WHERE tenant_id = $1 AND path = '/'), 'x', '\\x00'::bytea, 1, 's', 's'
         FROM generate_series(1, {SEEDED_FILES}) i"
    ))
    .await;
    app.owner_sql(
        "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id, actor)
         SELECT $1, gen_random_uuid(), n.id, 'create', n.path, n.acl_node_id, 's' FROM nodes n WHERE n.tenant_id = $1",
    )
    .await;
    app.owner_raw("ANALYZE nodes; ANALYZE changes; ANALYZE acl_entries;").await;
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let (root, doc): (Uuid, Uuid) = sqlx::query_as(
        "SELECT (SELECT id FROM nodes WHERE path = '/'), (SELECT id FROM nodes WHERE path = '/kb/f7/doc1500.md')",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    (app, root, doc)
}

fn find_seq_scans(plan: &Value, found: &mut Vec<String>) {
    match plan {
        Value::Object(node) => {
            let relation = node.get("Relation Name").and_then(Value::as_str).unwrap_or("");
            if node.get("Node Type").and_then(Value::as_str) == Some("Seq Scan")
                && GUARDED_TABLES.iter().any(|t| relation.starts_with(t))
            {
                found.push(relation.to_owned());
            }
            node.values().for_each(|v| find_seq_scans(v, found));
        }
        Value::Array(items) => items.iter().for_each(|v| find_seq_scans(v, found)),
        _ => {}
    }
}

type Explain<'q> = QueryScalar<'q, Postgres, Value, PgArguments>;

async fn assert_indexed(tx: &mut Transaction<'static, Postgres>, label: &str, sql: &str, bind: impl for<'q> FnOnce(Explain<'q>) -> Explain<'q>) {
    let explain = format!("EXPLAIN (FORMAT JSON) {sql}");
    let plan: Value = bind(sqlx::query_scalar(&explain)).fetch_one(&mut **tx).await.unwrap();
    let mut scans = Vec::new();
    find_seq_scans(&plan, &mut scans);
    assert!(scans.is_empty(), "{label} plans a Seq Scan on {scans:?}:\n{plan:#}");
}

#[tokio::test]
async fn hot_queries_use_indexes_as_the_rls_role() {
    let (app, root, doc) = seeded().await;
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let folder = FsPath::parse("/kb/f7").unwrap();
    let (lo, hi) = folder.descendant_bounds();
    let chain: Vec<String> = ["/", "/kb", "/kb/f7", "/kb/f7/doc1500.md"].map(String::from).to_vec();
    let readable = Some(vec![root]);

    assert_indexed(&mut tx, "resolve chain", &chain_sql(), |q| q.bind(tenant).bind(chain.clone())).await;
    assert_indexed(&mut tx, "read content", READ_CONTENT_SQL, |q| q.bind(tenant).bind(doc)).await;
    assert_indexed(&mut tx, "has descendants", HAS_DESCENDANTS_SQL, |q| q.bind(tenant).bind(lo.clone()).bind(hi.clone())).await;
    assert_indexed(&mut tx, "list children", LIST_CHILDREN_SQL, |q| {
        q.bind(tenant).bind(lo.clone()).bind(hi.clone()).bind(readable.clone()).bind(folder.child_prefix())
            .bind(202_i64).bind(Option::<String>::None).bind(101_i64)
    })
    .await;
    assert_indexed(&mut tx, "existing folders", EXISTING_FOLDERS_SQL, |q| {
        let (f7_lo, f7_hi) = folder.descendant_bounds();
        q.bind(tenant).bind(vec!["f7".to_owned()]).bind(vec![f7_lo]).bind(vec![f7_hi]).bind(readable.clone())
    })
    .await;
    assert_indexed(&mut tx, "links in subtree", LINKS_IN_SUBTREE_SQL, |q| {
        q.bind(tenant).bind("/kb/f7").bind(lo.clone()).bind(hi.clone())
    })
    .await;
    assert_indexed(&mut tx, "links into subtree", LINKS_INTO_SUBTREE_SQL, |q| {
        q.bind(tenant).bind("/kb/f7").bind(lo.clone()).bind(hi.clone())
    })
    .await;
    for recursive in [false, true] {
        let path = if recursive { "/kb/f7" } else { "/kb/f7/doc1500.md" };
        assert_indexed(&mut tx, "changes", CHANGES_SQL, |q| {
            q.bind(tenant).bind(path).bind(recursive).bind(lo.clone()).bind(hi.clone())
                .bind(Option::<chrono::DateTime<chrono::Utc>>::None).bind(Option::<chrono::DateTime<chrono::Utc>>::None)
                .bind(Option::<String>::None).bind(Option::<String>::None).bind(Option::<i64>::None)
                .bind(readable.clone()).bind(101_i64)
        })
        .await;
    }
    let kb = FsPath::parse("/kb").unwrap();
    let (kb_lo, kb_hi) = kb.descendant_bounds();
    assert_indexed(&mut tx, "search scopes", SCOPES_SQL, |q| {
        q.bind(tenant).bind("/kb").bind("/kb").bind(kb_lo.clone()).bind(kb_hi.clone()).bind(readable.clone()).bind(4_i32).bind(51_i64)
    })
    .await;
}
```

- [ ] **Step 3: Run the test**

Run: `cargo test -p mindmount-server --test query_plans -- --nocapture`
Expected: PASS.

If `changes` with `recursive = true` plans a `Seq Scan`, the four-way `OR` in `CHANGES_SQL` defeated the planner. Rewrite `CHANGES_SQL` as a `UNION` of the `path` branch and the `old_path` branch. Each branch keeps all the other filters and its own `ORDER BY c.id DESC LIMIT $12`. Then apply an outer `ORDER BY id DESC LIMIT $12`, and run Task 4's tests again. Fix any other failing query the same way: make every indexed comparison a parameter or column comparison, per the index rule. Never relax the test.

- [ ] **Step 4: Commit**

```bash
git add apps/mindmount
git commit -m "test(mindmount): EXPLAIN guards for hot queries under row-level security

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 10: Benchmark harness, CI workflow, README

**Files:**
- Create: `crates/mindmount-server/tests/bench.rs` (`#[ignore]`)
- Create: `.github/workflows/mindmount.yml` (repo root)
- Create: `apps/mindmount/README.md`

**Interfaces:**
- Produces:
  - `cargo test -p mindmount-server --test bench -- --ignored --nocapture` prints a p50/p99 table and asserts the spec's targets.
  - CI runs `fmt --check`, `clippy -D warnings`, `test` and `docker build` on pushes that touch `apps/mindmount/**`.
  - The README covers quickstart, auth, configuration, production setup, and concepts.

Spec targets (measured over loopback HTTP, which adds well under 1 ms):

| Operation | Target |
|---|---|
| stat, inline read | p99 < 10 ms |
| list, first page | < 5 ms |
| literal grep over 110k files | < 500 ms |
| 1,000-file `write-batch` | < 300 ms |

- [ ] **Step 1: Write the benchmark**

`tests/bench.rs`:

```rust
mod common;

use std::time::{Duration, Instant};

use mindmount_proto::api::{GrepOutput, GrepRequest, WriteBatchItem, WriteBatchRequest};
use common::{Actor, TestApp, p};
use reqwest::Method;

const SEEDED_FILES: i64 = 110_000;
const POINT_SAMPLES: usize = 200;

fn percentile(samples: &mut [Duration], pct: f64) -> Duration {
    samples.sort();
    samples[((samples.len() as f64 - 1.0) * pct).round() as usize]
}

/// Times `runs` requests. `call` returns `RequestBuilder::send()`'s future as is.
async fn time<F, Fut>(runs: usize, mut call: F) -> Vec<Duration>
where
    F: FnMut(usize) -> Fut,
    Fut: std::future::Future<Output = Result<reqwest::Response, reqwest::Error>>,
{
    let mut samples = Vec::with_capacity(runs);
    for i in 0..runs {
        let started = Instant::now();
        let response = call(i).await.expect("request failed");
        assert!(response.status().is_success(), "{}", response.status());
        response.bytes().await.unwrap();
        samples.push(started.elapsed());
    }
    samples
}

fn doc_path(i: usize) -> String {
    let n = (i * 523) % SEEDED_FILES as usize + 1;
    format!("/kb/companies/c{}/doc{n}.md", n / 5)
}

#[tokio::test]
#[ignore = "benchmark: cargo test -p mindmount-server --test bench -- --ignored --nocapture"]
async fn server_side_targets() {
    let app = TestApp::spawn().await;
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content, content_sha256, size_bytes, created_by, modified_by)
         SELECT $1, '/kb/companies/c' || (i / 5) || '/doc' || i || '.md', 'file',
                (SELECT id FROM nodes WHERE tenant_id = $1 AND path = '/'),
                repeat(md5(i::text) || ' ', 40) || CASE WHEN i % 500 = 0 THEN ' pricing tiers ' ELSE '' END,
                decode(md5(i::text), 'hex'), 1320, 's', 's'
         FROM generate_series(1, {SEEDED_FILES}) i"
    ))
    .await;
    app.owner_raw("ANALYZE nodes;").await;

    let mut stat = time(POINT_SAMPLES, |i| app.root().request(Method::GET, "/v1/stat").query(&[("path", doc_path(i))]).send()).await;
    let mut read = time(POINT_SAMPLES, |i| app.root().request(Method::GET, &Actor::file_url(&doc_path(i))).send()).await;
    let mut list = time(50, |_| {
        app.root().request(Method::GET, "/v1/list").query(&[("path", "/kb/companies"), ("limit", "100")]).send()
    })
    .await;
    let grep = GrepRequest {
        path: p("/kb"),
        pattern: "pricing tiers".into(),
        fixed: true,
        case_insensitive: false,
        include_glob: None,
        output: GrepOutput::Files,
        context_lines: 0,
        limit: Some(1_000),
    };
    let mut grep_runs = time(5, |_| app.root().request(Method::POST, "/v1/grep").json(&grep).send()).await;
    let mut batches = time(3, |round| {
        let items = (0..1_000)
            .map(|i| WriteBatchItem {
                path: p(&format!("/bench/r{round}/f{}/doc{i}.md", i % 50)),
                content: format!("batch doc {i}"),
                media_type: None,
                external_key: None,
                metadata: None,
                if_version: None,
            })
            .collect();
        app.root().request(Method::POST, "/v1/write-batch").json(&WriteBatchRequest { items }).send()
    })
    .await;

    let rows = [
        ("stat", percentile(&mut stat, 0.5), percentile(&mut stat, 0.99)),
        ("inline read", percentile(&mut read, 0.5), percentile(&mut read, 0.99)),
        ("list first page (22k children)", percentile(&mut list, 0.5), percentile(&mut list, 0.99)),
        ("literal grep over 110k", percentile(&mut grep_runs, 0.5), percentile(&mut grep_runs, 0.99)),
        ("write-batch 1000", percentile(&mut batches, 0.5), percentile(&mut batches, 0.99)),
    ];
    println!("{:<34} {:>10} {:>10}", "operation", "p50", "p99");
    for (name, p50, p99) in &rows {
        println!("{name:<34} {:>10.2?} {:>10.2?}", p50, p99);
    }
    assert!(rows[0].2 < Duration::from_millis(10), "stat p99");
    assert!(rows[1].2 < Duration::from_millis(10), "read p99");
    assert!(rows[2].1 < Duration::from_millis(5), "list p50");
    assert!(rows[3].1 < Duration::from_millis(500), "grep p50");
    assert!(rows[4].1 < Duration::from_millis(300), "write-batch p50");
}
```

Run: `cargo test -p mindmount-server --test bench -- --ignored --nocapture`
Expected: the table prints and every assertion passes. If a target fails, `EXPLAIN` the slow query as the RLS role (Task 9's helper) before changing any code.

- [ ] **Step 2: Add the CI workflow**

`.github/workflows/mindmount.yml` (repo root):

```yaml
name: mindmount

on:
  push:
    paths:
      - "apps/mindmount/**"
      - ".github/workflows/mindmount.yml"
    branches-ignore:
      - main

jobs:
  check:
    runs-on: ubuntu-24.04-arm
    defaults:
      run:
        working-directory: apps/mindmount
    steps:
      - uses: actions/checkout@v6

      - uses: dtolnay/rust-toolchain@stable
        with:
          components: rustfmt, clippy

      - uses: Swatinem/rust-cache@v2
        with:
          workspaces: apps/mindmount

      - name: Format
        run: cargo fmt --all --check

      - name: Clippy
        run: cargo clippy --all-targets -- -D warnings

      - name: Test
        run: cargo test

      - name: Docker image
        run: docker build -t mindmount:ci .
```

`cargo test` needs Docker for testcontainers; GitHub's Ubuntu runners have it.

- [ ] **Step 3: Write the README**

`apps/mindmount/README.md`:

````markdown
# mindmount

A multi-tenant file service for AI agents. Files, folders, and links live in Postgres and
S3-compatible storage behind one HTTP API that enforces per-path permissions, keeps an audit
log of every change, and snapshots content where you ask it to.

## Quickstart

```bash
docker compose up -d                       # postgres, s3mock, migrations, mindmount (open mode)
curl -T Cargo.toml localhost:7070/v1/files/docs/cargo.toml
curl localhost:7070/v1/files/docs/cargo.toml
curl 'localhost:7070/v1/list?path=/docs'
```

Open mode (`MINDMOUNT_AUTH_MODE=none`) is for local use only: requests without identity
headers run as root in the `default` tenant.

## Authentication

mindmount stores no users. It trusts JWTs from the issuers you configure:

```toml
[[auth.issuers]]
issuer = "https://app.example.com"
audience = "mindmount"
jwks_url = "https://app.example.com/.well-known/jwks.json"   # or public_key_file = "issuer.pub"
```

Tokens carry `tenant`, `sub`, optional `groups`, `scope` (`fs:read fs:write fs:admin`), and
optional `paths` (prefixes the token is limited to). Allowed algorithms: EdDSA, ES256, RS256.

For development:

```bash
mindmount keys generate --out ./dev-keys
mindmount token mint --key ./dev-keys/issuer.key --tenant demo --sub alice --scope "fs:read fs:write"
```

## Concepts

- **Folders are implicit**: they exist while something is under them.
- **Anchors** are explicit folder rows that carry an ACL, a snapshot policy, or are link targets.
- **ACL**: the nearest carrier (anchor or file) decides; entries name a `user`, `group`, or the
  whole `tenant`. A carrier with no entries is admin-only.
- **Links** (admin-only) point at a file or folder. Access is checked on the target. Search
  follows a link only when it was created with `traverse: true`.
- **History**: every change is in the audit log (`/v1/changes`); content snapshots are kept
  under anchors with `snapshots: true` and pruned by tenant retention settings.

The full API is served at `/v1/openapi.json`.

## Configuration

`mindmount serve --config mindmount.toml`; every key can be overridden with `MINDMOUNT_*` env
vars (`__` separates nested keys, e.g. `MINDMOUNT_BLOBS__BUCKET`). See `mindmount.example.toml`.

## Production setup

1. **Database roles.** Run migrations as an owner role:
   `mindmount migrate --database-url postgres://owner@…`. The migration creates the
   `mindmount_app` group role. Create the server's login role as a member — it must *not* own
   the tables, or row-level security does not apply:

   ```sql
   CREATE ROLE mindmount_server LOGIN PASSWORD '…' IN ROLE mindmount_app;
   ```

2. **Object storage.** S3-compatible bucket; credentials come from the standard AWS chain
   (env vars, IAM role / IRSA). Install the abort-incomplete-uploads lifecycle rule once:
   `mindmount migrate --database-url … --s3-lifecycle --config mindmount.toml`.

3. **Background jobs** (blob sweeps, snapshot retention) run inside `serve`; one instance at a
   time holds the Postgres advisory lock that elects the runner.

4. **Observability.** Prometheus metrics at `/metrics`; set `OTEL_EXPORTER_OTLP_ENDPOINT` to
   export traces.

## Development

```bash
cargo test                                                     # needs Docker (testcontainers)
cargo test -p mindmount-server --test bench -- --ignored --nocapture   # benchmark
```
````

- [ ] **Step 4: Verify and commit**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings && cargo test && docker build -t mindmount:local .`
Expected: all green, and the image builds.

```bash
git add apps/mindmount .github/workflows/mindmount.yml
git commit -m "chore(mindmount): benchmark harness, CI workflow, README

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 11: Tenant-isolation and concurrency suites

**Files:**
- Create: `crates/mindmount-server/tests/isolation.rs`, `crates/mindmount-server/tests/concurrency.rs`
- Modify: `crates/mindmount-server/tests/common/mod.rs`: add `TestApp::as_tenant(&self, tenant: &str) -> Actor`, for root in another tenant. `Actor` gets a `tenant: Option<String>` override, used by `request`.

**Interfaces:**
- Consumes: every endpoint from Plans 1–3, `assert_carrier_invariant`, the dev JWT minting from Plan 1.
- Produces: the spec's "Tenant isolation" and "Concurrency" suites. No production code changes are expected. If a test fails, the bug is in the code under test.

- [ ] **Step 1: Add the cross-tenant actor**

In `tests/common/mod.rs`, give `Actor` a field `tenant: Option<String>`. In `request`, send `self.tenant.as_deref().unwrap_or(&self.app.tenant)` as the tenant header. Initialize the field to `None` in `root()` and `user()`, and add:

```rust
    /// Root in another tenant, for isolation tests.
    pub fn as_tenant(&self, tenant: &str) -> Actor<'_> {
        Actor { app: self, principal: None, groups: None, scope: None, tenant: Some(tenant.to_owned()) }
    }
```

- [ ] **Step 2: Write the isolation suite**

`tests/isolation.rs`:

```rust
mod common;

use mindmount_proto::api::{
    GlobRequest, GlobResponse, LookupRequest, LookupResponse, PutAnchorRequest, ReadableIdsResponse, RestoreRequest,
    VersionsResponse,
};
use mindmount_proto::types::{EntryMeta, ListResponse};
use mindmount_server::auth::dev::{TokenRequest, generate_keypair, mint_token};
use mindmount_server::config::{AuthMode, IssuerConfig};
use common::{Actor, TestApp, link, p};
use reqwest::Method;

#[tokio::test]
async fn another_tenant_reaches_nothing_through_any_endpoint() {
    let app = TestApp::spawn().await;
    let anchor = PutAnchorRequest { path: p("/kept"), snapshots: Some(true) };
    app.root().request(Method::PUT, "/v1/anchors").json(&anchor).send().await.unwrap();
    let file: EntryMeta = app.root().put_text("/kept/secret.md", "tenant A data").await.json().await.unwrap();
    link(&app, "/me/kept", "/kept", true).await;
    let versions: VersionsResponse = app.root().request(Method::GET, "/v1/versions")
        .query(&[("path", "/kept/secret.md")]).send().await.unwrap().json().await.unwrap();
    let change_id = versions.versions[0].change_id;

    let other = app.as_tenant(&format!("other-{}", uuid::Uuid::new_v4()));
    assert_eq!(other.get_file("/kept/secret.md").await.status(), 404);
    assert_eq!(other.get_file("/me/kept/secret.md").await.status(), 404);
    assert_eq!(other.request(Method::GET, "/v1/stat").query(&[("path", "/kept/secret.md")]).send().await.unwrap().status(), 404);
    let listing: ListResponse = other.request(Method::GET, "/v1/list").query(&[("path", "/")]).send().await.unwrap().json().await.unwrap();
    assert!(listing.entries.is_empty());
    let globbed: GlobResponse = other.request(Method::POST, "/v1/glob")
        .json(&GlobRequest { path: p("/"), pattern: "**/*".into(), limit: None }).send().await.unwrap().json().await.unwrap();
    assert!(globbed.paths.is_empty());
    let looked_up: LookupResponse = other.request(Method::POST, "/v1/lookup")
        .json(&LookupRequest { node_ids: Some(vec![file.node_id.unwrap()]), external_keys: None })
        .send().await.unwrap().json().await.unwrap();
    assert!(looked_up.entries.is_empty());
    let history: serde_json::Value = other.request(Method::GET, "/v1/changes")
        .query(&[("path", "/"), ("recursive", "true")]).send().await.unwrap().json().await.unwrap();
    assert!(history["changes"].as_array().unwrap().is_empty());
    let by_node = other.request(Method::GET, "/v1/versions")
        .query(&[("node_id", file.node_id.unwrap().to_string())]).send().await.unwrap();
    assert_eq!(by_node.status(), 404);
    let restore = other.request(Method::POST, "/v1/restore")
        .json(&RestoreRequest { change_id, path: Some(p("/stolen.md")), if_version: None }).send().await.unwrap();
    assert_eq!(restore.status(), 404);
    let snapshot = other.request(Method::GET, &format!("{}?at_change={change_id}", Actor::file_url("/kept/secret.md")))
        .send().await.unwrap();
    assert_eq!(snapshot.status(), 404);
    let ids: ReadableIdsResponse = other.request(Method::GET, "/v1/acl/readable-ids").send().await.unwrap().json().await.unwrap();
    assert!(ids.all, "root of the other tenant: no filter, but scoped to its own tenant by RLS");
    assert_eq!(app.root().get_file("/kept/secret.md").await.text().await.unwrap(), "tenant A data");
}

#[tokio::test]
async fn jwt_tenant_cannot_be_overridden_by_headers() {
    let keys = generate_keypair();
    let key_file = std::env::temp_dir().join(format!("mindmount-{}.pub", uuid::Uuid::new_v4()));
    std::fs::write(&key_file, &keys.public_pem).unwrap();
    let app = TestApp::spawn_with(|config| {
        config.auth.mode = AuthMode::Jwt;
        config.auth.issuers = vec![IssuerConfig {
            issuer: "test".into(),
            audience: "mindmount".into(),
            jwks_url: None,
            public_key_file: Some(key_file.clone()),
            hs256_secret_env: None,
        }];
    })
    .await;
    let token = |tenant: &str| {
        mint_token(&keys.private_pem, &TokenRequest {
            issuer: "test".into(),
            audience: "mindmount".into(),
            tenant: tenant.into(),
            subject: "u".into(),
            groups: vec![],
            scope: "fs:read fs:write".into(),
            paths: None,
            expires_at: chrono::Utc::now().timestamp() + 300,
        })
        .unwrap()
    };
    let a = token("tenant-a");
    let b = token("tenant-b");
    app.client.put(app.url("/v1/files/x.md")).bearer_auth(&a).body("a").send().await.unwrap();
    let sneaky = app.client.get(app.url("/v1/files/x.md")).bearer_auth(&b).header("x-mindmount-tenant", "tenant-a")
        .send().await.unwrap();
    assert_eq!(sneaky.status(), 404);
    let unauthenticated = app.client.get(app.url("/v1/files/x.md")).send().await.unwrap();
    assert_eq!(unauthenticated.status(), 401);
}
```

- [ ] **Step 3: Write the concurrency suite**

`tests/concurrency.rs`:

```rust
mod common;

use mindmount_proto::api::{AclEntry, MoveRequest, PrincipalType, SetAclRequest};
use mindmount_proto::path::FsPath;
use common::{Actor, TestApp, assert_carrier_invariant, link, p};
use futures::future::join_all;
use reqwest::Method;

async fn paths(app: &TestApp) -> Vec<String> {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT path FROM nodes").fetch_all(&mut *tx).await.unwrap()
}

/// Invariant 2: no file has another node beneath it.
async fn assert_no_file_ancestors(app: &TestApp) {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let files: Vec<String> = sqlx::query_scalar("SELECT path FROM nodes WHERE kind = 'file'").fetch_all(&mut *tx).await.unwrap();
    for path in paths(app).await {
        let ancestors = FsPath::parse(&path).unwrap().ancestors();
        assert!(!ancestors.iter().any(|a| files.iter().any(|f| f == a.as_str())), "{path} sits under a file");
    }
}

#[tokio::test]
async fn file_and_folder_creation_race_keeps_invariant_two() {
    let app = TestApp::spawn().await;
    let writes = (0..20).map(|i| {
        let path = if i % 2 == 0 { "/race".to_owned() } else { format!("/race/child{i}.md") };
        let actor = app.root();
        async move { actor.put_text(&path, "x").await.status().as_u16() }
    });
    let statuses = join_all(writes).await;
    assert!(statuses.iter().all(|s| [200, 201, 409].contains(s)), "{statuses:?}");
    assert_no_file_ancestors(&app).await;
}

#[tokio::test]
async fn concurrent_if_match_writes_have_exactly_one_winner() {
    let app = TestApp::spawn().await;
    let etag = app.root().put_text("/c.md", "v0").await.headers()["etag"].to_str().unwrap().to_owned();
    let writes = (0..10).map(|i| {
        let etag = etag.clone();
        let actor = app.root();
        async move {
            actor.request(Method::PUT, &Actor::file_url("/c.md")).header("if-match", etag).body(format!("v{i}"))
                .send().await.unwrap().status().as_u16()
        }
    });
    let statuses = join_all(writes).await;
    assert_eq!(statuses.iter().filter(|s| **s == 200).count(), 1, "{statuses:?}");
    assert_eq!(statuses.iter().filter(|s| **s == 412).count(), 9);
}

#[tokio::test]
async fn writes_during_a_folder_move_end_up_consistent() {
    let app = TestApp::spawn().await;
    app.root().put_text("/src/seed.md", "x").await;
    let mv = async {
        let body = MoveRequest { from: p("/src"), to: p("/dst"), overwrite: false };
        app.root().request(Method::POST, "/v1/move").json(&body).send().await.unwrap().status().as_u16()
    };
    let writes = join_all((0..10).map(|i| {
        let actor = app.root();
        async move { actor.put_text(&format!("/src/w{i}.md"), "x").await.status().as_u16() }
    }));
    let (moved, written) = tokio::join!(mv, writes);
    assert_eq!(moved, 200);
    assert!(written.iter().all(|s| *s == 201));
    let all = paths(&app).await;
    let landed = all.iter().filter(|p| p.starts_with("/src/") || p.starts_with("/dst/")).count();
    assert_eq!(landed, 11, "every file exists exactly once, before or after the move: {all:?}");
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn writes_through_a_link_while_its_target_moves_follow_the_target() {
    let app = TestApp::spawn().await;
    app.root().put_text("/conv/c/seed.md", "x").await;
    link(&app, "/me/c", "/conv/c", true).await;
    let mv = async {
        let body = MoveRequest { from: p("/conv/c"), to: p("/archive/c"), overwrite: false };
        app.root().request(Method::POST, "/v1/move").json(&body).send().await.unwrap().status().as_u16()
    };
    let writes = join_all((0..10).map(|i| {
        let actor = app.root();
        async move { actor.put_text(&format!("/me/c/x{i}.md"), "x").await.status().as_u16() }
    }));
    let (moved, written) = tokio::join!(mv, writes);
    assert_eq!(moved, 200);
    assert!(written.iter().all(|s| *s == 201));
    let all = paths(&app).await;
    assert!(!all.iter().any(|p| p.starts_with("/conv/c/")), "nothing left at the old target: {all:?}");
    assert_eq!(all.iter().filter(|p| p.starts_with("/archive/c/x")).count(), 10);
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn acl_changes_during_writes_keep_invariant_six() {
    let app = TestApp::spawn().await;
    app.root().put_text("/team/seed.md", "x").await;
    let acl = async {
        let body = SetAclRequest {
            path: p("/team"),
            entries: vec![AclEntry { principal_type: PrincipalType::User, principal_id: "bob".into(), can_read: true, can_write: true }],
        };
        app.root().request(Method::PUT, "/v1/acl").json(&body).send().await.unwrap().status().as_u16()
    };
    let writes = join_all((0..10).map(|i| {
        let actor = app.root();
        async move { actor.put_text(&format!("/team/f{i}.md"), "x").await.status().as_u16() }
    }));
    let (set, _) = tokio::join!(acl, writes);
    assert_eq!(set, 200);
    assert_carrier_invariant(&app).await;
    assert_eq!(app.user("alice").get_file("/team/f0.md").await.status(), 404);
}
```

- [ ] **Step 4: Run the suites**

Run: `cargo test -p mindmount-server --test isolation --test concurrency`
Expected: 2 + 5 tests pass. Run the concurrency suite several times (`for i in 1 2 3 4 5; do cargo test -p mindmount-server --test concurrency || break; done`); it must never flake.

- [ ] **Step 5: Commit**

```bash
git add apps/mindmount
git commit -m "test(mindmount): tenant isolation and concurrency suites

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

## Plan 3 Done When

- `cargo test` is green: Plans 1–3 suites, query-plan guards, and openapi/metrics tests.
- The benchmark meets every spec target.
- `/v1/openapi.json` lists all 29 operations.
- CI passes on the branch.
- Every row of the spec's API tables is implemented and tested, and every spec testing suite exists: tenant isolation, ACL matrix, ACL changes, links, concurrency, streaming, blob lifecycle, batch writes, audit and snapshots, history access, query plans.

