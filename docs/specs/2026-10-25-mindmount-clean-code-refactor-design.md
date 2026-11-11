# mindmount clean-code refactor: design

**Status:** approved by the user on 2026-10-25 ("go for it").

**Source:** the clean-code review in `2026-10-25-mindmount-clean-code-review.md`. It gives the file:line evidence for every item below. Item numbers match the solutions list the user approved.

## Goal

Remove the structural debt the review found in `apps/mindmount` while leaving behaviour unchanged. The debt is:

- the same steps copied by hand instead of shared;
- domain values stored as strings;
- oversized modules and structs;
- rules enforced only by comments;
- unclear bool parameters;
- duplicated test helpers.

Behaviour changes are limited to the four "behaviour items" (32–34).

## Binding rules

1. **No wire or API behaviour change.** Status codes, JSON shapes and header names stay as they are. The OpenAPI document changes only where an item below names the change.
   - Exceptions: items 32 and 34 (client request timeouts; CLI flag rejection and `put` output).
2. **External config keys do not change.** This covers file keys and `MINDMOUNT_*` env vars (for example `MINDMOUNT_LIMITS__LIST_MAX`). Regrouping `Limits` must keep the flat keys, using `#[serde(flatten)]`.
3. **Mount performance is unchanged.** The e2e benchmark's request-count asserts must still pass:
   - 0 requests to re-read a 50 MB file;
   - 0 requests to `stat` a cached file;
   - 3 requests for an editor save;
   - 1 request for an append;
   - metadata-only repeat walks.
4. **Mount lock order is unchanged:** InodeLock → WriteState tokio mutex → std mutexes. A std mutex is never held across an await.
5. **Every task leaves the workspace green:**
   - `cargo fmt --all --check`;
   - `cargo clippy --all-targets -- -D warnings`;
   - `cargo test --workspace`;
   - for mount and CLI changes, also `docker/dev/linux-check.sh`.
6. **Mount behaviour is checked in Docker, never on the host Mac.** The full e2e suite (`docker/mount-e2e/run.sh --bench`) runs after the mount tasks and at the end.
7. **Follow the house style:** match the surrounding code, comments only for non-obvious *why*, named constants, and early returns.

## Solutions

### mindmount-proto

1. **`NodeKind` and `ChangeOp` enums in proto.**
   - Serde uses `snake_case`, matching today's strings exactly.
   - An optional `sqlx` feature derives `sqlx::Type` (text, snake_case).
   - `ChangeEntry.op` and `VersionEntry.op` become `ChangeOp`.
   - The server's own `ChangeOp` is deleted in favour of proto's.
2. **One definition of the wire contract**, in `proto::wire`:
   - header-name constants;
   - a `routes` module;
   - the query structs `ListQuery`, `StatQuery` and `ChangesQuery` (`Serialize + Deserialize`, with `skip_serializing_if = "Option::is_none"`).

   The server deserializes these structs and the client sends them with `.query(&..)`.
3. **Remove duplicated response and request state.**
   - `truncated_reason: Option<TruncatedReason>` is the only stored state, with `is_complete()`. `complete` stays on the wire, emitted by a custom `Serialize` so the two can't disagree.
   - Mutually exclusive request fields become one enum: `ReadBatchTarget` / `LookupTarget`, or the existing fields plus a validating constructor if an untagged enum would change the JSON shape. The client's `ReadBatchPrefixRequest` workaround goes away.

### mindmount-server: storage

4. **`store/locking.rs::with_locked_retry`.**
   - Signature: `with_locked_retry<T>(state, tenant, target: LockTarget<'_>, op: &'static str, body: impl AsyncFnMut(&mut Transaction<'_, Postgres>, &Resolved) -> AppResult<T>) -> AppResult<T>`.
   - It replaces the 13 copied loops and the 4 hand-written lock variants. `LockTarget` has a variant per lock shape.
   - The "kept changing" error message includes `op`.
5. **Typed `NodeKind` / `ChangeOp`** through sqlx, replacing about 30 string comparisons. Use `match` where several kinds branch.
6. **An `Access<'a> { tenant, caller, perms: PermCache }` context.** Permission checks become methods on it, and the `_cached` / non-cached twin functions merge.
7. **Module split:**
   - `locking.rs`;
   - `preconditions.rs` (one `Precondition::check`);
   - `write.rs` (`write_locked`, orphan cleanup);
   - `media.rs`;
   - `batch/{read, write, lookup}.rs`;
   - `stored_path` moves into `node.rs`.
8. **Link-target visibility** is checked once, by `Access::can_see_target(&Node)`. The target columns are loaded with the node.

   Related cleanups in the storage layer:
   - named constructors for `ChangeRecord`;
   - enums instead of unclear parameters: `WriteKind::{Replace, Append}`, `Deadline`, `SnapshotPolicy`;
   - `store/budget.rs` for the search time budget;
   - delete the dead duplicate `LINKS_INTO_SUBTREE_SQL`;
   - no `StatusCode` in the storage layer.

### mindmount-server: API and auth

9. **Extractors.**
   - `Tenant { id, caller }`.
   - `Mutation { tenant, ctx, idempotency_key }`, which checks the `fs:write` scope.
   - `FsPathParam(FsPath)` (parse plus `check_requested_path`).

   Token-scope checks live only in extractors; per-node ACL checks stay in the storage layer.
10. **One read pipeline and one write path.**
    - Reads: one `read_file(.., ReadTarget::{Live, Snapshot})` with no nested `Result`.
    - Writes: one `ingest_and_commit(.., WriteKind)` for put and append.
11. **Business rules out of handlers.**
    - `browse::list` and `browse::stat` move to the storage layer.
    - `admin::put_settings` validation becomes `TenantSettings::validate()`, and its SQL moves to `store::settings`.
    - `readable_ids` moves to `tenancy`.
12. **`Limits` grouped into sub-structs.**
    - Keys stay flat (rule 2).
    - Durations become `Duration` where the key name already carries its unit, through a serde helper, so the external value is unchanged.
    - Each sub-struct has its own `validate()`, and the test calls the real validation.
13. **Smaller items.**
    - **Issuer keys:** `enum IssuerKeys` with an error when both kinds are set. This is a validation change: a config that sets both used to load. Rule: reject it at startup with a clear message, since silently ignoring one was wrong.
    - **Single authentication:** the concealment middleware puts `Caller` in request extensions, and the extractor reuses it.
    - **Dead field:** delete `AppError::redacted`. Remove the field from proto's `ApiError` only if it is never serialized; otherwise keep it as is.
    - **Duplicated helper:** `open.rs` reuses `text_header`.
    - **Repeated utoipa annotations:** shared response sets.

### mindmount-client

14. **One implementation per write.** `put`, `delete` and `move_path` become one-line wrappers over the `_with` forms.
15. **One send path.**
    - `Call { retry: Retry, deadline: Deadline::{Metadata, Upload{length}, Stall} }` passed to `send(builder, call)`.
    - Every endpoint declares its own `Call`, which fixes item 32.
16. **Split `attempts`** into:
    - `AuthState::apply`;
    - `AuthState::reload_after_401` (a one-time reload);
    - a `RetryPolicy::backoff()` iterator;
    - `Retry::when_keyed(Option<Uuid>)` plus an `.idempotent(key)` builder extension.
17. **Split the crate into modules:** `config`, `auth`, `transport`, `error` (with `ClientError::from_response`) and `endpoints/*`.
    - Wire constants come from proto.
    - Remove the unused `futures` dependency.
    - Add a `range_header` helper.
    - The public API stays source-compatible (re-exports from `lib.rs`).

### mindmount-mount: core

18. **Split up `Inner`.** Extract `SubtreePrefetcher`, `ChunkFetches`, `FileTable` (methods named for what they do) and `ReleasedWrites`.
19. **One command for the mount's own changes.**
    - `OwnChange` enum plus `apply_own_change(path, change)`, which updates inodes, meta, ancestors, snapshots and the file table in one fixed order.
    - One `OwnChangeLog` replaces `MetaCache.own_changes` and `Snapshots.own_changes`.
20. **One remote-failure helper.**
    - `remote_failure(op: Op, path, &ClientError) -> Errno` maps the errno, invalidates on ESTALE or not-found, and logs.
    - The log label comes from `Op::label()`.
    - All copied call sites use it.
21. **State and lock types.**
    - **Write lifecycle:** `SaveStatus` enum plus `lock_live()`; `UploadOutcome` enum.
    - **Lock rule:** an `&InodeGuard` proof parameter wherever "caller holds the InodeLock" is required today.
    - **Orphans:** one `binding(ino) -> Binding` query.
    - **Virtual nodes:** a `VirtualNode` enum.
22. **Smaller items in core.**
    - `rename`'s decision table becomes a pure `replace_plan` with unit tests.
    - `getattr_root()` cannot fail.
    - `Scope::{Path, Subtree}` replaces the `MetaCache` bool parameter.
    - A `Fresh<EntryMeta>` newtype for `record_meta`.
    - Helpers: `local_attr` and the `Opened::fresh` / `Opened::keeping_cache` constructors.
    - Named structs instead of anonymous tuples.
    - Test seams behind a `test-seams` feature, which integration tests enable through a self-referencing dev-dependency.

### mindmount-mount: adapter, runner and support modules

23. **One reply helper.** A `Respond<T>` trait plus `respond(reply, future)`, with names validated before spawning.
24. **A straight-line shutdown.**
    - `shut_down()` runs named steps in order: `detach_lazily`, `save_open_files`, `wait_for_fuse_loop`, `save_late_writes` (with `Deadlines::late_budget()`), then `log_shutdown`.
    - Tests drive it with a fake core.
    - The timing is unchanged.
25. **A `request_kinds!` table** generates the enum, the counters, the labels and the status-file lines.
26. **Smaller items.**
    - `buffer.rs`: one `chunks_from` iterator.
    - `WriteState` keeps `buffer` and `mode` private, changed only through named transitions.
    - `Health` derives reachability from two timestamps.
    - `content.rs`: one `Lru` helper.
    - One `attr::file_size`.
    - One block-size constant.
    - Drop the dead `Http` timeout arm.
    - `pub(crate)` where nothing outside uses an item.
    - `Hold` behind `test-seams`.

### mindmount-cli, mindmount-testkit, e2e

27. **Command pattern for subcommands.** A `Run` trait per subcommand; the migrate, keys and token code moves into `commands/*`; token mint uses `#[command(flatten)] MintArgs`.
28. **`Auth::open(tenant)` plus builder methods**, used everywhere, tests included.
29. **CLI parsing and output.**
    - `FromStr` for `FsPath`, used for clap path arguments.
    - `grep -l -c` is rejected (`conflicts_with`).
    - `put` prints `version unknown` when the version is missing.
    - `DEV_*` constants.
    - `ttl: u32`.
30. **Build `tests/common` on testkit.**
    - `TestApp::spawn_with` delegates to `TestServer::spawn`.
    - Delete the duplicated `link` / `restrict`.
    - One `p()` helper, in testkit.
    - SQL fixtures are bound, not interpolated, and named `db_*`.
    - `make_carrier` uses the API where possible.
31. **e2e Python.**
    - `BenchResult` dataclass.
    - Shared `request_counts` and `editor_save` helpers.
    - `PAST_FRESHNESS_SECONDS` instead of `1.1`.
    - The two fsx tests become one parametrized test.

### Behaviour items

32. **Client request timeouts.** `edit`, `glob`, `changes` and `write_batch` get the metadata deadline. `grep`, whose results stream, gets the stall deadline. A test against a server that never answers proves each call fails with `ClientError::Timeout`.
33. **Mislabelled log** at `core/read.rs:229`: the label and the `Op` must agree. Item 20 makes this structural.
34. **CLI fixes** for `grep -l -c` and `put` "version 0" (item 29).
