# agent-fs Server, Plan 3 of 3: Search, History, and Operations — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Finish `agent-fs` v1:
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

**Spec:** `docs/superpowers/specs/2026-10-23-agent-fs-server-design.md`

**Prerequisites:** Plans 1 and 2 are complete. This plan uses:
- `resolve`, `resolve_and_lock`, `check`, `check_cached`, `PermCache`, `carrier_perm`, `paths_allow`, `readable_carrier_ids`;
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
crates/agent-fs-proto/src/api.rs          # + search, tree, history, restore types
crates/agent-fs-client/                   # new crate: async client over the HTTP API
crates/agent-fs-server/src/
├── config.rs                             # + JobsConfig, search limits
├── store/
│   ├── search.rs                         # scopes, glob, grep
│   ├── tree.rs                           # tree walk
│   └── history.rs                        # changes, versions, snapshot reads, restore
├── jobs.rs                               # leader lock, blob sweeps, snapshot retention
├── telemetry.rs                          # metrics middleware + /metrics, OTel init
├── openapi.rs                            # utoipa document
└── api/{search.rs, history.rs}
crates/agent-fs-server/tests/
├── search.rs  tree.rs  history.rs  jobs.rs  client.rs  openapi.rs
├── query_plans.rs                        # EXPLAIN as the RLS role
└── bench.rs                              # #[ignore] benchmark harness
crates/agent-fs-cli/src/{main.rs, commands.rs, lifecycle.rs}
migrations/0003_blob_reference_indexes.sql
.github/workflows/agent-fs.yml            # repo root
apps/agent-fs/README.md
```

---

### Task 1: Search scopes through links, and `glob`

**Files:**
- Modify: `crates/agent-fs-proto/src/api.rs` (add `TruncatedReason`, `GlobRequest`, `GlobResponse`)
- Modify: `crates/agent-fs-server/src/config.rs` (add search limits to `Limits`)
- Create: `crates/agent-fs-server/src/store/search.rs`; modify `src/store/mod.rs`
- Create: `crates/agent-fs-server/src/api/search.rs`; modify `src/api/mod.rs`
- Create: `crates/agent-fs-server/tests/search.rs`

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
    - `open_search_root(conn, tenant, caller, path, max_hops) -> AppResult<SearchRoot>`: resolve the path with links followed, then check read on it, or accept it when something readable is under it.
    - `load_scopes(conn, tenant, caller, root: &SearchRoot, limits: &Limits) -> AppResult<(Vec<Scope>, bool /*truncated*/)>`
    - `literal_prefix(pattern: &str) -> Vec<String>`: the leading glob segments that contain no `*?[{`.
    - `glob(state, tenant, caller, request: &GlobRequest) -> AppResult<GlobResponse>`
    - `SCOPES_SQL`: a `pub const` (Task 9 runs `EXPLAIN` on it).
  - Route `POST /v1/glob` (`fs:read`).
- Rules:
  - The pattern is relative to `path`. It uses `globset` with `literal_separator(true)`, so `*` doesn't cross `/` and `**` does.
  - Results are virtual paths, sorted, and capped.
  - Only files are matched; file links are listed but never searched.
  - A pattern of the form `**/<name>` with no glob characters in `<name>` uses the `(tenant_id, name, path)` index.

- [ ] **Step 1: Add dependencies**

```bash
cd crates/agent-fs-server && cargo add globset && cd ../..
```

- [ ] **Step 2: Write the failing tests**

`tests/search.rs`:

```rust
mod common;

use agent_fs_proto::api::{AclEntry, CreateLinkRequest, GlobRequest, GlobResponse, PrincipalType, SetAclRequest};
use agent_fs_proto::path::FsPath;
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
    assert_eq!(found.truncated_reason, Some(agent_fs_proto::api::TruncatedReason::Limit));
}
```

In `link_cycles_terminate`, the scope query visits `/a`, then `/b` (as `/a/to-b`). The next step would revisit `/a`. Postgres still emits that row, but with `is_cycle = true`, and `WHERE NOT is_cycle` drops it. The walk ends with two scopes.

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p agent-fs-server --test search`
Expected: compile errors (`GlobRequest` missing).

- [ ] **Step 4: Add the proto types and limits**

Append to `crates/agent-fs-proto/src/api.rs`:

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

use agent_fs_proto::api::{GlobRequest, GlobResponse, TruncatedReason};
use agent_fs_proto::error::ErrorCode;
use agent_fs_proto::path::FsPath;
use globset::{GlobBuilder, GlobMatcher};
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{Need, check, paths_allow, readable_carrier_ids};
use super::listing::has_readable_descendant;
use super::resolver::{FollowFinal, Resolved, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::config::Limits;
use crate::error::{AppError, AppResult};

const GLOB_CHARS: &[char] = &['*', '?', '[', '{'];
const SCAN_PAGE: i64 = 1_000;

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

pub async fn open_search_root(conn: &mut PgConnection, tenant: Uuid, caller: &Caller, path: &FsPath, max_hops: u8) -> AppResult<SearchRoot> {
    let resolved = resolve(conn, tenant, path, FollowFinal::Yes, max_hops).await?;
    if resolved.node.as_ref().is_some_and(|n| n.kind == "file") {
        return Err(AppError::not_a_directory(path));
    }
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

pub async fn load_scopes(conn: &mut PgConnection, tenant: Uuid, caller: &Caller, root: &SearchRoot, limits: &Limits) -> AppResult<(Vec<Scope>, bool)> {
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

    let mut tx = state.db.tenant_tx(tenant).await?;
    let root = open_search_root(&mut tx, tenant, caller, &request.path, limits.max_link_hops).await?;
    let (scopes, scopes_truncated) = load_scopes(&mut tx, tenant, caller, &root, limits).await?;
    let mut matches: Vec<FsPath> = Vec::new();
    let mut reason = scopes_truncated.then_some(TruncatedReason::Scopes);

    for scope in &scopes {
        let base = relative_base(scope, &root.resolved.requested);
        let Some((lo, hi)) = narrowed_bounds(scope, &base, &literal) else { continue };
        let mut scope_matches = 0;
        let mut after = lo;
        'pages: loop {
            if Instant::now() > deadline {
                reason = Some(TruncatedReason::Time);
                break;
            }
            let page: Vec<String> = match basename_only(&request.pattern) {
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
            .await?;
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
    tx.commit().await?;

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

`FsPath` needs one more helper. Add to `crates/agent-fs-proto/src/path.rs`:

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
use agent_fs_proto::api::{GlobRequest, GlobResponse};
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

Run: `cargo test -p agent-fs-server --test search && cargo test -p agent-fs-proto`
Expected: 4 search tests pass; proto tests still pass.

- [ ] **Step 8: Commit**

```bash
git add apps/agent-fs
git commit -m "feat(agent-fs): link-aware search scopes and glob

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 2: `grep`

**Files:**
- Modify: `crates/agent-fs-proto/src/api.rs` (add `GrepOutput`, `GrepRequest`, `GrepLine`)
- Modify: `crates/agent-fs-server/src/config.rs` (add grep limits)
- Modify: `crates/agent-fs-server/src/store/search.rs` (add `required_literals`, `grep`)
- Modify: `src/api/search.rs`, `src/api/mod.rs`
- Modify: `crates/agent-fs-server/tests/search.rs` (append tests)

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
  - Without a pre-filter, the scan stops after `grep_max_scan_bytes` with `truncated_reason = bytes`.
  - `include_glob` matches the file name, or the path relative to the search root when the glob contains `/`.

- [ ] **Step 1: Add dependencies**

```bash
cd crates/agent-fs-server && cargo add regex regex-syntax && cd ../..
```

- [ ] **Step 2: Write the failing tests**

Unit tests at the bottom of `src/store/search.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::required_literals;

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
use agent_fs_proto::api::{GrepLine, GrepOutput, GrepRequest, TruncatedReason};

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
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p agent-fs-server --lib search && cargo test -p agent-fs-server --test search`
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

use agent_fs_proto::api::{GrepLine, GrepOutput, GrepRequest};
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

/// Matching lines with up to `context` lines around them; context lines are flagged and
/// never repeated.
fn line_hits(content: &str, regex: &Regex, context: usize) -> Vec<(u64, String, bool)> {
    let lines: Vec<&str> = content.lines().collect();
    let matched: Vec<usize> = lines.iter().enumerate().filter(|(_, l)| regex.is_match(l)).map(|(i, _)| i).collect();
    let mut emitted = BTreeSet::new();
    let mut hits = Vec::new();
    for &index in &matched {
        let start = index.saturating_sub(context);
        let end = (index + context).min(lines.len().saturating_sub(1));
        for i in start..=end {
            if emitted.insert(i) {
                hits.push((i as u64 + 1, lines[i].to_owned(), !matched.contains(&i)));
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

    let mut tx = state.db.tenant_tx(tenant).await?;
    let root = open_search_root(&mut tx, tenant, caller, &request.path, limits.max_link_hops).await?;
    let (scopes, scopes_truncated) = load_scopes(&mut tx, tenant, caller, &root, limits).await?;
    let mut run = GrepState {
        lines: Vec::new(),
        hits: 0,
        files_scanned: 0,
        skipped_blob_files: 0,
        bytes_scanned: 0,
        reason: scopes_truncated.then_some(TruncatedReason::Scopes),
    };

    'scopes: for scope in &scopes {
        let base = relative_base(scope, &root.resolved.requested);
        run.skipped_blob_files += sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM nodes WHERE tenant_id = $1 AND path > $2 AND path < $3
               AND kind = 'file' AND blob_sha256 IS NOT NULL AND ($4::uuid[] IS NULL OR acl_node_id = ANY($4))",
        )
        .bind(tenant)
        .bind(&scope.lo)
        .bind(&scope.hi)
        .bind(root.readable.as_deref())
        .fetch_one(&mut *tx)
        .await? as u64;

        let mut after = scope.lo.clone();
        loop {
            if Instant::now() > deadline {
                run.reason = Some(TruncatedReason::Time);
                break 'scopes;
            }
            let page: Vec<(String, String)> = sqlx::query_as(
                "SELECT path, content FROM nodes
                 WHERE tenant_id = $1 AND path > $2 AND path < $3 AND kind = 'file' AND content IS NOT NULL
                   AND ($4::uuid[] IS NULL OR acl_node_id = ANY($4))
                   AND ($5::text[] IS NULL OR EXISTS (
                        SELECT 1 FROM unnest($5::text[]) AS lit
                        WHERE strpos(CASE WHEN $6 THEN lower(content) ELSE content END, lit) > 0))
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
            .await?;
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
    tx.commit().await?;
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
            for (line_number, line, is_context) in line_hits(content, regex, context) {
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

The limit check runs before a hit is added. So `limit = 3` emits 3 matches, and the 4th sets `truncated_reason = limit`. That is what the truncation test expects.

- [ ] **Step 6: Add the handler and route**

Append to `src/api/search.rs`:

```rust
use agent_fs_proto::api::GrepRequest;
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

Run: `cargo test -p agent-fs-server --lib search && cargo test -p agent-fs-server --test search --test batch`
Expected: the 2 unit tests, 8 search tests, and the batch tests pass.

- [ ] **Step 8: Commit**

```bash
git add apps/agent-fs
git commit -m "feat(agent-fs): grep with literal pre-filter in SQL and exact Rust regex matching

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 3: `tree`

**Files:**
- Modify: `crates/agent-fs-proto/src/api.rs` (add `TreeEntry`, `TreeResponse`)
- Modify: `crates/agent-fs-server/src/config.rs` (add tree limits)
- Create: `crates/agent-fs-server/src/store/tree.rs`; modify `src/store/mod.rs`
- Modify: `src/api/search.rs`, `src/api/mod.rs`
- Create: `crates/agent-fs-server/tests/tree.rs`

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
  - It descends into a link only when `traverse = true`, the target is a readable folder inside `paths`, and the target hasn't been visited yet (cycle guard).
  - Non-traversable links appear as leaves with `link_target`.
  - `depth = 1` means direct children only.

- [ ] **Step 1: Move the shared search helpers into `common`**

Move `p`, `link` and `restrict` from `tests/search.rs` into `tests/common/mod.rs` as `pub` functions, along with the `CreateLinkRequest`, `SetAclRequest`, `AclEntry` and `PrincipalType` imports they need. In `tests/search.rs`, replace their definitions with `use common::{link, p, restrict};`. Run `cargo test -p agent-fs-server --test search`; it must still pass.

- [ ] **Step 2: Write the failing tests**

`tests/tree.rs`:

```rust
mod common;

use agent_fs_proto::api::{TreeResponse, TruncatedReason};
use agent_fs_proto::types::NodeKind;
use common::{Actor, TestApp, link, restrict};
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
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p agent-fs-server --test tree`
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

use agent_fs_proto::api::{TreeEntry, TreeResponse, TruncatedReason};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::NodeKind;
use uuid::Uuid;

use super::access::paths_allow;
use super::listing::list_children;
use super::node::{NODE_COLUMNS, NODE_FROM, NodeRow};
use super::search::open_search_root;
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
    let mut tx = state.db.tenant_tx(tenant).await?;
    let root = open_search_root(&mut tx, tenant, caller, path, state.config.limits.max_link_hops).await?;
    let readable = root.readable.clone();
    let is_readable = |carrier: &Uuid| readable.as_ref().is_none_or(|ids| ids.contains(carrier));

    let mut entries = Vec::new();
    let mut more = Vec::new();
    let mut reason = None;
    let mut visited: HashSet<String> = HashSet::from([root.resolved.physical.as_str().to_owned()]);
    let mut queue = VecDeque::from([Folder { physical: root.resolved.physical.clone(), shown: path.clone(), level: 1 }]);

    'walk: while let Some(folder) = queue.pop_front() {
        let mut children = list_children(&mut tx, tenant, &folder.physical, readable.as_deref(), None, per_dir).await?;
        if children.len() > per_dir {
            more.push(folder.shown.clone());
            children.truncate(per_dir);
        }
        let explicit: Vec<String> = children
            .iter()
            .filter(|c| c.explicit_kind.is_some())
            .map(|c| format!("{}{}", folder.physical.child_prefix(), c.name))
            .collect();
        let rows: HashMap<String, NodeRow> = sqlx::query_as::<_, NodeRow>(&format!(
            "SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND n.path = ANY($2)"
        ))
        .bind(tenant)
        .bind(&explicit)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|r| (r.fs_path().name().to_owned(), r))
        .collect();
        let target_ids: Vec<Uuid> = rows.values().filter_map(|r| r.target_id).collect();
        let targets: HashMap<Uuid, LinkTarget> = sqlx::query_as::<_, LinkTarget>(
            "SELECT id, path, kind, acl_node_id FROM nodes WHERE tenant_id = $1 AND id = ANY($2)",
        )
        .bind(tenant)
        .bind(&target_ids)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|t| (t.id, t))
        .collect();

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
                    entries.push(entry(NodeKind::Link, false, Some(target_path.clone()), None));
                    let traversable = row.traverse == Some(true) && target.kind == "dir";
                    if traversable && descend && paths_allow(caller, &[&target_path]) && visited.insert(target.path.clone()) {
                        queue.push_back(Folder { physical: target_path, shown: shown.clone(), level: folder.level + 1 });
                    }
                }
            }
        }
    }
    tx.commit().await?;
    Ok(TreeResponse { entries, more, complete: reason.is_none(), truncated_reason: reason })
}
```

Add `pub mod tree;` to `store/mod.rs`.

- [ ] **Step 6: Add the handler and route**

Append to `src/api/search.rs`:

```rust
use agent_fs_proto::api::TreeResponse;
use agent_fs_proto::path::FsPath;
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

Run: `cargo test -p agent-fs-server --test tree --test search`
Expected: 2 tree tests and 8 search tests pass.

- [ ] **Step 8: Commit**

```bash
git add apps/agent-fs
git commit -m "feat(agent-fs): breadth-first tree with per-folder caps and traversable links

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4: The change log (`GET /v1/changes`) with history access rules

**Files:**
- Modify: `crates/agent-fs-proto/src/api.rs` (add `ChangeEntry`, `ChangesResponse`)
- Create: `crates/agent-fs-server/src/store/history.rs`; modify `src/store/mod.rs`
- Create: `crates/agent-fs-server/src/api/history.rs`; modify `src/api/mod.rs`
- Create: `crates/agent-fs-server/tests/history.rs`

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
  - Move rows are visible when either side is readable. The unreadable side is redacted (`path` or `old_path` is `null`, `redacted: true`).
  - `acl` and `policy` rows are visible to `fs:admin` only.
  - A row whose recorded carrier no longer exists has no readable entries, so it is admin only.
- Paths in the log are physical paths: history is stored where the data lived.

- [ ] **Step 1: Write the failing tests**

`tests/history.rs`:

```rust
mod common;

use agent_fs_proto::api::{AclEntry, ChangesResponse, EditRequest, MoveRequest, PrincipalType, SetAclRequest};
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

Run: `cargo test -p agent-fs-server --test history`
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
use agent_fs_proto::api::{ChangeEntry, ChangesResponse};
use agent_fs_proto::path::FsPath;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::access::{paths_allow, readable_carrier_ids};
use super::resolver::{FollowFinal, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

/// `$11` is the caller's readable carriers (`NULL` = admin). A row is visible when its
/// recorded carrier (or, for moves, either recorded carrier) is readable AND the node's
/// current carrier is readable when the node still exists.
pub const CHANGES_SQL: &str = r#"
SELECT c.id, c.operation_id, c.node_id, c.op, c.path, c.old_path, c.acl_node_id, c.old_acl_node_id,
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
        AND (c.acl_node_id = ANY($11) OR (c.op = 'move' AND c.old_acl_node_id = ANY($11)))
        AND (n.id IS NULL OR n.acl_node_id = ANY($11))))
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
    content_sha256: Option<Vec<u8>>,
    size_bytes: Option<i64>,
    actor: String,
    context: Option<serde_json::Value>,
    created_at: DateTime<Utc>,
    has_snapshot: bool,
}

pub async fn list_changes(state: &AppState, tenant: Uuid, caller: &Caller, filter: &ChangesFilter) -> AppResult<ChangesResponse> {
    caller.require_read()?;
    let mut tx = state.db.tenant_tx(tenant).await?;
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
    tx.commit().await?;

    let has_more = rows.len() > filter.limit;
    let can_read = |carrier: Uuid| readable.as_ref().is_none_or(|ids| ids.contains(&carrier));
    let mut changes = Vec::new();
    for row in rows.into_iter().take(filter.limit) {
        let path = FsPath::parse(&row.path).ok();
        let old_path = row.old_path.as_deref().and_then(|p| FsPath::parse(p).ok());
        let show_path = can_read(row.acl_node_id) && path.as_ref().is_some_and(|p| paths_allow(caller, &[p]));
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
use agent_fs_proto::api::ChangesResponse;
use agent_fs_proto::path::FsPath;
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

Run: `cargo test -p agent-fs-server --test history`
Expected: 4 tests pass.

- [ ] **Step 7: Commit**

```bash
git add apps/agent-fs
git commit -m "feat(agent-fs): change log with history access rules and move redaction

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

<!-- CONTINUE -->
