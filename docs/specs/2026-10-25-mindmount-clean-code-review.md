# mindmount: clean-code review

Branch `worktree-mindmount` at `cc09117c`.

This is a read-only review of about 41k lines across six crates, with one reviewer per area. I checked the headline claims against the code: the retry-loop count, the string comparisons, the client timeouts, the dead `redacted` field and the mislabelled log entry.

## Themes across crates

1. **Domain values stored as strings.** Node kind and change op are plain `String`s in proto, the server's storage layer (about 30 places), the API handlers and the CLI.
   - Fix: move `ChangeOp` and `NodeKind` into proto, with `sqlx::Type` and serde.
2. **The wire contract is not defined once.** Header names, routes and the query structs (`ListQuery`, `StatQuery`, `ChangesQuery`) are defined separately in the client, the server and the tests.
   - Fix: define them once in `mindmount-proto`.
3. **The same steps are copy-pasted instead of shared.**
   - Server storage: the resolve-lock-retry loop is copied 13 times. Fix: one `with_locked_retry` helper (template method).
   - Server API: about 25 handlers repeat the same opening steps. Fix: axum extractors.
   - Mount core: `log_failure(label, path, errno_for(e, Op), ..)` is repeated about 10 times. Fix: one `remote_failure(Op, path, err)`.
   - Mount adapter: 14 handlers repeat spawn → call core → reply. Fix: one `Respond<T>` helper.
   - Mount core: "this mount changed X" bookkeeping is ordered by hand in 4 operations. Fix: one `apply_own_change`.
4. **Oversized modules and structs.**
   - Server: `store/files.rs` and `store/batch.rs` have become dumping grounds for shared helpers.
   - Mount: `core::Inner` has 22 fields, with about 200 lines of prefetch inside it.
   - Client: `lib.rs` is one 957-line file.
5. **Rules enforced only by comments:**
   - "caller holds InodeLock";
   - "record_meta only with fresh server answer";
   - "call publish_size after mutating buffer".

   Fix: encode them as proof-token parameters, or as private fields changed only through methods named for what they do.
6. **Bool and `Option` parameters** whose meaning is unclear at the call site, in every crate: `is_append`, `subtree: bool`, `overwrite`, an `Option<bool>` snapshot policy.
   - Fix: two-variant enums.
7. **Duplicated test helpers.** The server's `tests/common` re-implements testkit (`spawn_with`, `link`/`set_acl`, header building), and the `p()` helper exists three times.

## Problems that affect behaviour, found along the way

- **Client:** `edit`, `glob`, `grep`, `changes` and `write_batch` are built with `request()` instead of `metadata_request()`. They have only a connect timeout and no request timeout, so a hung server hangs the caller. Fixing client H2 also fixes this.
- **Mount:** `core/read.rs:229` logs the label `"read"` with `Op::Lookup`. The label strings and the `Op` enum have already drifted apart.
- **Server:** in `store/edit.rs:206`, one copy of the retry loop has lost its operation name, a drift between the 13 copies.
- **CLI:** `grep -l -c` silently prefers count, and `put` prints "version 0" when the version is missing.

## Suggested order (highest payoff first)

1. **proto:** typed `NodeKind`/`ChangeOp`, and shared header, route and query constants. This unblocks steps 2–4.
2. **Server storage:** `with_locked_retry` and an `Access` context struct; split `files.rs` and `batch.rs`.
3. **Server API:** extractors (`Tenant`, `Mutation`, `QueryPath`), one read pipeline, and one shared path for put and append.
4. **Client:** a single send path with `Call { retry, deadline }`, and a module split (auth, transport, write, error, endpoints).
5. **Mount core:**
   - `remote_failure` and `apply_own_change`;
   - extract a `SubtreePrefetcher`;
   - a lifecycle enum for `WriteState`;
   - an `InodeGuard` proof parameter.
6. **Mount edges:** a `respond` helper in the adapter, a straight-line `shut_down` in the runner, and one table of request kinds in `remote.rs`.
7. **Tests:** build `tests/common` on testkit, and share the status and editor helpers in mount-e2e.

---

# Clean-code review: mindmount-proto, mindmount-cli, mindmount-testkit, mount-e2e

Scope: `apps/mindmount/crates/{mindmount-proto,mindmount-cli,mindmount-testkit}`, plus
`mindmount-server/tests/common/mod.rs`, `mindmount-mount/tests/common/`, and `docker/mount-e2e/`.
Read-only review; paths below are relative to `apps/mindmount/`.

---

## 1. mindmount-proto

**Overall:** A small, well-documented crate. `FsPath` is a strong newtype with good tests and
clear error variants. The weak spots are stringly-typed wire fields where an enum already exists
on the server, the same "completeness" state duplicated in four response types, and wire constants
(header names) that live in the client and server instead of in this shared crate.

### High

**P1. `ChangeEntry.op` and `VersionEntry.op` are `String`, but the server has the enum**
`crates/mindmount-proto/src/api.rs:365`, `:392`; enum at `crates/mindmount-server/src/store/audit.rs:9`.
Clients (e.g. CLI `log`) get an untyped string while the server owns a closed `ChangeOp` set
with `as_str()`. Integrators have to guess the vocabulary.
*Refactor:* move `ChangeOp` into `mindmount-proto::api` with `#[serde(rename_all = "snake_case")]`
(+ `ToSchema`), use it in `ChangeEntry`/`VersionEntry`, and keep `as_str()` for SQL binds in the
server. The history filter `op: Option<String>` (`server/src/api/history.rs:27`) can become
`Option<ChangeOp>` too, giving a 400 on typos for free.

**P2. Redundant state: `complete` + `truncated_reason` everywhere**
`api.rs:268-270` (GlobResponse), `:304-305` (TreeResponse), `:348-350` (GrepLine::Summary);
`ReadBatchSummary` (`:216-221`) has `complete` without a reason. The server derives one from the
other (`server/src/store/tree.rs:134`, `store/search.rs:495`: `complete: reason.is_none()`), so
the two can disagree on the wire only by bug.
*Refactor:* introduce one shared `Completion { complete: bool, truncated_reason: Option<TruncatedReason> }`
built only through `Completion::from_reason(Option<TruncatedReason>)` and `#[serde(flatten)]` it
into the four types (wire format unchanged). Add a `TruncatedReason::Bytes`/`Limit` reason to
`ReadBatchSummary` for consistency.

**P3. Wire header names are not in the wire crate**
`TENANT_HEADER`, `PRINCIPAL_HEADER`, `GROUPS_HEADER`, `SCOPE_HEADER`, `IDEMPOTENCY_KEY_HEADER`
are defined twice: `crates/mindmount-client/src/lib.rs:26-31` and
`crates/mindmount-server/src/auth/open.rs:7-10` / `server/src/api/idempotency.rs:18`; the testkit
and server test helpers hard-code the literals again (`testkit/src/lib.rs:201`,
`server/tests/common/mod.rs:304-312`), and `x-mindmount-context`/`-metadata`/`-external-key` are
only literals in utoipa attributes.
*Refactor:* add `mindmount-proto/src/headers.rs` with every `x-mindmount-*` / `idempotency-key`
constant; client, server, testkit and tests import from there.

### Medium

**P4. Mutually exclusive request fields modelled as independent `Option`s**
`ReadBatchRequest` (`api.rs:184-201`, doc comment "Exactly one of `paths` and `prefix`"; `cursor`
and `include_links_and_anchors` are "Prefix mode" only) and `LookupRequest` (`:234-237`).
The invariant lives in prose and is re-checked by the server; the client had to invent its own
typed `ReadBatchPrefixRequest` (`client/src/lib.rs:200`) to get a usable shape.
*Refactor:* `enum ReadBatchSelection { Paths { paths }, Prefix { prefix, cursor, include_links_and_anchors } }`
flattened into the request (`#[serde(flatten, untagged)]` keeps today's JSON), so illegal
combinations don't deserialize. Then the client type collapses into the proto one.

**P5. ETag is a stringly-typed value with free functions**
`types.rs:30` (`etag: Option<String>`), `types.rs:77-85` (`fn etag`, `fn parse_etag`),
`api.rs:134` (`target_if_match: Option<String>`). Every consumer (`server/src/api/headers.rs:118`,
`tree_ops.rs:32`, `mount/src/core/read.rs:246`, `core/write.rs:313`) re-parses the string.
*Refactor:* `pub struct ETag { node_id: Uuid, version: i64 }` with `Display`, `FromStr`, and
serde via string; use it in `EntryMeta.etag` and `MoveRequest.target_if_match`.

**P6. `PrincipalType::as_str` / `from_stored` duplicate the serde mapping and name a DB concern**
`api.rs:48-65`. The strings repeat `rename_all = "snake_case"`, and `from_stored` (used only by
`server/src/store/acl.rs:234`) is persistence vocabulary in the wire crate. `NodeKind` has the
opposite gap: no `as_str`, so the CLI (`cli/src/commands.rs:114-118`) and server
(`server/src/store/node.rs:41`, `store/files.rs:231` comparing `node.kind == "file"`) hand-map it.
*Refactor:* give both enums the same small API — `as_str()` + `impl FromStr` (or `strum`
`AsRefStr`/`EnumString`) — and drop `from_stored`. The server's `node.kind == "file"` comparisons
can then use the enum.

**P7. `EntryMeta::implicit_dir` hand-lists 15 `None`s**
`types.rs:45-67`. Every new optional field must be added here and wherever else an `EntryMeta`
is built.
*Refactor:* make the optional part a `Default`-able struct or give `EntryMeta` a private
`fn bare(path, kind, can_write)` that uses `..Default`-style construction (e.g. derive `Default`
on a helper `EntryDetails` that holds the optional fields and `#[serde(flatten)]` it).

### Low

**P8. `ApiError.redacted: Option<bool>` is a tri-state for a two-state fact**
`error.rs:33-34` (and mirrored in `server/src/error.rs:22`). Only `Some(true)` carries meaning.
*Refactor:* `#[serde(default, skip_serializing_if = "std::ops::Not::not")] redacted: bool`.

**P9. Inconsistent fallible APIs on `FsPath`**
`path.rs:154` `join` returns `Result<_, PathError>`, `:200` `join_relative` returns `Option`
(discarding the reason). `from_url_tail` reports an encoded `/` as `BadEncoding` (`:94-95`) although
`SlashInSegment` exists. `ancestors()` allocates a `Vec` and reverses it (`:137-146`).
*Refactor:* return `Result` from `join_relative`; use `SlashInSegment` for `%2F`; consider an
iterator for ancestors. Also add `impl FromStr for FsPath` (see C3).

**P10. `descendant_bounds` is a SQL range-scan helper on the wire type**
`path.rs:172-179`. It is used only by server store code (`server/src/store/listing.rs`, `files.rs`,
`moves.rs`, `subtree.rs`). Acceptable as a path property, but it couples proto to the server's
byte-order index strategy. *Refactor (optional):* move to a server-side extension trait
(`trait FsPathSqlExt`).

---

## 2. mindmount-cli

**Overall:** Short and readable; subcommands are thin wrappers and tests cover the tricky clap
interactions. Main debts: `run()` in `main.rs` mixes dispatch with inline business logic for
three commands, path arguments are parsed late from `String`, open-mode `Auth` construction is
copy-pasted, and some flag combinations are silently resolved instead of rejected.

### High

**C1. `main::run` is a dispatcher that also implements three commands inline**
`crates/mindmount-cli/src/main.rs:102-173`. `Migrate` (DB + optional S3 rule + printing), `Keys
Generate` (file writes) and `Token Mint` (destructures 9 fields into `TokenRequest`) are coded in
the match arms, while `File` and `Mount` delegate to modules. Mixed abstraction levels; the
function grows with every command.
*Refactor:* one handler per subcommand (`migrate::run(args)`, `dev_keys::generate(out)`,
`dev_token::mint(args)`), each taking a `#[derive(Args)]` struct. For `Mint`, make
`MintArgs` a struct and add `impl From<MintArgs> for TokenRequest` (or `MintArgs::into_request(now)`),
so the arm becomes `Command::Token(TokenCommand::Mint(args)) => dev_token::mint(args)`.

**C2. Open-mode `Auth` is built by hand in two CLI places (10 times repo-wide)**
`commands.rs:37-46` and `mount.rs:70-81` both spell out `Auth::Open { tenant, principal: None,
groups: vec![], scope: None }`; `mount::auth` re-implements `Connection::client`'s token/open
choice with one extra branch.
*Refactor:* add `Auth::open(tenant)` in `mindmount-client`, and `Connection::auth(&self,
token_file: Option<&Path>) -> Auth` used by both `Connection::client` and `mount::run`.

### Medium

**C3. Path arguments are `String`, parsed per arm**
`commands.rs:53-91` (all `path`, `from`, `to`, `remote` fields) and `mount.rs:18` (`root`), with
`fs_path(&path)?` repeated in every arm (`commands.rs:113,124,135,149,153,164,197,211`) and a
separate `map_err` in `mount.rs:48`.
*Refactor:* `impl FromStr for FsPath` in proto, then declare the fields as `FsPath` — clap parses
and reports `--root: path must start with '/'` uniformly at parse time; `fs_path()` disappears.

**C4. `grep -l -c` silently prefers count**
`commands.rs:75-78`, `98-106`. Two booleans encode a three-valued `GrepOutput`; passing both is
accepted and resolved by `if` order.
*Refactor:* `#[arg(short = 'c', conflicts_with = "files_only")]`, or a `clap::ArgGroup`, so the
mapping function is total over valid inputs.

**C5. `FileCommand::run` is one 120-line match that both calls the API and formats output**
`commands.rs:108-231`. Each arm mixes request building with presentation (`ls` kind/size table,
grep line formats, log columns, `"<redacted>"` placeholder at `:216`).
*Refactor:* one function per command (`ls`, `cat`, `put`, …) or a small `trait Run { async fn run(self, client, out) }`
implemented per variant struct (command pattern). Move formatting into `Display`-style helpers
(e.g. `format_entry_row(&EntryMeta)`, `format_grep_line(&GrepLine)`), and name the placeholder
`const REDACTED_PATH: &str`.

**C6. Silent defaulting hides missing data**
`commands.rs:140` prints `version 0` when the server omitted a version; `:119` `"-"` for size
is fine. *Refactor:* print the version only when present (`entry.version.map_or(...)`) rather
than inventing `0`.

### Low

**C7. Mount-thread rationale lives in `main.rs`, not with the code it explains**
`main.rs:108-116` spawns the thread; `mount.rs:40` repeats the reason. *Refactor:* move the
`std::thread::spawn(...).join()` into `mount::run_on_own_thread` so `main` only dispatches.

**C8. Magic dev defaults in clap attributes**
`main.rs:59` `"./dev-keys"`, `:70` `"mindmount-dev"`, `:72` `"mindmount"`, `:80` `"fs:read fs:write"`,
`:84` `3600`; `commands.rs:20` `"http://localhost:7070"`. `issuer.key`/`issuer.pub` literals are
repeated in the doc string and `main.rs:140-142`.
*Refactor:* named consts (`DEFAULT_DEV_ISSUER`, `DEFAULT_TOKEN_TTL_SECS`, `PRIVATE_KEY_FILE`,
`PUBLIC_KEY_FILE`, …), mirroring what `mount.rs:10` already does for `DEFAULT_CACHE_DIR`.

**C9. `ttl: i64` accepts negatives** (`main.rs:85`). Use `u32`/`u64` or `value_parser!(i64).range(1..)`.

**C10. `lifecycle.rs` is fine overall**; the one nit is that `ensure_abort_incomplete_rule`
(`lifecycle.rs:21-74`) builds the S3 client, reads, merges, and writes. Extract
`fn s3_client(&BlobConfig)` and `fn merged_rules(existing) -> Vec<LifecycleRule>` (the latter is
then unit-testable without S3). The server likely builds an S3 client from `BlobConfig` already;
reuse that if so.

---

## 3. mindmount-testkit (+ duplication with server/mount test helpers)

**Overall:** The testkit itself is compact and well-commented (container lifecycle, small pools).
The mount tests use it properly. The server's `tests/common/mod.rs`, however, re-implements most of
it (spawn, open-mode headers, link/ACL helpers) and adds raw-SQL fixture helpers with
string-interpolated SQL; helper naming (`link` vs `add_link`, `anchor` vs `add_anchor`) does not
say which goes through the API and which bypasses it.

### High

**T1. `TestApp::spawn_with` duplicates `TestServer::spawn`**
`server/tests/common/mod.rs:31-44` vs `testkit/src/lib.rs:166-175`: identical bind / base_url /
`serve_on` / fresh tenant code; the server copy only adds a config hook and keeps `AppState`.
*Refactor:* add `TestServer::spawn_with(customize) -> (TestServer, AppState)` (or keep `state`
as a field) in testkit; make `TestApp` wrap a `TestServer` instead of copying its fields.

**T2. API seeding helpers exist twice with different shapes**
`server/tests/common/mod.rs:415-429` `link()` and `:432-450` `restrict()` vs
`testkit/src/lib.rs:235-247` `TestServer::link` and `:214-233` `set_acl`. Same requests, one
asserts `201`/`200`, the other `is_success()`; one takes `traverse`, the other hard-codes `false`.
*Refactor:* keep one set in testkit (`link(path, target, traverse)`, `set_acl`, `anchor`) and have
`restrict` be a one-line call to `set_acl` with a user entry.

**T3. Open-mode header building is copied, with literal header names**
`testkit/src/lib.rs:198-211` (`admin`) and `server/tests/common/mod.rs:299-315`
(`Actor::request`) both add `x-mindmount-*` headers by hand; `mindmount-client` already does this
(`client/src/lib.rs:412`). See P3.
*Refactor:* use proto header constants; `TestServer::admin` can use `self.client()` if the client
grows `set_acl`/`create_link`/`put_anchor`, removing the raw `reqwest` path entirely.

### Medium

**T4. SQL built by string interpolation in fixtures**
`server/tests/common/mod.rs:195-212` (`add_link` formats `path`, `target`, quoted ancestors and a
bool into SQL) and `:390-396` (`add_anchor`). Brittle with quotes in paths and inconsistent with
`make_carrier`, which binds parameters.
*Refactor:* change `owner_sql` to accept binds (or write these two with `sqlx::query(...).bind(...)`
like `make_carrier`), passing `ancestors` as `&[String]` to `= ANY($n)`.

**T5. `make_carrier` is a 90-line re-implementation of the server's ACL write path**
`server/tests/common/mod.rs:100-189`. It reproduces "become carrier + repoint descendants +
replace entries" in SQL, i.e. a second copy of production logic that must be kept in sync;
`entries` is an anonymous `(&str, &str, bool, bool)` tuple (same in testkit `set_acl`,
`testkit/src/lib.rs:213-214`, where a doc comment explains the positions).
*Refactor:* where tests don't specifically need to bypass the API, use `set_acl`. Where they do,
split into `ensure_node`, `repoint_descendants`, `replace_acl_entries`. Replace the tuple with
`AclEntry` (it already exists in proto) or a tiny `grant(user, read, write)` constructor.

**T6. Naming doesn't reveal API-vs-raw-SQL**
`link` (API) vs `add_link` (SQL), `TestServer::anchor` (API) vs `add_anchor` (SQL); methods vs
free functions are mixed (`owner_sql` is a method; `count(app, ..)`, `add_anchor(app, ..)`,
`assert_carrier_invariant(app)` are free functions); `impl TestApp` is split into four blocks
(`:26`, `:192`, `:249`, `:400`).
*Refactor:* prefix bypassing helpers (`insert_link_row`, `insert_anchor_row`), make them all
`TestApp` methods, and keep a single `impl TestApp`.

**T7. `p()` helper copied three times** — `server/tests/common/mod.rs:409`,
`mount/tests/common/mod.rs:19`, `proto/src/path.rs:244`. Export `mindmount_testkit::p` (or
`fs_path`) and use it in both test suites.

### Low

**T8. Magic values in testkit** — `testkit/src/lib.rs:68` `"16-alpine"`, `:69` `"adobe/s3mock",
"4.7.0"`, `:69/83` port `9090`, `:82` `5432`, `:112` `180`s, `:118-122` `120 × 500ms`,
`:60-62`/`:143` `"us-east-1"` twice, `:146` `"mindmount"` prefix, `:91` role `mindmount_test`.
*Refactor:* named consts (`POSTGRES_TAG`, `S3MOCK_IMAGE`, `S3MOCK_PORT`, `TEST_REGION`,
`ENV_START_TIMEOUT`, `READY_POLL_ATTEMPTS`, …).

**T9. `env()` does four things in one closure** (`testkit/src/lib.rs:56-114`): sets AWS env,
starts containers, registers cleanup, migrates + creates role. *Refactor:* extract
`start_containers()`, `prepare_database(admin_url)`, `register_cleanup(ids)`.

**T10. `TestServer` isn't `Clone`; the mount harness rebuilds it by struct literal**
(`mount/tests/common/mod.rs:56-59`). Derive `Clone` and write `self.server.clone()`.

**Mount tests:** `mindmount-mount/tests/common/mod.rs` reuses `TestServer` correctly; the only
overlap is `p()` (T7), the hand-built `Auth::Open` in `unreachable_core` (`:233-239`, see C2), and
magic `128 * 1024` / `64 * 1024` read sizes (`:135`, `:173`) that deserve names.

---

## 4. docker/mount-e2e (Python + shell)

**Overall:** Tests are well named and read like scenarios. The smells are small: duplicated
helpers between `bench.py`, `conftest.py` and `test_behaviour.py`, a positional 8-tuple in the
benchmark, and magic numbers / sleeps that bypass the existing `PAST_FRESHNESS_SECONDS` constant.

- **Medium — `bench.py:51,93`: results are an 8-element positional tuple** unpacked by position
  in `report()`. Use a `@dataclass BenchResult(name, seconds, used, target, max_requests, limits,
  in_time, within_requests)`.
- **Medium — duplicated status parsing:** `bench.py:30-37 request_counts()` and
  `conftest.py:48-52 requests_of()` both parse the `requests:` line with the same regex. Extract
  `parse_request_counts(text)` in conftest; bench keeps only its `dir_fd` open.
- **Medium — `editor_save` duplicated:** `bench.py:115-120` and
  `test_behaviour.py:69-80`; `sh()` (`test_behaviour.py:18`) vs `run()` (`bench.py:54`). Move to
  conftest.
- **Low — magic numbers:** `bench.py:106,108` `time.sleep(1.1)` (use `PAST_FRESHNESS_SECONDS`),
  `bench.py:123` `150 * 1024 * 1024` (name `COLD_READ_BYTES_PER_SEC`), `conftest.py:44-45`
  batch size `1000`, `test_failures.py:48,76` `5`/`40` with arithmetic in comments (derive from
  named retry constants), `"/proxies/mindmount"` repeated in `test_failures.py`.
- **Low — copy-paste tests:** `test_suites.py:13-24` `test_fsx_without_mmap`/`with_mmap` differ only
  by `-R -W`; use `@pytest.mark.parametrize`.
- **Low — single-letter names:** `l` in `test_suites.py:34-38,54`, `conftest.py:51`; `m` in
  `bench.py:103`.
- **Low — `run.sh:51-59` inline Python heredoc** imports conftest via `sys.path` hacking; a small
  `check_saved.py` next to `hold_open.py` would be clearer and lintable. The `SHUTDOWN_LIMIT_SECONDS`
  comment (`run.sh:11-14`) is good "why" documentation.
- **Low — `conftest.api()` (`conftest.py:22-31`) branches on `isinstance(body, ...)` twice;** split
  into `api_json` and `api_bytes`, and use the proto header name (see P3) via a single
  `TENANT_HEADER` constant.
# Clean-code review: mindmount-server `store/`, `ingest.rs`, `jobs.rs`, `db.rs`, `blobs/`

Paths are relative to `apps/mindmount/crates/mindmount-server/src/`.

## Overall assessment

The code is careful. Names are mostly precise, and the comments explain *why* (concealment order, RLS index rules, lock ordering) rather than *what*. That is well above average. The debt is structural, not local:

1. The "resolve, lock, re-resolve, retry" transaction choreography is pasted into every mutating operation (13 copies).
2. Every function threads `(conn, tenant, caller, cache)` by hand, which produces `_cached`/non-cached twin functions.
3. Node kinds and change ops are compared as strings in about 30 places.
4. `files.rs` and `batch.rs` have become dumping grounds for shared helpers that other modules import.

`blobs/`, `ingest.rs`, `db.rs` and `jobs.rs` are small, cohesive and clean. Only minor findings there.

---

## High

### H1. The resolve-lock-retry loop is copy-pasted 13 times
`store/files.rs:436`, `files.rs:723`, `acl.rs:264`, `acl.rs:317`, `anchors.rs:117`, `anchors.rs:188`, `links.rs:77`, `links.rs:182`, `edit.rs:69`, `edit.rs:156`, `folders.rs:157`, `moves.rs:328`, `batch.rs:116`

Every mutation repeats the same steps: `for attempt in 0..MAX_RESOLVE_ATTEMPTS { wait_before_attempt; tenant_tx; let Some(resolved) = resolve_and_lock(..) else { rollback; continue }; …; commit; return }`, followed by `Err(unavailable("the path kept changing during the X; retry"))`. The copies have already drifted: `edit.rs:206` lost the operation name ("the path kept changing; retry"). On top of that there are four hand-written variants of "resolve, lock, re-resolve, compare":
- `files.rs:364` `resolve_and_lock`
- `batch.rs:137` `resolve_and_lock_batch`
- `links.rs:31` `resolve_and_lock_link`
- `moves.rs:78` `resolve_and_lock_move`

**Refactor (template method / higher-order function):** add a `store/locking.rs` with
```rust
pub enum Attempt<T> { Done(T), PathsMoved }
pub async fn with_locked_retry<T>(state, tenant, what: &'static str,
    mut body: impl FnMut(&mut Transaction<'static, Postgres>) -> BoxFuture<'_, AppResult<Attempt<T>>>,
) -> AppResult<T>
```
It owns the backoff, the transaction, rollback on `PathsMoved`, commit on `Done`, and the uniform error message. Give the four lock variants one shape: a `LockPlan { exclusive: Vec<FsPath>, shared: Vec<FsPath> }` built from the first resolution, plus a generic `relock_unchanged(first, again)` comparison. `MAX_RESOLVE_ATTEMPTS`, `wait_before_attempt` and `resolve_retry_delay` move out of `files.rs` and into this module.

### H2. Node kind and change op are stringly typed
- `NodeRow.kind: String` (`node.rs:19`) is compared to `"file"`, `"link"` and `"dir"` in about 25 places: `files.rs:148, 231, 551, 735`, `access.rs:278, 305`, `resolver.rs:126-165`, `tree.rs:102, 116`, `moves.rs:148, 351`, `folders.rs:45, 115, 175`, `acl.rs:397`, `anchors.rs:128, 204`, `links.rs:193`, `batch.rs:964`, `search.rs:162`. `NodeRow::kind()` (`node.rs:39`) silently maps any unknown string to `Dir`.
- `link_target_visible(.., target_kind: &str, ..)` (`access.rs:269`), `ChildNode::Link.target_kind: String` (`listing.rs:194`), `SCOPE_KIND: &str = "dir"` (`search.rs:33`).
- `ChangeRow.op: String` is compared to `ChangeOp::Move.as_str()` / `ChangeOp::Link.as_str()` (`history.rs:205, 218`). `ChangesFilter.op` is `Option<String>` (`history.rs:68`).

**Refactor:** decode once at the boundary. Derive `sqlx::Type` for `NodeKind` (`#[sqlx(type_name = "text", rename_all = "lowercase")]`, or a server-side newtype if proto must stay sqlx-free) and make `NodeRow.kind: NodeKind`. Add `NodeRow::is_file() / is_link() / is_dir()`. Do the same for `ChangeOp`, which already has `as_str`: add `FromStr`/`sqlx::Type` and type `ChangeRow.op` and `ChangesFilter.op` as `ChangeOp`. An unknown stored kind then fails loudly instead of becoming a folder.

### H3. Hand-threaded `(conn, tenant, caller, cache)` produces twin functions
`access.rs:95/169` (`check_route` / `check_route_cached`), `access.rs:105/193` (`check` / `check_cached`), `files.rs:158/179` (`check_existing_file` / `_cached`), `files.rs:203/222` (`check_file_write` / `_cached`). Most access functions take 5–7 positional params, for example `check_file_write_cached(conn, tenant, caller, resolved, below, cache)` and `link_target_visible(conn, tenant, caller, path, carrier, kind, readable)`. The non-cached twins exist only to construct `PermCache::default()`.

**Refactor (parameter object / context struct):**
```rust
pub struct Access<'a> { conn: &'a mut PgConnection, tenant: Uuid, caller: &'a Caller, cache: PermCache }
impl Access<'_> { async fn route(&mut self, r: &Resolved); async fn require(&mut self, r, Need) -> Perm;
                  async fn folder_visibility(&mut self, r); async fn classify(&mut self, r, Need) -> Target; … }
```
Callers create one `Access` per transaction, and the twin functions disappear. A lighter version is a `TenantConn { conn, tenant }` used everywhere, which removes one parameter from about 60 functions.

### H4. `files.rs` is a utility dumping ground that every module depends on
`files.rs` (836 lines) holds file write/delete, but also:
- retry infrastructure (`MAX_RESOLVE_ATTEMPTS`, `wait_before_attempt`, `resolve_and_lock`)
- generic node queries (`fetch_node`, `locked_version`, `has_descendants`, `HAS_DESCENDANTS_SQL`)
- external-key validation and violation detection (`validate_external_key`, `is_external_key_violation`)
- media-type guessing
- blob-row lookup (`blob_object_key`)
- blob I/O (`read_text`), and a fire-and-forget `tokio::spawn` (`delete_orphaned_upload`, `files.rs:672`)

`acl`, `anchors`, `edit`, `links`, `moves`, `folders`, `batch`, `history` and `search` all import from it. Separately, `stored_path` (the canonical "parse a DB path" helper) lives in `acl.rs:67`. It is imported by eight modules and still re-implemented inline at `files.rs:804` and `tree.rs:85`, while `NodeRow::fs_path` (`node.rs:47`) does the same thing with `expect`.

**Refactor (SRP split):**
- `locking.rs` (H1)
- `node.rs` gains `stored_path`, `fetch_node`/`fetch_nodes`, `locked_version`, `has_descendants`
- `external_key.rs`
- `blob_rows.rs` gains `blob_object_key` and `touch_snapshot_blob` (now in `history.rs:528`)
- `files.rs` keeps only the file write and delete use cases

Replace the inline parses with `stored_path`, and make `NodeRow::fs_path` return `AppResult`.

### H5. `batch.rs` bundles three unrelated features plus a shared utility
`batch.rs` (1152 lines) contains:
- `write_batch` and its helpers (lines 35–527)
- `read_batch` with paging, budget and candidate fill (528–1067)
- `lookup` by id or key (1069–1152)
- `line_bytes`/`ByteCount` (533–554), which `search.rs:21` imports for grep's response budget

**Refactor:** split into `batch/write.rs`, `batch/read.rs` and `lookup.rs`, and move `line_bytes` into a small `ndjson.rs`. `Budget` (`batch.rs:556`) and `GrepRun::push` (`search.rs:711`) implement the same idea: charge a serialized line against a byte budget and stop when it doesn't fit. One `ResponseBudget` type could serve both.

### H6. Link-target visibility plumbing is implemented four times
- `batch.rs:923` `PrefixRow` and `batch.rs:1069` `LookupRow` both add `target_carrier`/`target_kind` to `NodeRow`.
- `batch.rs:957` `prefix_row_visible` and the inline block at `batch.rs:1122-1143` are the same logic: destructure three options, then call `link_target_visible`.
- `listing.rs:233-271` fetches the target carrier and kind with a separate query and repeats the destructure-then-check.
- `links.rs:229` `link_target_perm` fetches the whole target node to do it again.

**Refactor:** `NODE_FROM` already joins `t`, so add `t.acl_node_id AS target_carrier, t.kind AS target_kind` to `NODE_COLUMNS`. Expose `NodeRow::link_target() -> Option<LinkTarget { path, carrier, kind }>`, and route everything through one `Access::link_target_visible(&LinkTarget)`. `PrefixRow` then needs only `content_bytes`, `LookupRow` disappears, and `listing.rs` loses its second query.

---

## Medium

### M1. Version-precondition logic exists in five forms
- `files.rs:478` `check_precondition(Precondition, existing)`
- `batch.rs:250` `check_if_version` (same messages, different shape)
- `edit.rs:86` and `edit.rs:173` inline `if_version.is_some_and(|e| e != version)`
- `moves.rs:371-378` inline `target_if_match` comparison with its own message

**Refactor:** make it a method, `Precondition::check(self, existing: Option<(Uuid, i64)>) -> AppResult<()>`, and use it everywhere. `edit.rs` and `set_metadata` pass `Precondition::IfVersion`, batch converts `item.if_version`, and `MoveOptions.target_if_match: Option<(Uuid, i64)>` becomes a `Precondition`. Also rename `Precondition::None` (`files.rs:73`), which visually collides with `Option::None` in matches. `Any` or `Unconditional` would be clearer.

### M2. `ChangeRecord` and audit-context boilerplate
`ChangeRecord { … }` is written out 13 times, 12 of them with `old_path: None`, and most also set `old_acl_node_id: None, content_sha256: None, size_bytes: None`. Examples: `files.rs:625, 790, 809`, `acl.rs:280, 375`, `anchors.rs:91`, `links.rs:151, 206`, `edit.rs:190`, `folders.rs:113, 130`. Separately, three places wrap the caller's context the same way, `RequestContext { context: Some(json!({ …, "caller_context": request.context })), ..request.clone() }`:
- `acl.rs:245`
- `anchors.rs:83`, via `AnchorChange::context`
- `links.rs:139`

**Refactor (named constructors / builder):** add `ChangeRecord::new(op, node_id, path, acl_node_id)` with `.with_content(sha, size)`, `.moved_from(old_path, old_acl)` and `.carrier_changed_from(old_acl)`. Add `ChangeRecord::unlink(link)` for the two link-unlink sites. Add `RequestContext::with_audit_fields(json)`, which inserts `caller_context` itself.

### M3. Duplicate structs, SQL constants and node queries
- `LinkToFile` (`files.rs:665`) and `LinkRow` (`folders.rs:26`) are identical `{id, path, acl_node_id}` rows. The "unlink audit for links removed by cascade" logic exists in both `files.rs:802-821` and `folders.rs:127-139`.
- `LINKS_INTO_SUBTREE_SQL` is defined twice, with the same name but different column lists (`folders.rs:21` and `moves.rs:36`). The `moves.rs` copy is documented as dead in production and kept only for `tests/query_plans.rs`.
- `listing.rs:219` repeats `resolver::chain_sql()` verbatim. `files.rs:119` `fetch_node` and `batch.rs:458` `fetch_nodes` repeat the same `SELECT {NODE_COLUMNS} FROM {NODE_FROM}` with a different `WHERE`.
- The subtree predicate `(path = $2 OR (path > $3 AND path < $4))`, bound from `descendant_bounds()`, repeats in `subtree.rs:31`, `folders.rs:23`, `folders.rs:86`, `moves.rs:26`, `moves.rs:211`, `moves.rs:225`.

**Refactor:**
- Merge the two link-row structs into one `LinkRow` in `node.rs`, and extract `audit_cascaded_unlinks(conn, request, &[LinkRow])`.
- Move test-only SQL next to the test, or tag it `#[doc(hidden)]` with a name that says so (`LINKS_INTO_SUBTREE_PLAN_PROBE`).
- Add `NodeRow` finders: `by_id`, `by_ids`, `at_paths`.
- Add a `SubtreeRange { root, lower, upper }` value with one `bind_into(query)` helper, so the four-parameter binding is written once.

### M4. The anchor-insert SQL is duplicated
`acl.rs:92-101` inlines `INSERT INTO nodes (... 'dir' ...)` for a self-carrying anchor, and `anchors.rs:18` `insert_anchor` does the same for an inheriting one. **Refactor:** have `insert_anchor` take `enum AnchorCarrier { Own, Inherit(Uuid) }` and call it from `make_carrier_locked`.

### M5. `write_locked` and the batch writers do too much, and column vectors are built twice
- `files.rs:542-662`: `write_locked` (120 lines) does kind check, precondition, implicit-folder check, key check, blob claim, update-or-insert (two near-identical 13-bind queries), audit and snapshot.
- `batch.rs:366-456`: `apply_updates` and `apply_inserts` build the same six column vectors (contents, shas, sizes, media, metadata, keys) line for line.
- `batch.rs:473` `record_batch` mirrors `write_locked`'s audit and snapshot tail.

**Refactor:** split `write_locked` into `check_write_target`, `stage_content` (returns `StagedContent { inline, blob_sha, orphan }`), `upsert_node` and `record_write`. For batch, extract `struct NodeColumns<'a>` (struct-of-arrays) with `fn from(&[&Prepared])`, used by both statements.

### M6. Parameters whose meaning is hidden at the call site
- `WriteRequest { op_override: Option<ChangeOp>, is_append: bool }` (`files.rs:90-93`): two fields encode one concept, and `None` means "create or write". **Refactor:** `enum WriteKind { Put, Append, Edit, Restore }`, which maps to both `ChangeOp` and `KeyedOperation`, replacing `remember_write(.., is_append)` (`files.rs:406`).
- `scope_allowed -> AppResult<Option<bool>>` (`search.rs:215`) is a tri-state where `None` means "ran out of time". The same encoding appears in `list_folder -> Option<FolderListing>` (`tree.rs:148`), `budgeted_scopes`/`visible_scopes -> Option<(Vec<Scope>, bool)>` (`search.rs:262, 308`) and `within_budget`. **Refactor:** `enum Budgeted<T> { Done(T), OutOfTime }`.
- `read_item -> AppResult<Result<(NodeRow, Perm), ErrorCode>>` (`batch.rs:710`): nested results. Name it `ItemOutcome`.
- `insert_anchor(.., snapshots: Option<bool>, ..)` and `put_anchor(.., snapshots: Option<bool>)` encode inherit/on/off as an `Option<bool>`. Use `enum SnapshotPolicy { Inherit, On, Off }`.
- `ScopeRow = (String, String, String, String, Option<Uuid>)` (`search.rs:107`) is a five-field positional tuple. Make it a `#[derive(FromRow)] struct`.

### M7. Search time-budget infrastructure is misplaced, and `glob` lacks the decomposition `grep` has
- `limit_statement_time`, `within_budget`, `ran_out_of_time` and `open_search_root` live in `search.rs`, but `tree.rs:11` and `history.rs:24` import them.
- `Instant::now() + Duration::from_millis(limits.search_time_budget_ms)` is repeated at `search.rs:426`, `search.rs:888`, `tree.rs:45` and `history.rs:105`.
- `glob` (`search.rs:405-498`, 95 lines) inlines its scope-paging loop, while `grep` extracted `grep_scope`.
- The prologue "open root, budgeted scopes, map to (scopes, reason)" is duplicated at `search.rs:433-437` and `893-897`.
- The limit clamp `.unwrap_or(default).min(max).max(1)` appears at `search.rs:413` and `881`.

**Refactor:**
- Add `store/budget.rs` with `struct Deadline` (`Deadline::search(limits)`, `.limit_statement(conn)`, `.within(result)`, `.expired(&err)`).
- Extract `glob_scope(..) -> ScopeOutcome`, mirroring `grep_scope`.
- Extract `open_scopes(..) -> SearchPlan { root, scopes, reason }`.
- Add `fn clamp_limit(requested, default, max)`.

### M8. HTTP concerns and authorization scope checks are spread across layers
- `axum::http::StatusCode` appears in the store: `files.rs:105` (`WriteOutcome::status`), `idempotency.rs:93/118` and `moves.rs:429`.
- Store error messages name HTTP routes: "use DELETE /v1/links" (`files.rs:739`, `folders.rs:46`) and "use DELETE /v1/files" (`folders.rs:48`).
- Scope checks are inconsistent. `tree`, `glob`, `grep`, `list_changes`, `list_versions` and `restore` call `caller.require_read()`/`require_write()` inside the store. `write_batch`, `set_acl`, `delete_folder`, `move_path` and others only *document* "the caller must hold fs:write" and leave the check to handlers.

**Refactor:** have the store return domain outcomes (`created: bool`, `KeyedOutcome::{Created, Ok, NoContent}`) and map them to `StatusCode` in `api/`. Phrase errors in domain terms ("path is a link; delete the link instead"). Pick one layer for token-scope checks; the handler is the natural one, since `check_requested_path` already lives there.

---

## Low

### L1. Small logic fragments repeated instead of named
- The readable-carrier test `readable.is_none_or(|ids| ids.contains(&c))` appears at `access.rs:275`, `files.rs:151` (`is_readable`) and `history.rs:198`. **Refactor:** a `ReadableCarriers(Option<Arc<[Uuid]>>)` newtype with `.allows(carrier)` and `.as_param()`, which also replaces the `Option<Option<Arc<[Uuid]>>>` in `PermCache` (`access.rs:129`).
- The descendant-only downgrade `Perm { read: perm.read, write: perm.read && perm.write }` appears at `access.rs:253` and `links.rs:254`. Add `Perm::through_descendants()`.
- The folder-visibility error mapping (`is_a_directory` vs `not_found`) is duplicated at `files.rs:187-193` and `235-240`. Extract `fn non_file_error(..)`.

### L2. Post-commit orphan cleanup and `IngestLimits` construction are repeated
- `if let Some(orphan) = outcome.orphaned_upload { delete_orphaned_upload(state.blobs.clone(), orphan) }` appears at `edit.rs:124`, `history.rs:490` and `api/files.rs:135`. Make it `WriteOutcome::release_orphan(&self, blobs)`, or return a guard that does it on drop after commit.
- `edit.rs:92-97` rebuilds `IngestLimits` field by field, duplicating `api/files.rs:145` `ingest_limits`. Move it to `IngestLimits::for_tenant(state, tenant)`.

### L3. Config units are converted at every use site, and one helper is in the wrong module
`Duration::from_secs(jobs.*_secs)` appears at `jobs.rs:237-241` and `idempotency.rs:136`, and `Duration::from_millis(search_time_budget_ms)` at the four M7 sites. Expose `Duration`-typed accessors on the config. Also, `database_cutoff` lives in `jobs.rs:81` but `store/idempotency.rs:18` imports it, so the store depends on the background-job module. It belongs in `db.rs`.

### L4. Magic values and silent defaults
- `listing.rs:80`: `max_steps = (2 * limit + 2)` is unexplained. Name it and say why each child costs at most two probes.
- `batch.rs:737` and `batch.rs:1056`: `usize::try_from(len).unwrap_or(0)` is repeated. Extract `fn content_len(i32) -> usize`.
- `files.rs:695`: `node.size_bytes.unwrap_or(0) as u64` silently treats a missing size as 0.
- `node.rs:43`: unknown kind maps to `Dir` (see H2).

### L5. `LIST_CHILDREN_SQL` repeats its child-splitting projection
`listing.rs:31-37` and `46-52` are identical 6-line `LATERAL` projections in the anchor and recursive members of the CTE. The plan-sensitivity comments suggest leaving the query shape alone. If it must stay, add a short comment that the two blocks must change together. Alternatively, a SQL `IMMUTABLE` helper function returning `(child, explicit_kind, next_lo)` would de-duplicate it, after checking the plan with the `query_plans` tests.

### Notes on `blobs/`, `ingest.rs`, `db.rs`, `jobs.rs`
- These are clean. `BlobStore`/`BlobUpload` is a good narrow port, `ingest` has a clear abort-on-error contract, and `lead_pass` handles leadership and panics explicitly.
- `ingest` takes six positional parameters (`ingest.rs:73`). `expected_sha256` and `upload_slots` could move into an `IngestRequest`/`IngestLimits` struct.
- The "unreferenced blob" predicate is duplicated between `LOCK_UNREFERENCED_SQL` and `DELETE_LOCKED_SQL` (`jobs.rs:26-39`). That duplication is deliberate (the re-check under a fresh snapshot), so a `const UNREFERENCED_PREDICATE` spliced into both would keep it in sync without hiding the intent.
- Tests: `tests/query_plans.rs` imports production SQL constants that exist only for it (`moves::LINKS_INTO_SUBTREE_SQL`, `files::READ_CONTENT_SQL`, `HAS_DESCENDANTS_SQL`, `resolver::chain_sql`). That is reasonable for plan probes, but it is why dead SQL survives in `moves.rs`.
# Clean-code review: mindmount-server HTTP, auth and app layers

Scope: `apps/mindmount/crates/mindmount-server/src/{api/*, auth/*, app.rs, config.rs, error.rs, lib.rs, openapi.rs, telemetry.rs, tenancy.rs}`. All paths below are relative to `src/`.

## Overall assessment

Names are mostly good, comments explain *why*, and most handlers are thin wrappers around `store::*`. The main cost is **cross-handler boilerplate with no extractor abstraction**. About 25 handlers repeat the same prologue by hand: scope check, path parse, `check_requested_path`, `tenant_id`, context header, idempotency key. As a result, **the rule for where auth checks live is inconsistent**: some run in the handler, some in the store, some in both. `api/files.rs` has duplicated live/snapshot read and put/append commit paths. `api/browse.rs` and `api/admin.rs` contain business logic and raw SQL that belong in the store or tenancy layer. `auth/jwt.rs` is not a god module: about 400 lines of production code, and the rest is tests. `config::Limits` is a flat grab-bag of 31 fields.

---

## High

### H1. Every handler hand-rolls the same request prologue (no extractors)
**Where:** `api/admin.rs:32-33, 95-98, 116-120, 138-141, 167-171, 189-193, 219-223, 239-242`; `api/tree_ops.rs:50-55, 85-88, 107-110, 128-131`; `api/files.rs:86-111, 467-478, 652-668`; `api/batch.rs:29-34`; `api/history.rs:98-99`.

**Problem:** Each handler repeats `caller.require_X()?`, `parse_query_path`, `check_requested_path`, `state.tenant_id(&caller).await?` and `request_context(...)`/`idempotency_key(...)`. The five admin path-based handlers differ only in the store function they call. This boilerplate is the main source of the duplication, and it causes the inconsistency in H2.

**Refactor:** Add axum extractors that implement `FromRequestParts<AppState>`:
- `Tenant { caller: Caller, id: Uuid }`, which resolves the tenant once.
- `Mutation(RequestContext)`, which reads `x-mindmount-context` plus `Idempotency-Key` with the limit from state. This also removes the three hand-built copies in `files.rs:100-109, 470-477, 661-667` that bypass `headers::request_context`.
- Optionally `Scoped<R: Need>`, for example `ReadScope`, `WriteScope` and `AdminScope` marker types, so that the scope check is part of the signature instead of the first line of the body.
- `QueryPath(FsPath)`, which wraps `Query<PathQuery>` and `parse_query_path`. `StatQuery` (`browse.rs:23`) is a byte-for-byte duplicate of `PathQuery` (`headers.rs:58`).

### H2. The rule for where scope and path checks live is inconsistent
**Where:**
- `require_read` is called in the handlers `browse.rs:47,87`, `batch.rs:51,67` and `admin.rs:256`.
- `glob_handler` (`search.rs:28`), `grep_handler` (`search.rs:44`), `tree_handler` (`search.rs:59`), `changes_handler`/`versions_handler` (`history.rs:38,73`) and `restore_handler` (`history.rs:92`) do no check in the handler. They rely on `store/search.rs:411,862`, `store/tree.rs:43` and `store/history.rs:102,371,434`.
- `check_requested_path` runs in the handler for writes, but inside the store for history, search and read-batch (`store/batch.rs:865,998`). Several store functions instead document "the caller must have passed `check_requested_path`" (`store/acl.rs:253`, `store/links.rs:66`).

**Problem:** A reader cannot tell from a handler whether it is protected. Moving one call breaks authorisation silently. This is an SRP and layering violation: the authorisation preconditions are spread across two layers.

**Refactor:** Choose one layer. The recommended layer is the HTTP edge, using the H1 extractors (`ReadScope`/`WriteScope`, plus a `RequestedPath` that has already passed `check_requested_path`). Then make the store functions take a proof type, for example `CheckedPath<'a>`, a newtype that only the check can build. The "must have passed" doc comments then become compile-time guarantees. Remove the duplicate checks from the store.

### H3. Live and snapshot reads duplicate the whole read pipeline
**Where:** `api/files.rs:251-284` (`load_live_read`) vs `289-328` (`load_snapshot_read`).

**Problem:** Both functions compute a tag, then run `check_read_if_match` and `not_modified`. Both then use a three-way match to choose `Payload::Headers`/`Inline`/`Blob` with the same size rule, call `byte_range`, and assemble `FileRead`. The two differ only in where the tag, size, inline text and sha come from. The return type `AppResult<Result<FileRead, Response>>` uses an inner `Err` for a *successful* 304 response, which is not self-explanatory.

**Refactor:**
- Add a `ContentSource { etag, recorded_size, inline: Option<String>, blob_sha: Option<Vec<u8>> }` built by two small functions, `from_node` and `from_snapshot`. Then a single `build_read(source, request)` does the conditional checks, payload choice and range.
- Replace the nested `Result` with `enum ReadOutcome { Serve(FileRead), NotModified(Response) }`.
- Move the snapshot ETag format (`files.rs:302`, written inline as `format!("\"{}:c{change_id}\"")`) next to `mindmount_proto::types::etag` as `snapshot_etag(node_id, change_id)`, so that both ETag shapes are defined in one place.

### H4. Put and append duplicate ingest, commit, orphan cleanup and response
**Where:** `api/files.rs:114-138` vs `597-634`. The orphan-cleanup lines are repeated verbatim at `134-137` and `630-633`. The `too_large` message is repeated at `94-97` and `590-592`.

**Problem:** The two write paths carry the same sequence: ingest with `ingest_limits` and `upload_slots`, then build a `WriteRequest`, `commit_write`, `entry_response` and spawn the orphan delete. A change to one path, for example a metric or a new response header, has to be copied to the other. `put_file` is about 65 lines that mix header parsing, size policy, preflight, ingest and commit.

**Refactor:**
- Extract `ingest_body(state, tenant, stream, expected_digest)`.
- Extract `commit_and_respond(state, tenant, caller, request, write) -> AppResult<Response>`, which owns the orphan cleanup.
- Extract `reject_oversize(declared_len, max)`.
- Split `put_file` into two parts: parse a `PutHeaders` struct (precondition, metadata, external key, digest, media type), then run the write.
- `WriteRequest { op_override: None, is_append: bool }` (`files.rs:130-131, 626-627`) is a bool flag whose meaning is invisible at the call site. Use `kind: WriteKind::{Put, Append}`. This type is in the store but is built here.

### H5. Business rules and raw SQL in handlers
**Where:**
- `api/admin.rs:43-80`: `put_settings` validates the setting ranges and runs `UPDATE tenants SET settings` directly.
- `api/admin.rs:252-280`: `readable_ids` has a three-arm policy match on token paths and ACL.
- `api/browse.rs:42-74`: `stat` decides how links, anchors and implicit folders appear to the caller.
- `api/browse.rs:82-180`: `list` is a 100-line handler that does cursor validation, limit clamping, resolution, folder permission, the obstruction rule, pagination and a per-carrier write-permission memo.

**Problem:** Other API modules delegate to a single `store::*` call; these do not, so they mix HTTP and domain levels of abstraction. The tenant-settings update is split between `admin.rs` (write) and `tenancy.rs` (read and cache), and the cache invalidation in `admin.rs:78` is coupled by hand to the write.

**Refactor:**
- Move the validation and SQL into `tenancy::TenantRegistry::update_settings(db, tenant, settings, limits)`, which also invalidates the cache, or alternatively into `TenantSettings::validate(&Limits)`.
- Move `readable_ids` into `store::access::readable_ids_for(caller)`.
- Move `stat` and `list` into `store::listing::{stat_entry, list_page}`, so that the handlers look like `glob_handler`.
- Inside `list`, extract the `writable_by_carrier` memo (`browse.rs:141-169`) into `PermCache`, which already exists for this purpose, and extract `paginate(children, limit) -> (page, next_cursor)`.

---

## Medium

### M1. Stringly-typed node kinds and query flags
**Where:** `api/browse.rs:57` (`link.kind == "link"`) and `:115` (`node.kind == "file"`). The same comparison appears about 12 more times in `store/*`. Also `api/files.rs:157,214` (`redirect: Option<String>` compared to `"presigned"`) and `files.rs:487-490` (`append: Option<String>` used only for whether it is present).

**Refactor:** Add a `NodeKind { File, Dir, Link }` enum, mapped with sqlx `Type`, so that matches are checked for exhaustiveness. Add `#[derive(Deserialize)] enum RedirectMode { Presigned }`. Make `ReadQuery.redirect: Option<RedirectMode>` so that serde rejects unknown values instead of silently ignoring them.

### M2. `headers.rs` has several responsibilities, and HTTP header logic is split across files
**Where:** `api/headers.rs` holds header parsers, response builders (`entry_response`, `ndjson`, lines 28-54), query types (`PathQuery`, `parse_query_path`) and `request_context`. Meanwhile `If-None-Match` handling lives in `files.rs:189-203` (`not_modified`), and `If-Match` is parsed two different ways: `check_read_if_match` (`headers.rs:82`, a list or `*`) and `precondition` (`headers.rs:109`, a single ETag).

**Refactor:** Split it into `api/responses.rs` (`entry_response`, `ndjson`, `file_headers`) and `api/extract.rs` (the H1 extractors and `PathQuery`). Model conditional requests as typed headers: `IfMatch::{Any, Tags(Vec<String>)}` and `IfNoneMatch`, each with one parser and methods `matches(tag)`, `as_precondition()` and `as_not_modified(tag)`. The message `"file changed since it was read"` is repeated at `headers.rs:93` and `files.rs:532`, and should become a named constructor.

### M3. Limit-clamping arithmetic repeated with inconsistent idioms
**Where:** `browse.rs:94-98`, `search.rs:66-80` (three times), `history.rs:51-54` (`.clamp`), `admin.rs:62-69`.

**Problem:** The same "default, then cap, then floor at 1" rule is written as `.unwrap_or(d).min(max).max(1)` in some places and `.clamp(1, max)` in others. `DEFAULT_CHANGES_LIMIT`/`MAX_CHANGES_LIMIT` are hard-coded in `history.rs:16-17`, whereas every other cap comes from `Limits`. `MIN_KEEP_LAST` is a constant, but its error string hard-codes `"at least 1"` (`admin.rs:67`).

**Refactor:** Add `fn page_size(requested: Option<T>, default: T, max: T) -> T` (or `Limits::clamp_*`), move the changes-limit constants into `Limits`, and build the message from the constant.

### M4. `get_file` and `head_file` duplicate setup, and `file_headers` has a redundant parameter
**Where:** `files.rs:381-398` vs `432-449`, and `file_headers(response, read, range)` at `files.rs:330`, where `range` duplicates `read.range`.

**Problem:** Both handlers build the same `ReadRequest` and unwrap the same outcome. `file_headers` receives both `read` and a `range` that is either `read.range` or `None`, so a reader has to work out why.

**Refactor:** Write one `async fn read_file(state, caller, uri, query, headers, want_body)` and have `head_file` call it, with HEAD clearing `read.range` itself. Remove the extra `range` parameter. Extract `redirect_response(url)` from the `Payload::Redirect` arm.

### M5. Repeated utoipa annotations
**Where:** Every mutating handler in `admin.rs`, `tree_ops.rs`, `files.rs`, `history.rs` and `batch.rs` repeats the same three parameter declarations, with descriptions copied verbatim 5 to 12 times:
- `("x-mindmount-context" = Option<String>, Header, description = "JSON audit context recorded with the change")`
- `("path" = String, Path, description = "File path without the leading slash…")`
- `("idempotency-key" …)`

`openapi.rs:11-42` must also list every handler by hand, in parallel with `api/mod.rs:41-99`.

**Refactor:** Derive `utoipa::IntoParams` on small marker structs (`ContextHeader`, `IdempotencyHeader`, `FilePathParam`) and write `params(ContextHeader, IdempotencyHeader)`. Consider `utoipa-axum`'s `OpenApiRouter::routes(routes!(...))`, which keeps the route table and the OpenAPI paths in one list.

### M6. `config::Limits` is a flat grab-bag with inconsistent units
**Where:** `config.rs:91-127` (31 fields) and `132-170`, with the duplicate name list in the test at `358-379`.

**Problem:**
- Upload, search, grep, tree, batch, header, snapshot and database-pool settings share one struct. Every module receives all of them (`&state.config.limits` everywhere).
- Defaults mix styles: `5 * 1024 * MIB as u64`, `5_000_000`, `50_000_000`, `32 * MIB`.
- `max_inline_text_setting` and `inline_text_max_bytes` are hard to tell apart.
- The positive-limit list in `validate` is copied in the test and has already drifted: the test omits `db_max_connections`.

**Refactor:** Nest the settings into `UploadLimits`, `SearchLimits`, `TreeLimits`, `BatchLimits`, `HeaderLimits` and `SnapshotDefaults`, each with its own `Default` and `validate`. Use the `KIB`/`MIB` constants (or `bytesize`) consistently. Rename `max_inline_text_setting` to `tenant_inline_text_ceiling`. Have the test iterate over the same list that `validate` uses (for example `Limits::POSITIVE_FIELDS`).

### M7. Issuer key loading is an if-let chain over loosely exclusive config options
**Where:** `auth/jwt.rs:278-328` (`load_issuer`), `config.rs:61-68` (`IssuerConfig` with three `Option` sources), `jwt.rs:292-305` (`IssuerKeys` built inline although `from_public_pem` and `from_hs256_secret` constructors exist), and `jwt.rs:208-228` (`allow_hs256` passed to both `load_issuer` and `JwtAuthenticator`).

**Problem:**
- The priority order is implicit: `public_key_file` silently wins over `jwks_url` when both are set.
- The JWKS constructor is the only one written inline.
- `verify` (`jwt.rs:240-255`) rebuilds `Validation` for each candidate key inside a nested loop.

**Refactor:**
- Deserialize the key source as `enum IssuerKeySource { PublicKeyFile(PathBuf), JwksUrl(String), Hs256SecretEnv(String) }` (serde untagged or flattened), so that conflicting options fail at config load.
- Add `IssuerKeys::from_jwks(...)`.
- Add `IssuerKeys::validation(alg) -> Validation` and build it once for each issuer and algorithm.

### M8. The concealment middleware authenticates the request a second time
**Where:** `app.rs:119-145`.

**Problem:** `conceal_obstructions` clones all request headers and re-runs `state.auth.authenticate`, which includes JWT verification and possibly a JWKS refetch, and `tenant_id`. The handler has already done this work. This duplicates the auth step and couples the middleware to the authenticator.

**Refactor:** Have the `Caller` extractor (or the H1 `Tenant` extractor) insert the resolved `(Caller, Uuid)` into the request extensions. The middleware can then read it back. Alternatively, attach the caller and tenant to the `Obstruction` when the error is built.

---

## Low

### L1. Dead field `AppError::redacted`
`error.rs:22`. It is only ever set to `None` (`error.rs:74`) and copied into the body (`error.rs:187`), and nothing in `src/` sets it. Remove it, or if the wire format needs it, write `None` directly in `into_response`. It is also an `Option<bool>` tri-state with no documented meaning.

### L2. Duplicated header helper in `auth/open.rs`
`auth/open.rs:16-25` (`header`) duplicates `api/headers.rs:97-107` (`text_header`), including the `"must be ASCII"` error. Move a borrowing `header_str(headers, name) -> AppResult<Option<&str>>` into a shared `http` utility and use it in both places.

### L3. Magic values in `error.rs` and `app.rs`
- `error.rs:142`: `retry_after_secs: Some(1)` should be the constant `UNAVAILABLE_RETRY_AFTER_SECS`.
- `error.rs:171,179`: `into_response` checks `code == Internal` twice. Extract `public_message()`.
- `error.rs:24-26`: a doc comment broken mid-sentence by the parenthetical.
- `app.rs:79-82`: `health` hand-maps `AuthMode` to `"jwt"`/`"none"`, repeating the serde `rename_all`. Add `AuthMode::as_str()` or derive `Serialize`.

### L4. `TenantRegistry` names and responsibilities
`tenancy.rs:49-52`: `cache` is vague next to `settings`; rename it `ids_by_external_id`. `create` (`tenancy.rs:113-152`) seeds the root node and the `tenant:*` ACL with inline SQL literals (`'dir'`, `'tenant'`, `'*'`), which are the store's domain invariants. Move the seeding into `store::tree::seed_tenant_root` (or similar) so that the node and ACL schema has one owner.

### L5. Inconsistent handler naming
Some handlers use a `_handler` suffix (`glob_handler`, `delete_file_handler`, `put_anchor_handler`) and others do not (`stat`, `list`, `get_settings`, `put_file`, `read_acl`). The suffix exists only to avoid clashes with store imports. Choose one convention, for example module-qualified store calls (`store::files::delete_file`), and drop the suffix everywhere.

### L6. Test helper duplication (`tests/common/mod.rs`)
- Two link helpers with near-identical names and different semantics: `TestApp::add_link` (`:195`, raw SQL) and the free fn `link` (`:415`, through the API).
- Helpers are split between several `impl TestApp` blocks (`:192`, `:400`) and free functions that take `&TestApp` (`add_anchor`, `restrict`, `count`).

Rename them by mechanism (`insert_link_row` vs `create_link_via_api`) and put all the `TestApp` methods in one `impl`.

---

## Suggested order of work
1. H1 extractors, which remove most of the boilerplate and give H2 its single enforcement point.
2. H2, settling where the checks live.
3. H3 and H4 in `files.rs`, which brings it to roughly 450 lines.
4. H5, moving logic out of `browse.rs` and `admin.rs`.
5. M1 and M2, the typed kinds and headers.

The rest can follow opportunistically.
# Clean-code review: `mindmount-client`

Scope: `apps/mindmount/crates/mindmount-client/src/lib.rs` (957 lines), `Cargo.toml`.
All paths below are relative to `apps/mindmount/crates/mindmount-client/`.

## Overall assessment

The low-level pieces are good: names are mostly precise, doc comments explain *why* (retry safety, deadlines), and constants are named. The maintenance cost sits in two places. First, the transport layer has five overlapping send entry points with positional `Retry` and `Option<Duration>` params, and a 60-line attempt loop that handles auth, replay, 401 reload and backoff together. Second, the endpoint layer copy-pastes the same steps (pick builder, set idempotency header, set upload timeout, pick retry) and keeps two parallel API families (`put`/`put_with`, `delete`/`delete_with`, `move_path`/`move_with`).

Proposed split: `lib.rs` (re-exports and `Client` constructor only), `config.rs` (`ClientConfig`, `RetryPolicy`), `error.rs` (`ClientError`, `Result`, api-error mapping), `auth.rs` (`Auth`, `TokenFile`, a resolved `Authenticator`), `transport.rs` (attempt loop, `Buffered`, `read_body`, `is_transient`, deadlines), `write.rs` (`WriteCondition`, `WriteOptions`), `endpoints/{files,browse,search,batch}.rs` (the public per-endpoint methods as `impl Client` blocks), `ndjson.rs`.

---

## High

### H1. Two parallel public APIs for the same writes
`src/lib.rs:605-639`, `664-668` vs `728-732`, `672-689` vs `810-824`

`put` re-implements `put_with` (body length, content type, upload timeout), `delete` is `delete_with(&WriteOptions::default())`, and `move_path` is `move_with` with `target_if_match: None` and no key. Each pair differs only in defaults, yet each carries its own builder code, so a fix to one (e.g. a header) has to be made twice.
**Refactor:** keep one implementation per operation. Make `put` a one-line wrapper: `self.put_with(path, body.into(), &WriteOptions { media_type: content_type.map(Into::into), ..Default::default() })`; `delete` → `delete_with(path, &WriteOptions::default())`; `move_path` → build the `MoveRequest` and call `move_with(&request, None)`. Or drop the legacy forms if the CLI/tests can migrate.

### H2. The send layer: five entry points and positional `Retry` / `Option<Duration>` params
`src/lib.rs:442-487`, `580-598`; call sites `697`, `738`, `756`, `795`, `846`, `866`

`send_buffered`, `send_buffered_within`, `send`, `json` and `ndjson` all wrap `attempts` with a slightly different mix of `retry` and `header_deadline`. The call sites repeat `Retry::Yes, Some(self.config.stall_timeout)` five times, and `grep` passes a bare `None` that means "no header deadline", which you can't tell from the call site. Timeout policy is also chosen implicitly by which builder you start from (`request` vs `metadata_request`, `428`): `edit`, `glob`, `grep`, `changes` and `write_batch` (`826-917`) use `request` and so get no deadline at all. That may or may not be intended, but the code doesn't show it.
**Refactor:** introduce a small call descriptor and a single send path:
```rust
enum Deadline { Metadata, Upload(Option<u64>), Download, None }
struct Call { method: Method, path: String, retry: Retry, deadline: Deadline }
```
Add `fn prepare(&self, call) -> RequestBuilder`, which applies the URL, auth and total timeout, plus three finishers: `fetch_json<T>`, `fetch_ndjson<T>` and `fetch_bytes`. Each endpoint then states its policy in one declarative line, and the "no deadline" choice becomes explicit (`Deadline::None`).

### H3. `attempts` does too many things at once
`src/lib.rs:493-550`

One loop handles request replay (the `Option` + `take()`/`try_clone().expect` dance), attempt budgeting, token-file header injection, the one-time 401 reload (two coupled flags, `reloaded_token` and `force_reload`, plus a `continue` that doesn't count as an attempt), the response `finish` and backoff sleeping. It has three mutable flags, a 4-clause match guard (`531-534`), and mixes abstraction levels: HTTP headers sit next to retry arithmetic.
**Refactor:** extract
- `ReplayableRequest::next(&mut self) -> Option<Request>` to hide clone-vs-once;
- `Authenticator::authorize(&self, &mut Request, Refresh)` (see M2) for header injection;
- `fn should_reload_token(&response, state) -> bool` for the 401 guard;
- a `RetryBudget { attempt, max }` with `fn next_delay(&mut self, &outcome) -> Option<Duration>`.

The loop body then reads as: next request → authorize → execute → maybe reload → finish → maybe back off.

### H4. Idempotency-key handling is spread across three places
`src/lib.rs:248-254`, `262-264`, `655-656`, `680-687`

"Retry only when keyed" is coded twice (`WriteOptions::retry` and inline in `move_with`). The `IDEMPOTENCY_KEY_HEADER` insert is written three times (`WriteOptions::apply`, `append`, `move_with`). The rule is safety-critical (a keyless retry turns success into a false 412/404/409), so it should live in one place.
**Refactor:** add `impl Retry { fn when_keyed(key: Option<Uuid>) -> Self }` and an extension `fn idempotent(self, key: Option<Uuid>) -> RequestBuilder` (or let `move_with` and `append` build a `WriteOptions` and reuse `apply` + `retry`). `append` then becomes `WriteOptions { condition: IfMatch(..), idempotency_key: Some(key), .. }`.

---

## Medium

### M1. Upload deadline and body-length logic is copy-pasted
`src/lib.rs:612`/`633` (length from `body.as_bytes()`), `617-619`/`635-637`/`658-660` (`if let Some(timeout) = self.upload_timeout(..) { builder = builder.timeout(..) }`)
**Refactor:** add `fn with_upload_deadline(&self, builder, length: Option<u64>) -> RequestBuilder` and `fn known_length(body: &Body) -> Option<u64>`, or fold both into `Deadline::Upload` from H2.

### M2. Auth is split across three sites, and the state is redundant
`src/lib.rs:367-368` (`auth` and `token_file` both stored), `382-388`, `402-424` (static headers per request), `522-527` (token header per attempt)

`Client` stores `auth: Auth` *and* `token_file: Option<Arc<TokenFile>>`, which is derived from the same variant. Open-mode headers (including `groups.join(",")`) are rebuilt on every request. `request()` has a `TokenFile(_) => builder` arm whose only job is to point at code elsewhere.
**Refactor:** resolve `Auth` once at construction into an `auth.rs` type:
```rust
enum Authenticator { Static(HeaderMap), TokenFile(Arc<TokenFile>) }
impl Authenticator { fn authorize(&self, req: &mut Request, refresh: Refresh) -> Result<()> }
```
Store only that, and apply it in one place (the attempt loop). `Bearer` and `Open` both become `Static`.

### M3. Duplicated error-response mapping, plus a trait that exists only for `is_transient`
`src/lib.rs:322-330` (`Buffered::checked`), `569-578` (`Client::checked`), `334-348` (`Answer`)

The same "non-2xx → `ClientError::Api { status, error }`" rule is written twice (once from bytes, once from `Response::json`). The `Answer` trait exists only so `is_transient` can be generic over two types.
**Refactor:** add `ClientError::from_response_body(status, &[u8])` in `error.rs`, used by both. Make `is_transient` take `Result<StatusCode>` (map the outcome with `.as_ref().map(|a| a.status())` at the single call site) and delete the trait.

### M4. Wire header names duplicated between client and server
`src/lib.rs:26-31` vs `crates/mindmount-server/src/auth/open.rs:7-10`, `crates/mindmount-server/src/api/idempotency.rs:18` (and a literal in `crates/mindmount-testkit/src/lib.rs:201`)

These are protocol constants, and a rename on one side breaks the other silently.
**Refactor:** move `TENANT_HEADER`, `PRINCIPAL_HEADER`, `GROUPS_HEADER`, `SCOPE_HEADER` and `IDEMPOTENCY_KEY_HEADER` (and the `/v1/...` route paths, see L3) into `mindmount-proto` (e.g. `proto::wire`), and import them in client, server and testkit.

### M5. Query strings are built by hand
`src/lib.rs:717-723` (`list`), `901-907` (`changes`), `707` (`stat`)

Each builds a `Vec<(&str, String)>` with conditional `push`es and `to_string()`. Meanwhile the server already defines `ListQuery`, `StatQuery` and `ChangesQuery` (`crates/mindmount-server/src/api/browse.rs:23-28`, `history.rs:20`).
**Refactor:** move those query structs to `mindmount-proto` with `#[derive(Serialize, Deserialize)]` and `skip_serializing_if = "Option::is_none"`, then call `.query(&ListQuery { path, cursor, limit })`. That gives one source of truth for parameter names.

---

## Low

### L1. Bool and `Option` params that are unclear at call sites
`src/lib.rs:814` (`overwrite: bool`), `898` (`recursive: bool`), `298` (`current(force: bool)`), `714-715` (`cursor: Option<&str>, limit: Option<usize>` → `list(path, None, None)`)
**Refactor:** use two-variant enums (`Overwrite::{Replace, Fail}`, `Depth::{Recursive, Direct}`, `Refresh::{IfChanged, Always}`), or have the callers pass a request struct (as `read_batch_page` already does with `ReadBatchPrefixRequest`).

### L2. Inline range logic in `read_range`
`src/lib.rs:789-807`

The `bytes={}-{}` format with `end - 1`, the temporary `partial` flag, and the clamp with two `usize::try_from(..).unwrap_or(usize::MAX)` calls are all inline in the endpoint method.
**Refactor:** extract `fn range_header(range: &Range<u64>) -> String` and `fn slice_within(bytes: Bytes, range: &Range<u64>) -> Bytes`. The method then reads: build → send → `if 206 { bytes } else { slice_within(..) }`.

### L3. Route literals scattered through the methods
`src/lib.rs:601`, `654` (`"?append"`), `678`, `706`, `724`, `822`, `828`, `836`, `844`, `864`, `908`, `914`
**Refactor:** use named constants (`routes::MOVE`, `routes::READ_BATCH`, ...), ideally shared with the server via proto (M4), plus `fn append_url(path)` next to `file_url`.

### L4. Type mismatch forces conversion boilerplate
`src/lib.rs:206`, `857-859`

`ReadBatchPrefixRequest.max_bytes` is `u64`, but the proto `ReadBatchRequest.max_bytes` is `usize` (`crates/mindmount-proto/src/api.rs:191`), while `inline_max_bytes` is `u64` on both sides.
**Refactor:** align the client field type to `usize`, or make the proto field `u64` for consistency with `inline_max_bytes`, and drop the `try_from` / `unwrap_or` conversion.

### L5. Dead dependency and a leaky public surface
`Cargo.toml:11` and `src/lib.rs:23`, `605-608`, `692`

`futures` is declared but never used in `src/`. `pub use reqwest` and `read_response -> reqwest::Response` / `impl Into<reqwest::Body>` put reqwest in the public API, so a reqwest upgrade becomes a breaking change for the CLI and the mount.
**Refactor:** remove `futures`. Consider a narrow `UploadBody` / `ByteStream` newtype, or at least keep the re-export deliberate and documented as part of the API.

### L6. `read_batch_page` folds lines into a page with a mutable accumulator
`src/lib.rs:868-877`

This is minor, but it mixes the wire format (NDJSON item and summary lines) into the endpoint method.
**Refactor:** add `impl FromIterator<ReadBatchLine> for ReadBatchPage` (or `ReadBatchPage::from_lines`) in the module that owns the type, so the method ends with `.into_iter().collect()`.
# Clean-code review: `mindmount-mount` core (`src/core/*`, `src/meta.rs`)

Paths below are relative to `apps/mindmount/crates/mindmount-mount/src/`.

## Overall assessment

The module docs are unusually good: they explain *why* and link back to the spec. Naming at the domain level (`orphan`, `pending create`, `own change`, `served_etag`) is consistent, and the RAII guards (`ReadingSubtree`, `ForgetChunkFetch`) are used well.

The maintenance cost is in four places:

1. `Inner` is a god object with 22 fields. Subtree prefetch alone owns about 200 lines of `core/mod.rs`.
2. The "this mount changed X, so update inodes, meta, snapshots and the file table" bookkeeping is hand-written at every mutation site, and each site does it slightly differently.
3. `WriteState` is a bag of independent flags (`dirty`, `on_server`, `lost`, `pending`, `mode`, `handles`), with the `is_lost()` check repeated at every entry point.
4. Several hard invariants ("caller holds the InodeLock", "never pass a cached record", "only call when not orphaned") are enforced only by doc comments.

Many smaller duplications (handle insertion, `Attr::new(... true ...)`, `errno_for` + `log_failure`) add noise to every function.

---

## High

### H1. `Inner` is a god struct; subtree prefetch should be its own component
**`core/mod.rs:52-88`, `core/mod.rs:499-705`**

`Inner` has 22 fields guarded by 12 separate `std::Mutex`es. Six of them serve one feature, recursive-walk prefetch: `detector`, `snapshots`, `abandoned_subtree`, `reading_subtrees`, `subtrees_with_content` and `pages_without_content`. That feature accounts for roughly 200 of the 721 lines in `mod.rs` (`invalidate_snapshots`, `fresh_snapshot`, `prefetch_for_walk`, `subtree_recently_abandoned`, `read_subtree`, `subtree_content_is_cached`, `remember_subtree_content`, `install_snapshot`, `cache_inline_content`). A reader of `mod.rs` has to wade through prefetch policy to find the core inode and meta helpers.

**Refactor:**
- Extract a `SubtreePrefetcher` struct, in its own module `core/subtree.rs` or inside `prefetch.rs`, that owns those six fields behind one mutex.
- Give it a narrow API: `observe_opendir`, `children_of(path)`, `on_own_change(path)`.
- `MountCore` keeps one field, `subtrees: SubtreePrefetcher`.
- Apply the same treatment to `chunk_fetches` (move it into a `ChunkFetcher` alongside `fetch_chunk`/`ForgetChunkFetch` in `read.rs`) and to `released_writes` (a small `ReleasedWrites` bounded-ring type).

`mod.rs` then shrinks to the inode, meta and file-state helpers.

### H2. "Apply this mount's own change" is copy-pasted, with drift, at every mutation
**`core/write.rs:139-142`, `core/write.rs:630-641`, `core/namespace.rs:160-165`, `core/namespace.rs:261-279`, `core/mod.rs:501-507`**

Each mutation hand-sequences inode-table updates, `MetaCache::own_change`/`put_own`, `invalidate_snapshots` or `invalidate_ancestors`, and `forget_orphaned_file`. The sequences differ in ways only the author can explain:

| Site | Inodes | Ancestors / snapshots | Meta | Order |
|---|---|---|---|---|
| Exclusive create (`write.rs:139-142`) | `mark_on_server` | `invalidate_ancestors` | `record_own_meta` | |
| `after_upload` (`write.rs:639-641`) | `mark_on_server` | only `invalidate_snapshots`, not ancestors | `record_own_meta` | |
| `unlink` (`namespace.rs:160-165`) | `detach` + `forget_orphaned_file` | `invalidate_ancestors` | `own_change(path, false)` | |
| `rename` (`namespace.rs:261-279`) | `mark_on_server` + `rename` + `forget_orphaned_file` | `invalidate_ancestors` ×2 | 2 × `own_change(_, true)` | |

`invalidate_ancestors` also calls `invalidate_snapshots` internally, and it marks ancestors but not the path itself. So whether a site must also call `own_change(path)` depends on knowing the helper's internals.

**Refactor:** add a single **"apply own change" command**:

```rust
enum OwnChange { Saved(EntryMeta), Created(EntryMeta), Removed, Moved { to: FsPath } }
fn apply_own_change(&self, path: &FsPath, change: OwnChange)
```

This one function decides which caches (inodes, meta, ancestors, snapshots, file table) each kind of change touches. Each op then ends with one call. The differences between sites become visible in a single `match` instead of hiding in call order.

### H3. Remote-error mapping and logging is repeated about 10 times, with magic op labels
**`core/mod.rs:373-378`, `core/write.rs:134-137`, `core/write.rs:327-334`, `core/write.rs:584-592`, `core/read.rs:225-235`, `core/dir.rs:129-134`, `core/namespace.rs:101-108`, `core/namespace.rs:156-159`, `core/namespace.rs:322-327`**

The same closure appears each time:

```rust
.map_err(|error| { let errno = errno_for(&error, Op::X); self.log_failure("x", path, errno, &error.to_string()) })
```

Two parallel vocabularies are involved:
- `Op::Lookup/Read/Save/...` drives errno mapping.
- String labels (`"stat"`, `"load"`, `"read"`, `"list"`, `"rmdir"`, `"unlink"`, `"rename"`, `"save"`, `"create"`, `"append"`, `"buffer"`, `"release"`, `"shutdown"`) drive the error log.

They are not tied together: `get_whole` logs `"read"` but maps with `Op::Lookup`. On top of that, "the server says the version/record is gone, so invalidate the meta record" is bolted on case by case: `load_into` (`write.rs:329-332`), `download_chunk` (`read.rs:532-534`), `get_whole` (`read.rs:226-228`, for 404).

**Refactor:**
- Add `fn remote_failure(&self, op: Op, path: &FsPath, error: &ClientError) -> Errno`. Derive the log label from `Op` with `Op::label()`, which removes the string literals. Fold the "ESTALE/404 invalidates the record" rule into the helper, behind an `Op` property.
- Turn the `log_failure` errno allow-list (`mod.rs:713-716`) into a named predicate, `Errno::worth_logging()`, so the policy is visible.

### H4. `WriteState` is a flag bag; the lifecycle is implicit and the `lost` check is repeated
**`core/write.rs:121-152`, `core/write.rs:268-293`, `core/write.rs:354`, `core/write.rs:413`, `core/write.rs:499`, `core/write.rs:704`, `core/write.rs:216`**; also `core/write.rs:550-554`

`WriteState::new` builds a "clean whole-file state" and then every caller patches fields:
- `create` sets `dirty = true; on_server = false`.
- `new_write_state` patches `dirty`, `mode` or `base_etag` depending on three branches.

The meaningful states (pending-create, clean, dirty, append-only, upload-outcome-unknown, lost) are spread across `dirty`, `on_server`, `pending`, `lost` and `mode`. That allows illegal combinations, such as lost and dirty, or `pending` with nothing dirty. `if state.is_lost() { return Err(ESTALE) }` is the first line of five functions. The save condition is derived from `(base_etag, on_server)` inline in `upload_once`.

**Refactor:**
- Add **named constructors** on `WriteState`: `pending_create(buffer)`, `exclusive_created(ino, buffer, etag)`, `truncated(...)`, `append_only(base_size, ...)`, `loaded(etag, ...)`.
- Add `WriteState::save_condition() -> WriteCondition`.
- Add a guard accessor, `async fn lock_live(state: &AsyncMutex<WriteState>) -> Result<MutexGuard<'_, WriteState>, Errno>`, that does the `lost` check once.
- Longer term, collapse `dirty/on_server/pending/lost` into a `SaveStatus` enum (`Clean | Dirty | NeverUploaded | OutcomeUnknown(PendingUpload) | Lost`).

### H5. The "caller holds the InodeLock" invariant is enforced only by comments
**`core/write.rs:242`, `core/write.rs:410-411`, `core/write.rs:435`, `core/write.rs:495-498`, `core/namespace.rs:286`, `core/namespace.rs:299`, `core/mod.rs:459`**

`commit`, `truncate_buffer`, `truncate_closed_file`, `join_write_state`, `settle_pending_upload`, `upload_pending_create` and `forget_orphaned_file` all say "the caller holds the InodeLock". Nothing checks it. `install_write` is likewise only safe under the lock (`write.rs:154-156`). The documented lock order (InodeLock, then the WriteState tokio mutex, then the std mutexes) is also comment-only.

**Refactor:** use a **proof-token / typestate parameter**. Have these functions take `&InodeGuard`, or a `Held<'_>` that exposes `ino()`, and `debug_assert_eq!(guard.ino(), state.ino)`. The compiler then enforces "locked first". Taking the WriteState lock through a method on that guard (`held.lock_write(&state)`) also encodes the lock order.

### H6. `upload_once` and `after_upload` each do too much; a bool parameter hides a key distinction
**`core/write.rs:523-595` (73 lines), `core/write.rs:601-642`**

`upload_once` does all of the following in one function:
- decides to switch to whole-file;
- picks a retry key;
- builds two different requests;
- records `pending`;
- classifies the result;
- detects a replayed older upload by comparing SHAs;
- marks the state lost;
- fetches conflict detail;
- logs.

It returns a 3-tuple `(result, sent_len, sent_sha)` from a `match` whose arms do I/O.

`after_upload` takes `buffer_is_this_version: bool`, which reads as `!replayed_older` at the call site. It then mixes append-buffer trimming, content-cache insertion, file-table updates, inode marking, snapshot invalidation and meta recording (the H2 bookkeeping again).

**Refactor:**
- Split the request side into `send_append(state, path, key) -> Attempt` and `send_whole(state, path, key) -> Attempt`, with `struct Attempt { result, sent_len, sent_sha }`.
- Classify the response into `enum UploadOutcome { Saved(EntryMeta), ReplayedOlder(EntryMeta), Rejected, Failed { outcome_unknown: bool } }` and `match` on that.
- Replace the bool with `enum SavedCopy { MatchesBuffer, Older }`.
- Let `after_upload` update only `WriteState`, and hand everything else to `apply_own_change` (H2).

---

## Medium

### M1. `rename` is 110 lines; its decision table is buried inside I/O
**`core/namespace.rs:171-281`**

The function mixes eight stages: validation, lock-set computation, settling uploads, target probing, the source/target compatibility matrix (`namespace.rs:227-247`), dispatch on origin (`namespace.rs:249-260`, which calls `move_on_server` in two identical arms), and inode/meta bookkeeping. The `(overwrite, target_if_match): (bool, Option<String>)` pair is then passed as two loosely related parameters to `move_on_server`. The public `no_replace: bool` is also unclear at the call site.

**Refactor:**
- Extract the matrix into a pure function `fn replace_plan(target: Target, source_is_dir: bool) -> Result<Replace, Errno>`, with `enum Replace { No, IfMatch(Option<String>) }`. That function is unit-testable without a server.
- Collapse the origin dispatch: `if origin == PendingCreate { upload }; if origin != LocalFolder { move }`.
- Replace `no_replace: bool` with a `RenameFlags` or `enum IfExists { Replace, Fail }`.

### M2. Orphan handling is a scatter of special cases, not one concept
**`core/lookup.rs:53-55`, `core/lookup.rs:85-90`, `core/write.rs:403`, `core/write.rs:506-516`, `core/write.rs:723-760`, `core/shutdown.rs:74`, `core/namespace.rs:346`, `core/namespace.rs:356-362`, `core/mod.rs:352-359`, `core/mod.rs:460-475`**

"Is this inode still attached to its path?" is asked in about ten forms:
- `is_orphaned`
- `attached_origin`
- `own_attr` (compares inos)
- `forget_orphaned_file` (`is_none_or(orphaned)`)
- tuple patterns like `Some((path, _, false))` and `Some((path, Origin::PendingCreate, false))` in `release_write`
- inline lookups of `(path, orphaned)` in `commit`.

Each bug fix appears to have added one more.

**Refactor:** add a single query, `fn binding(&self, ino) -> Binding`, with:

```rust
enum Binding { Attached { path: FsPath, origin: Origin }, Orphaned, Unknown }
```

Every site matches on that enum. `release_write`'s triple becomes readable, `commit` and `save_for_shutdown` share one "orphan → nothing to save" rule, and `attached_origin` becomes `binding(ino)` filtered by path.

### M3. Two parallel "own changes" logs with different lifetimes
**`meta.rs:24-37` and `meta.rs:70-101` (`MetaCache.own_changes`: HashMap, 120 s, amortised prune)** vs **`core/mod.rs:93-98` and `core/mod.rs:525-528` (`Snapshots.own_changes`: Vec, freshness window, pruned on every push)**

Both answer the same question, "did this mount change path P after time T?", for two consumers (meta answers and subtree snapshots). They are fed from different call sites, `own_change` and `invalidate_snapshots`, which must be kept in sync by hand (see H2).

**Refactor:** make one `OwnChangeLog` type (path → `{at, subtree}`, amortised prune) owned by the core. Have it expose `changed_since(path, t)` and `changes_since(t)`, and consult it from both `MetaCache::is_outdated` and `install_snapshot`. A single `apply_own_change` (H2) writes to it once.

### M4. Comment-enforced "server answer only" contract on `record_meta`; `fetch_meta` loop
**`core/mod.rs:292-304`, `core/mod.rs:363-396`, `meta.rs:53-68`**

`record_meta` says "never pass a record read from the cache: storing restarts its freshness". `fetch_meta` has a two-attempt loop that ends in `unreachable!()`, with a three-way settle (`put_at` / `absent_at` / `latest`) written inline against the cache lock.

**Refactor:**
- Introduce a newtype, `ServerAnswer { meta: Option<EntryMeta>, sent_at: Instant }`, that only `Remote` responses can construct, and make `MetaCache::apply(path, ServerAnswer) -> Settled` the only way in. Settled is `enum Settled { Stands(Option<EntryMeta>), Outdated }`.
- Rewrite `fetch_meta` as `for _ in 0..STAT_ATTEMPTS { if let Stands(x) = ... { return Ok(x) } } Ok(last_answer)`, without `unreachable!`.

### M5. Bool parameters in `MetaCache`
**`meta.rs:72` (`own_change(path, subtree: bool)`), `meta.rs:129-137` (`changed_since(change, exact: bool)`)**

Call sites read `own_change(&ancestor, false)` and `own_change(&from, true)`. Inside `is_outdated`, a closure's `exact` flag inverts meaning against `subtree`.

**Refactor:** split the method into `own_change(path)` and `own_subtree_change(path)`, or pass an `enum Scope { Path, Subtree }`. Replace the closure with a named method, `OwnChange::outdates(sent_at, scope)`.

### M6. Virtual-inode branching is spread across every op; `render_status` is misplaced
**`core/read.rs:41-44`, `core/write.rs:393`, `core/lookup.rs:24-34`, `core/lookup.rs:48`, `core/lookup.rs:173-177` (`_ =>` fallthrough treats any unknown ino as the status file), `core/dir.rs:20-30`, `core/dir.rs:188`, `core/namespace.rs:384-390`**

`matches!(ino, STATUS_DIR_INO | ERRORS_FILE_INO | STATUS_FILE_INO)` and similar checks appear in six ops. `render_status` and `dirty_buffer_count` live in `lookup.rs`.

**Refactor:**
- Add `enum VirtualNode { StatusDir, ErrorsFile, StatusFile }` with `from_ino` and `from_name` constructors.
- Add a `core/virtual_fs.rs` module that owns lookup, getattr, open, listing and rendering for it.
- Each op starts with `if let Some(v) = VirtualNode::from_ino(ino) { return self.virtual_xxx(v) }`.

### M7. `getattr` for the root has accumulated three bolt-on fallbacks
**`core/lookup.rs:57-79`**

Root-only branches are interleaved with the general path:
- "down → background refresh";
- `Ok(None) if ino == ROOT_INO`;
- `Err(EIO|ETIMEDOUT) if ino == ROOT_INO`.

Each has its own comment justifying it.

**Refactor:** extract `async fn getattr_root(&self) -> Entry`. It should be infallible by construction: the root is always a folder, so it uses the last known record or a default. It would contain the unreachable-server policy in one place, and `getattr` would no longer need `ino == ROOT_INO` guards.

### M8. `FileState` mutated through Law-of-Demeter chains
**`core/write.rs:158-164`, `core/write.rs:284-290`, `core/write.rs:631-637`, `core/write.rs:664-670`, `core/read.rs:281-287`, `core/read.rs:308-312`, `core/write.rs:75-82`**

The pattern `self.inner.files.lock().unwrap().entry(ino).or_default().served_etag = ...` appears six times. Whether `served_etag`, `cached.1` and `kernel_version` stay consistent is left to each caller.

**Refactor:** make a `FileTable` type, a wrapper around `Mutex<HashMap<Ino, FileState>>`, with intention-revealing methods: `note_served(ino, key, etag) -> KernelCopy`, `set_cached(ino, key, etag)`, `base_etag(ino, current)`, `install_write`, `live_write`, `forget_if_orphaned`. Also consider whether `served_etag` can be derived from `cached`/`kernel_version` instead of being stored separately.

---

## Low

### L1. Repeated construction boilerplate with an unexplained `true`
**`Attr::new(ino, kind, 0, SystemTime::now(), true, self.owner())`** appears 8 times (`mod.rs:343`, `mod.rs:410-417`, `write.rs:167-174`, `lookup.rs:116-123`, `lookup.rs:178-185` with `false`, `dir.rs:36`, `namespace.rs:48-55`). The bare `true`/`false` is `can_write`.

**Fix:** add `fn local_attr(&self, ino, kind, size) -> Attr`, and give the `can_write` argument an `enum Access { ReadWrite, ReadOnly }`.

### L2. Handle insertion and `Opened` literals are duplicated
`new_fh()` plus `handles.lock().insert(...)`, followed by `Opened { fh, keep_cache: false, direct_io: false }`, appears at `read.rs:52-64`, `read.rs:138-148`, `read.rs:288-300`, `read.rs:341-353`, `write.rs:224-240` and `write.rs:175-181`/`197-201`.

**Fix:** add `fn insert_handle(&self, Handle) -> u64` and the constructors `Opened::fresh(fh)` and `Opened::keeping_cache(fh, keep)`.

### L3. Duplicate read-source enum
**`core/read.rs:82-111`**

`read()` defines a local `enum Source` that mirrors `ReadSource`, only to clone it out of the lock.

**Fix:** derive `Clone` on `ReadSource` (all its fields are `Arc`s), and add `Handle::read_source(&self) -> Result<ReadPath, Bytes>` so that `read` is a lookup plus a dispatch.

### L4. Inconsistent "path for logging" fallback
`path_of(ino).unwrap_or_else(|_| config.root.clone())` appears at `write.rs:96-98`, `write.rs:345-347` and `read.rs:393-395`. `shutdown.rs:88` uses `FsPath::root()` instead, so it logs `/` rather than the mount root.

**Fix:** use one `fn path_for_log(&self, ino) -> FsPath`.

### L5. `write()` mixes released-handle diagnostics into the hot path
**`core/write.rs:343-352`**

An `inspect_err` closure does table lookup, path resolution and error recording inline.

**Fix:** extract `fn report_write_after_release(&self, fh)`.

### L6. `fetch_whole` nests three levels to handle "304 but evicted"
**`core/read.rs:186-212`**

**Fix:** extract `fn reuse_or_refetch(cached, ...)` or `fetch_unconditional`, so that the `NotModified` arm is one line.

### L7. Anonymous tuples for domain records
These fields hide their meaning at use sites (`.0`, `|(_, evictions_before)|`):
- `Snapshots.own_changes: Vec<(Instant, FsPath)>`
- `abandoned_subtree: Option<(FsPath, Instant)>`
- `subtrees_with_content: Vec<(FsPath, u64)>`
- `released_writes: VecDeque<(u64, Ino)>`
- `FileState.cached: Option<(ContentKey, String)>`
- `kernel_version: Option<(Uuid, i64)>`

**Fix:** use small named structs (`AbandonedRead { root, at }`, `CachedVersion { key, etag }`), or reuse `ContentKey` for `kernel_version`.

### L8. `shutdown`'s triple-nested `Result` match
**`core/shutdown.rs:42-52`**

`Ok((task, Ok(Err(_)) | Err(_)))` and a separate `Err(panicked)` arm both end in `record_unsaved`.

**Fix:** add a helper that flattens a `JoinSet` result into `(task_id, Result<Saved, ()>)`, leaving two arms.

### L9. Test seams in the production struct
`pages_without_content` (`mod.rs:82-83`, `mod.rs:608-612`), `chunk_fetches_in_flight` and `tracks_file_state` add state and branches to production paths only for tests.

**Fix:** gate them with `#[cfg(any(test, feature = "test-seams"))]`, or expose them through the counters that `RequestCounts` already provides.

---

### Not a style issue, but worth a look
`commit` (`write.rs:511-516`) silently clears `dirty` and `pending` for an orphaned inode and returns `Ok`. `release_write` then skips the "discarded at release" log because the inode is orphaned. Dropping unsaved bytes of an unlinked file is by spec, but the silent clear inside `commit` is easy to misread. That is another reason for the single orphan rule in M2.
# Clean-code review: mindmount-mount edges (adapter, runner, remote, support modules)

Scope: `apps/mindmount/crates/mindmount-mount/src/{adapter,runner,remote,buffer,attr,config,content,errno,inodes,lib,locks,names,notify,prefetch,status,workdir}.rs` and `tests/` helpers. `src/core/` and `meta.rs` were read for context only; findings that land there are flagged.

## Overall assessment

The crate is in good shape. Names are mostly intent-revealing, nearly every tunable is a named and documented constant, comments explain *why*, and the core/adapter split keeps FUSE types out of the logic. Maintenance cost sits in four places:
1. The FUSE adapter repeats the same spawn-then-reply boilerplate in every handler.
2. `runner::run` hides its real shutdown sequence (a second save pass and an early return) behind a step table.
3. Adding a request kind means editing six parallel places in `remote.rs`.
4. A few invariants are enforced only by convention: `WriteState` size publishing, `Health` field combinations, and the string/`Op` error-label pair.

No glaring correctness bugs were found. One dead match arm is noted (L3).

---

## High

### H1. Every adapter handler re-implements "spawn → call core → match → reply" — `adapter.rs:172-485`
Fourteen handlers repeat `let core = self.core.clone(); self.spawn(async move { match core.X().await { Ok(v) => reply.Y(..), Err(e) => reply.error(fuse_errno(e)) } })`. Six of them (`lookup` 173-178, `mkdir` 257-262, `unlink` 268-273, `rmdir` 279-284, `create` 372-381, `rename` 339-347) also carry a `match name { Ok(name) => core.x(..).await, Err(errno) => Err(errno) }` block only to move a name error into the task. `reply_empty`/`reply_entry`/`reply_attr` (134-153) are three hand-written copies of one idea. `readdir` and `readdirplus` (503-506, 528-531) repeat the result match a fourth way.
**Refactor:**
- Validate names before spawning, with an early return: `let name = match name_of(name) { Ok(n) => n, Err(e) => return reply.error(fuse_errno(e)) };`.
- Add a small trait, `trait Respond<T> { fn send(self, value: T); fn fail(self, errno: Errno); }`, implemented for `ReplyEmpty`/`()`, `ReplyAttr`/`Entry`, `ReplyEntry`/`Entry` and `ReplyEntry`/`Lookup`, `ReplyData`/`Bytes`, `ReplyOpen`/`Opened`, `ReplyWrite`/`u32`, `ReplyCreate`/`(Entry, Opened)`, and `ReplyDirectory`/`()`.
- Add one helper: `fn respond<T, R: Respond<T> + Send + 'static>(&self, reply: R, call: impl Future<Output = Result<T, Errno>> + Send + 'static)`.

Each handler then shrinks to one or two lines, e.g. `self.respond(reply, async move { core.unlink(parent.0, &name).await })`. A trait is enough; no macro is needed.

### H2. `runner::run` does everything, and the shutdown "state machine" hides its real sequence — `runner.rs:37-120`
`run` is about 85 lines. It clears a stale mount, builds the runtime, core and session, spawns the FUSE thread, waits for the ending, then shuts down.
- **The step table is misleading.** `shutdown_steps` (162-167) suggests a declarative sequence, but `Step::AwaitLoop` (91-114) contains a second save pass, a `shutdown_background()` and an early `return Ok(())` from `run`. The real sequence is "Detach? → Save → AwaitLoop → (LateSave + abandon loop)", and the last part is not in the table.
- **The tests check the wrong thing.** The unit tests at 279-292 only check a constant slice, not the behaviour.
- **Hidden coupling.** `ending == Ending::Unmounted` is re-checked inside `AwaitLoop` (93) to avoid re-polling a finished oneshot.
- **Duplicated logging.** The save-and-log block is copied (84-89 and 104-109).

**Refactor:**
- Split into `mount(...) -> Mounted { runtime, core, fuse_loop, loop_ended }` and `Mounted::shut_down(self, ending)`.
- Write the shutdown as straight-line named calls: `if ending == Signalled { detach_or_log() }`, then `save_buffers(deadline, "flushed dirty buffers")`, then `match self.await_fuse_loop(ending) { LoopEnded => join, StillInUse => { save_buffers(budget.remaining_capped(LATE_SAVE_DEADLINE), "...after the first save pass"); abandon() } }`.
- Drop `Step`/`shutdown_steps`, or keep them only if every step, the late save included, is a real variant.

### H3. Remote-failure → errno → error log is a three-argument ritual with two parallel vocabularies — `errno.rs:42-67` (call sites in `core/`)
At least seven call sites write `self.log_failure("list", path, errno_for(&error, Op::List), &error.to_string())`: `core/dir.rs:129`, `core/read.rs:229`, `core/mod.rs:373`, `core/namespace.rs:102,157`, `core/write.rs:135,328`. The operation is named twice, once as a free string label and once as `errno::Op`. The two have already drifted: `core/read.rs:229-232` logs `"read"` with `Op::Lookup`, and `"rmdir"` uses `Op::List`. The string labels are also unchecked; a typo creates a new label in the errors file.
**Refactor:** add one helper next to `log_failure`: `fn remote_failure(&self, label: FailureLabel, op: Op, path: &FsPath, error: &ClientError) -> Errno`. `FailureLabel` is a small enum with `as_str()`, which replaces the `&str` in `ErrorLog::record` (`status.rs:34`). Call sites shrink to `.map_err(|e| self.remote_failure(Label::Unlink, Op::Delete, &path, &e))`. This touches core, so coordinate with the core reviewer.

### H4. Adding a request kind means editing six places — `remote.rs:23-89, 199-247` (+ `core/lookup.rs` status format)
`RequestKind`, `Counters` (nine `AtomicU64` fields), `RequestCounts` (nine `u64` fields), `counter()`, `counts()`, `total()` and `since()` each list the nine kinds by hand. `render_status` lists them a seventh time. Forgetting one place compiles fine for `total()`/`since()` only by luck of field-init exhaustiveness.
**Refactor:**
- Give `RequestKind` `const ALL: [RequestKind; 9]` and a `fn label(self) -> &'static str`.
- Store `counters: [AtomicU64; RequestKind::ALL.len()]` indexed by `kind as usize`.
- Make `RequestCounts([u64; N])` implement `Index<RequestKind>`, and write `total`/`since` as iterators.
- Have the status line iterate `RequestKind::ALL`.

Tests read `counts.stat` today; they would read `counts[RequestKind::Stat]`.

---

## Medium

### M1. A test-only seam sits on the production request path — `remote.rs:100-197`, `core/mod.rs:223-238`
On every request, `Remote::call` locks a `Mutex<Option<Arc<Hold>>>`, clones it and filters it. `Hold`, `hold`, `hold_answers`, `MountCore::hold_requests/hold_answers/chunk_fetches_in_flight` are all public API "that production mounts never create". `Hold.answers: bool` (105) is a bool flag whose meaning ("hold after the answer instead of before the send") is only recoverable from its doc comment.
**Refactor:**
- Gate the seam behind `#[cfg(any(test, feature = "test-seams"))]`. Integration tests enable the feature through a self dev-dependency.
- Replace `answers: bool` with `enum HoldPoint { BeforeSend, AfterAnswer }`.

### M2. `Health` stores derivable, overlapping state, and "server answered" is classified twice — `remote.rs:91-98, 214-231`
`reachable: bool`, `failed_at: Option<Instant>`, `last_success` and a pre-formatted `last_error` string (timestamp baked in, 227) must be read together. `core/lookup.rs:100` derives "known down" as `!health.reachable && health.failed_at.is_some()`, because `reachable == false` also means "never contacted".
Separately, `record` treats `status 0..=499` as "the server answered" (219-221), while `core/write.rs:35 outcome_unknown` treats `>= 500 | Timeout | Http` as "may not have been applied". These are near-complements of one concept, written twice.
**Refactor:**
- Replace the flags with `enum Reachability { Unknown, Reachable { since: DateTime<Utc> }, Unreachable { at: Instant, wall: DateTime<Utc>, error: String } }` plus `fn is_known_down()`. Format the timestamp at render time.
- Add `ClientError::server_answered()` (or `is_server_failure()`) in `mindmount-client` and use it in both places.

### M3. `WriteState` relies on a convention to stay consistent — `buffer.rs:189-209`
The doc says "code that replaces `buffer` or `mode` directly calls `publish_size`". The fields are `pub`, and core assigns `state.mode = …` and `state.buffer = …` directly at `core/write.rs:272, 423, 488-490, 615`, sometimes with a `publish_size()` immediately after and sometimes later. `dirty`, `on_server`, `pending` and `handles` are also mutated freely (22 direct writes in core).
**Refactor:** make `buffer` and `mode` private. Expose intent-named transitions that publish themselves: `start_append(base_size)`, `replace_with_whole(buffer)`, `rebase_append(base_size)`, `mark_saved(etag)`. `publish_size` becomes private. This touches core; coordinate.

### M4. Four copies of the "walk the buffer 1 MiB at a time" loop — `buffer.rs:80-94, 98-107, 111-121, 143-152`
`copy_from`, `append_from`, `drop_front` and `sha256` each hand-roll `while offset < len { read_at(offset, COPY_CHUNK_BYTES as u32) …; offset += chunk.len() }`, with repeated `as u32` / `as u64` casts.
**Refactor:** add `fn chunks_from(&self, start: u64) -> impl Iterator<Item = io::Result<Bytes>>` (or `for_each_chunk(start, |chunk| …)`). Then `append_from`, `drop_front` and `sha256` each become a few lines, and the chunk size and casts live in one place.

### M5. Content-cache LRU bookkeeping is duplicated, and an anonymous tuple needs a comment — `content.rs:44, 91-97, 136-144`
`entries: HashMap<ContentKey, (u64, u64)>, // (size, last use tick)` has a comment explaining *what*. The "bump clock, move the key in `by_last_use`" sequence appears in both `get` (92-97) and `store` (137-143).
**Refactor:**
- Add `struct CachedEntry { size: u64, last_use: u64 }`.
- Add `impl Index { fn next_tick(&mut self) -> u64; fn touch(&mut self, key) -> Option<()>; fn insert(&mut self, key, size) }`, so `get` and `store` read as "touch" and "insert then evict".

### M6. "File size from `EntryMeta`" is implemented three times, two different ways — `attr.rs:119-122`, `core/write.rs:43-45`, `core/read.rs:73`
`attr.rs` uses `size_bytes.and_then(|s| u64::try_from(s).ok()).unwrap_or(0)`. `write.rs` and `read.rs` use `size_bytes.unwrap_or(0).max(0) as u64`.
**Refactor:** add one `pub fn file_size(meta: &EntryMeta) -> u64` in `attr.rs` (or a method on `EntryMeta` in `mindmount-proto`) and use it at all three sites.

### M7. `MountConfig::apply` has ad-hoc, inconsistent validation — `config.rs:94-135`
The same `if ms == 0 { return Err("… must be greater than 0".into()) }` appears three times. `negative_ttl_ms` accepts 0, and `max_in_flight` is silently clamped with `.max(1)` (126) while the others are rejected. Errors are bare `String`s.
**Refactor:**
- Type the settings: use `Option<NonZeroU64>` / `Option<NonZeroUsize>` in `MountSettings` so serde rejects zero with a field-named error, and `apply` becomes plain assignments.
- Alternatively, add a `fn positive(name, value) -> Result<u64, String>` helper and apply one policy (reject) to `max_in_flight` too.

---

## Low

### L1. The block size constant is defined twice — `adapter.rs:27` vs `core/lookup.rs:16`
`BLOCK_SIZE = 4096` and `STATFS_BLOCK_SIZE = 4096`. Define one `attr::BLOCK_SIZE` used by both `statfs` and `file_attr`. While there, name the nlink literals at `adapter.rs:93` (`DIR_NLINK = 2`).

### L2. `negative_attr` builds a dummy `Attr` with `ino: 0`, then overrides `ino` with `NEGATIVE_INO` — `adapter.rs:103-116`
The override is redundant. Construct the `FileAttr` directly, or give `Attr` an explicit `Attr::negative()` constructor, so the intent ("an all-zero placeholder") is in one place.

### L3. A dead match arm, and an error mapping in the wrong module — `errno.rs:61`, `names.rs:104-110`
- `ClientError::Http(e) if e.is_timeout()` cannot match: `mindmount-client/src/lib.rs:156-163` converts every timeout to `ClientError::Timeout` before `Http` is constructed. Remove the arm.
- `join_errno` (a `PathError → Errno` mapping) lives in `names.rs` and reaches back with fully qualified `crate::errno::Errno` paths. Move it to `errno.rs` next to `errno_for`.

### L4. The public surface is wider than its users, and one helper sits in the wrong module — `lib.rs:4-22`, `runner.rs:29-33`
- Every module is `pub`, but `buffer`, `content`, `inodes`, `locks`, `prefetch`, `status` and `meta` are not used outside the crate (the CLI uses `config` and `runner`; tests use `attr`, `core`, `errno`, `names`, `notify`, `remote`, `workdir`). Make the unused ones `pub(crate)` so rustc flags dead code.
- `runner::process_owner` is a CLI-default concern sitting in a Linux-only FUSE module. Move it to the CLI.

### L5. Runner readability — `runner.rs:23-27, 75, 103, 125-140`
- `std::time::Duration` / `std::time::Instant` are fully qualified about 10 times; import them.
- `signalled_at` is also taken after an external unmount; rename it `shutdown_started`.
- Wrap the budget arithmetic (`late_save_deadline`) in a tiny `ShutdownBudget { started, total }` with `remaining()`, so the call site reads as intent rather than arithmetic.

### L6. An anonymous tuple and a first-iteration trick in prefetch — `prefetch.rs:17, 139-167`
- `run: Option<(FsPath, usize, Instant)>` should be `struct Walk { root, opendirs, last_seen }`; it is then destructured as `(root, count, last)`.
- `insert_with_ancestors` uses `entry.take()` so the first loop iteration differs. Insert the real entry under its parent first, then loop over ancestors inserting implicit folders, which removes the `Option` juggling.

### L7. Sibling `Remote` methods take inconsistent parameter shapes — `remote.rs:295-365`
- `put` takes a `WriteCondition`, while `delete` takes `if_match: Option<String>` and converts it internally.
- Both build `WriteOptions` field by field with `media_type: None` instead of `..WriteOptions::default()`.
- `move_path(.., overwrite: bool, ..)` is a bare bool.

Accept `WriteCondition` everywhere, use `..Default::default()`, and consider `enum OnExisting { Replace, Fail }` (the adapter already computes `no_replace` from `RENAME_NOREPLACE` at `adapter.rs:338`, which then becomes `overwrite` further down).

### L8. Inode literal duplicated — `inodes.rs:48-57, 73-82`
The same `Inode { path, kind, origin: Server, orphaned: false, last_attr: None }` is written twice. Add `Inode::on_server(path, kind)`.

### L9. Test helpers are duplicated across test files — `tests/`
- **Open-mode builders.** `OpenMode { write: true, ..default }` exists as `write_mode` in `write.rs:13`, `namespace.rs:12` and `failures.rs:12`, as `write_only` in `append.rs:230` (the same file also has `append_mode`), and inline in `common/mod.rs:188,197`. `append_mode` is duplicated in `write.rs:21` and `append.rs:12`. Add `OpenMode::write_only()`, `OpenMode::append_only()` and `OpenMode::write_truncate()` next to the existing `OpenMode::read_only()` (`attr.rs:152`), or in `tests/common`.
- **Name listing.** The "opendir → readdir(0) → names → releasedir" helper is triplicated: `dirs.rs:8 names`, `namespace.rs:597 listed_names`, `prefetch.rs:137 list_names`. Move it to `Harness::list_names(ino)`.
- **Kernel read size.** `128 * 1024` appears in `common/mod.rs:135` and `prefetch.rs:52`. Use one `KERNEL_READ_BYTES` const in `common`.
- **Path parser.** `fn p(raw) -> FsPath` is redefined in 6 unit-test modules (`attr`, `inodes`, `names`, `prefetch`, `meta`, `core/dir`). This is minor; a shared `#[cfg(test)] pub(crate) fn path()` would remove it.
- **Cache folder.** `common::unreachable_core` (`common/mod.rs:242`) makes its cache folder under `std::env::temp_dir()` and never cleans it, unlike `Harness::over`, which uses `tempfile::tempdir()`.
