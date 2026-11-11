# mindmount quality review: evidence

This file is the permanent evidence for `docs/specs/2026-11-07-mindmount-quality-pass-design.md`. It copies in the findings of a code-quality review of the mindmount Rust workspace, so a later implementer does not need the temporary source reports. All findings were verified against `main` at commit 0bc86d4 on 2026-11-07. Each quality-review finding in Part A survived an independent refutation pass: a second reviewer tried to refute it, and the text below uses that reviewer's verdict (kept, narrowed or dropped). Part B holds the open findings of the second rust-skills pass, filtered by an audit of what PR #3 already fixed.

## Summary

**Part A: quality-review findings kept (after the second review)**

| Crate | Prefix | Test findings | Design findings | Total |
|---|---|---|---|---|
| proto and testkit | `P-` | 3 | 2 | 5 |
| server production | `SS-` | 0 | 6 | 6 |
| server tests | `ST-` | 11 | 6 | 17 |
| cli and client | `CC-` | 4 | 5 | 9 |
| mount | `M-` | 7 | 4 | 11 |
| **All** | | **25** | **23** | **48** |

Dropped by the second review: 3 whole findings (P-T01, SS-D04, ST-T12). Several kept findings were narrowed (see their Cost/confidence lines).

**Part B: open rust-skills findings, by theme**

| Theme | Count |
|---|---|
| 1: test code | 18 |
| 2: clean code, production | 23 |
| 3: Rust rules, production | 55 |
| **All** | **96** |

Part B counts exclude 5 duplicates that point to another finding. Per report: client-cli 18, mount-core 12, mount-rest 12, server-api 16, server-store 23, tests 15. The "Introduced by PR #3" section adds 5 items (4 test or rules items with a theme, 1 out of scope).

## Part A: quality-review findings

Each finding has an ID (crate prefix plus the original ID) and these fields: Where, What, Evidence, Action, Cost/confidence. The Cost/confidence line starts with the verdict of the independent second review (KEEP or DOWNGRADE). Where a verdict narrowed a finding, the text below is the narrowed version and uses the verdict's corrected facts. Findings the second review dropped are listed at the end of Part A.

Cost scale: S is under an hour, M is a few hours, L is a day or more.

### mindmount-proto and mindmount-testkit (prefix `P-`)

The testkit has no tests of its own, so every test finding here is in proto.

#### P-T02 Five wire query tests assert the same two library facts and miss most wire names
- **Where**: `crates/mindmount-proto/src/wire.rs:97-158` (`tree_query_leaves_out_unset_limits`, `stat_query_encodes_the_path`, `list_query_omits_absent_fields`, `list_query_encodes_present_fields`, `changes_query_omits_absent_fields`).
- **What**: Duplicate coverage of library behaviour. Each test checks that `serde_urlencoded` skips `None` and percent-encodes `/` on a struct with plain derives.
- **Evidence**: Five tests assert the same two facts: `None` is left out and `/a` becomes `%2Fa`. The structs carry no serde attributes on serialization (`ChangesQuery.recursive` has `#[serde(default)]`, which only affects deserialization). Client and server use the same structs (`crates/mindmount-client/src/endpoints/tree.rs:16,28`; `crates/mindmount-server/src/api/browse.rs:25,41`; `crates/mindmount-server/src/api/search.rs:53`), so a field rename cannot break our own client. `per_dir` never appears in an expected string. The OpenAPI query parameters are hand-written strings that are separate from the struct (`("per_dir" = Option<usize>, Query)` at `crates/mindmount-server/src/api/search.rs:46`), so a field rename would desync the spec and nothing else would notice. Caveat on the claimed server coverage: `crates/mindmount-server/tests/it/client_routes.rs:34-39` sends `TreeQuery` with every option `None`, so it round-trips only `path`, not `depth`, `per_dir` or `limit`.
- **Action**: Strengthen and merge. Replace the five tests with one table test. For each query struct, fill every field and compare against a literal query string, which pins every wire name (`per_dir`, `node_id`, `cursor`, ...). Keep `changes_query_encodes_its_time_range_and_op` (`wire.rs:160-181`): it pins the RFC 3339 and `op` encoding, which our client never sends.
- **Cost/confidence**: KEEP. S, medium. Keeping the old tests costs only reading time.

#### P-T03 `files_pattern_extends_the_files_prefix` repeats what every file-route test exercises
- **Where**: `crates/mindmount-proto/src/wire.rs:183-186`.
- **What**: Duplicate coverage. It checks a relation between two route constants.
- **Evidence**: `assert!(routes::FILES_PATTERN.starts_with(routes::FILES_PREFIX))`. The server routes on `FILES_PATTERN` and the client builds file URLs from `FILES_PREFIX` (the server strips `FILES_PREFIX` at `crates/mindmount-server/src/api/extract.rs:150`). If they diverge, every `put`/`get` in the server `tests/it` suite fails (for example `client_routes.rs:32-33`).
- **Action**: Delete. A compile-time `const _: () = assert!(...)` is not possible because `str::starts_with` is not `const`.
- **Cost/confidence**: KEEP. S, low. The cost is noise, not risk. Low priority.

#### P-T04 `rebase` root branches are not asserted, and the root-to-root case returns an invalid path
- **Where**: test `crates/mindmount-proto/src/path.rs:364-372` (`rebases_and_compares_subtrees`); code `crates/mindmount-proto/src/path.rs:187-198`.
- **What**: Weak test. Neither root branch of `rebase` (`from.is_root()` and `to.is_root()`) is asserted.
- **Evidence**: The tests rebase only `/a/b/c` from `/a` to `/z` and `/a` from `/a` to `/z/y`. Both root branches run in production: a link to `/` reaches `try_rebase(&link.link_path, &target)` (`crates/mindmount-server/src/store/resolver.rs:191`), and a prefix read-batch at `/` reaches `.rebase(&resolved.physical, prefix)` (`crates/mindmount-server/src/store/batch/read.rs:480`). Traced by hand: `FsPath::root().rebase(&root, &p("/z"))` sets `rest = "/"`, base `"/z"`, and returns the unvalidated `FsPath("/z/")`. No caller rebases the root itself today (read.rs:409 excludes `cursor == prefix`; link and move sources are never `/`; mount `inodes.rs:216,242` rename sources are never root), so the edge is latent.
- **Action**: Strengthen. Assert `p("/a/b").rebase(&root, &p("/z")) == p("/z/a/b")`, `p("/l/x").rebase(&p("/l"), &root) == p("/x")` and `p("/l").rebase(&p("/l"), &root) == root`. Then handle `self == from == root` (return `to.clone()`) or document that it is excluded.
- **Cost/confidence**: KEEP. S, high.

#### P-D01 Three `*Wire` mirror types exist only to keep `complete` equal to `truncated_reason.is_none()` (DECIDED)
- **Where**: `crates/mindmount-proto/src/api.rs:321-356` (`GlobResponse` + `GlobResponseWire`), `:383-426` (`TreeResponse` + `TreeResponseWire`), `:449-535` (`GrepLine` + `GrepLineWire` + `GrepLine::summary`). Tests: `api.rs:609-685`. Read-batch has its own `ReadBatchSummary.complete` at `api.rs:272`.
- **What**: Duplicated logic, three copies. Each search response keeps a redundant `complete` field and needs a shadow `*Wire` type, a `From` impl and a private-field constructor.
- **Evidence**: The comment "Always truncated_reason.is_none(); kept as a field for the wire. Read is_complete" appears twice (`api.rs:326`, `:390`). `GrepLineWire` copies all three variants (43 lines) only to drop `complete` from `Summary`. About 110 lines of mirror code plus 7 tests (`api.rs:609-685`) that exist only to check the mirror. The earlier review `docs/specs/2026-10-25-mindmount-clean-code-review.md:82-90` ("P2. Redundant state") flagged the same redundancy, and the mirrors kept the duplication. Second review: the consumers are AI agents reading JSON, for whom an explicit `complete: false` is clearer than a null check, and the server spec promises it (`docs/specs/2026-10-23-mindmount-server-design.md:776`). `GrepLine::Summary { complete, .. }` is an enum variant with public fields, so the "private field" invariant does not hold there today.
- **Action**: DECIDED by the owner. Keep `complete` on the wire for glob, tree and grep. Produce it from one shared completion type, for example `Completion(Option<TruncatedReason>)` with hand-written `Serialize`/`Deserialize`, used by all three responses. Delete the three `*Wire` types, their `From` impls, `GlobResponse::new`, `TreeResponse::new`, `GrepLine::summary` and the mirror-only tests (keep tests that pin the wire shape of the shared type). Keep `is_complete()` as a reader. Read-batch (`ReadBatchSummary.complete`) is unchanged. Check first: `#[serde(flatten)]` inside the internally tagged `GrepLine`, and the utoipa schema for the shared type. The wire format and the OpenAPI snapshot must stay byte-identical, so the spec, the snapshot and the fixtures (`crates/mindmount-cli/src/commands/files.rs:349`, `crates/mindmount-server/tests/it/client.rs:335`, `crates/mindmount-server/tests/it/search.rs:443`) need no change. The server constructors (`crates/mindmount-server/src/store/tree.rs`, `crates/mindmount-server/src/store/search.rs`) switch to the shared type.
- **Cost/confidence**: DOWNGRADE (as a wire break; now decided as a no-break refactor). M, medium.

#### P-D02 An encoded `/` in a URL segment is reported as `BadEncoding`
- **Where**: `crates/mindmount-proto/src/path.rs:95-97` (`from_url_tail`); test `path.rs:320`.
- **What**: The error name hides intent. The existing `SlashInSegment` variant names exactly this case.
- **Evidence**: `if segment.contains('/') { return Err(PathError::BadEncoding); }`. `PUT /v1/files/x%2Fy` goes through `path_from_uri` (`crates/mindmount-server/src/api/extract.rs:149-151`) to `from_url_tail`, and `AppError::invalid_path` sends `error.to_string()` (`crates/mindmount-server/src/error.rs:110-111`): "path is not valid percent-encoded UTF-8", which is false for `%2F`. `join` already uses `SlashInSegment` for the same rule (`path.rs:159-160`). `SlashInSegment` reads "a path segment must not contain '/'" (`path.rs:53-54`). Nothing else matches on `BadEncoding`. The mount maps only `TooLong`/`SegmentTooLong` (`crates/mindmount-mount/src/names.rs:107`). `crates/mindmount-server/tests/it/files_write.rs:149-160` checks only `code`.
- **Action**: Return `PathError::SlashInSegment` there and update the assert at `path.rs:320`. Both variants map to `invalid_path`, so the HTTP code and the errno do not change. Only the message text changes.
- **Cost/confidence**: KEEP. S, high.

### mindmount-server production code (prefix `SS-`)

Design findings only. Tests of the server are in the next group.

#### SS-D01 `Caller.root` is a redundant flag that only `bypasses_acl` reads
- **Where**: `crates/mindmount-server/src/auth/mod.rs:57-58` (field), `:62-71` (`Caller::root`), `:73-75` (`bypasses_acl`). Struct literals that set it: `auth/open.rs:48`, `auth/jwt.rs:416`, `auth/mod.rs:69`, `crates/mindmount-server/tests/it/access.rs:17`, `tests/it/search.rs:219`, `tests/it/browse.rs:307` (all under `crates/mindmount-server/`).
- **What**: Redundant state; the type allows an invalid state. A boolean duplicates what `scopes` and `paths` already say.
- **Evidence**: The only production read is `self.root || self.scopes.admin` (`auth/mod.rs:74`). The only constructor that sets `root: true` (`Caller::root`) also sets `Scopes::all()` (so `admin` is true) and `paths: None`. `Caller { root: true, scopes: read-only, .. }` is constructible but meaningless. `rg 'caller\.root'` in `src/` finds only test asserts (`open.rs:70,83`, `jwt.rs:485`). `tests/it/access.rs:167` sets `real_root.root = true` on an RW caller in `principal_named_root_gets_no_root_powers`.
- **Action**: Delete the field. `bypasses_acl` becomes `self.scopes.admin`. `Caller::root` keeps building the all-scopes, unrestricted caller (principal `root`). Tests assert `bypasses_acl()` or `principal == ROOT_PRINCIPAL` instead of `.root`. Change the `access.rs:167` test to build with `Caller::root(...)` or an admin-scoped caller, so it still shows that only the authenticator, never the principal name, grants bypass.
- **Cost/confidence**: KEEP. S, high. Six struct literals and three test asserts change.

#### SS-D02 `CurrentContent` is a second copy of `ingest::Stored`
- **Where**: `crates/mindmount-server/src/ingest.rs:12-16` (`enum Stored { Inline(String), Blob(BlobKey) }`), `crates/mindmount-server/src/api/files.rs:598-602` (`enum CurrentContent`, identical), the match in `api/files.rs:641-644` (`load_for_append`) and `crates/mindmount-server/src/store/files.rs:48-56` (`read_text`).
- **What**: Duplicated type, and a 3-line match repeated twice.
- **Evidence**: `CurrentContent` and `Stored` have the same variants and payloads. `history.rs:450-451` already builds `Stored` for a snapshot's content. Second review: only `load_for_append` and `read_text` repeat the match. `read_text` runs its size check before `blob_object_key`, so a shared helper would add a lookup it skips today. `ContentSource`/`load_payload` (`api/files.rs:302-305`, `:430-433`) is lazy on purpose (a 304 loads nothing) and already shares `blob_payload` with snapshots.
- **Action**: Narrowed. Replace `CurrentContent` with `Stored` (consider renaming it `StoredContent` once shared). A shared `store::files::current_content(conn, tenant, &NodeRow)` helper is optional. Leave the read path alone.
- **Cost/confidence**: DOWNGRADE. S, medium.

#### SS-D03 Ingest setup is copied between `PUT`/append and `edit`
- **Where**: `crates/mindmount-server/src/api/files.rs:137-145` and `:196-204` (`ingest_limits`), `crates/mindmount-server/src/store/edit.rs:96-112`.
- **What**: Duplicated logic in two places that must change together.
- **Evidence**: Both build `IngestLimits { inline_max: settings.inline_text_max_bytes, max_file_bytes: limits.upload.max_file_bytes, part_bytes: limits.upload.upload_part_bytes, key_prefix: state.config.blobs.prefix.clone() }` field for field, then call `ingest(body, state.blobs.as_ref(), tenant, &limits, digest, &state.upload_slots)`. `key_prefix` is not a limit, so `IngestLimits` is a grab bag. The copies differ in one way: the PUT path fetches settings asynchronously (`state.settings(tenant).await?`), while `edit` already holds `settings` inside a transaction.
- **Action**: Add a sync constructor such as `IngestLimits::new(&state.config, inline_max)` and use it at both sites. An `ingest_for(state, ...)` wrapper that also fetches settings does not fit `edit`; skip it.
- **Cost/confidence**: KEEP. S, high. A new upload limit then needs one edit, not two.

#### SS-D05 The "default, cap, at least 1" page-size clamp is written seven times
- **Where**: `crates/mindmount-server/src/api/search.rs:57-71` (tree `depth`, `per_dir`, `limit`), `api/history.rs:38-41`, `store/search.rs:373-377` (glob), `store/search.rs:844-848` (grep), `store/listing.rs:294-297` (list).
- **What**: Duplicated logic, 7 copies. Defaults also come from different places: `limits.search.*_default` from config for glob and grep, but module constants `DEFAULT_LIST_LIMIT` (`listing.rs`) and `DEFAULT_CHANGES_LIMIT`/`MAX_CHANGES_LIMIT` (`api/history.rs:16-17`).
- **Evidence**: Each is `requested.unwrap_or(default).min(max).max(1)`. Second review: store `glob`/`grep` take the wire request with `limit: Option<usize>` (`crates/mindmount-proto/src/api.rs:318,446`) and `crates/mindmount-server/tests/it/search.rs:227` calls `store::search::glob` directly, so moving every clamp into handlers would widen store signatures and leave direct callers unclamped.
- **Action**: Narrowed. Add one small generic helper, for example `fn bounded(requested: Option<T>, default: T, max: T) -> T`, and use it at all seven sites. Keep each clamp in its current layer. The helper must keep `.min(max).max(1)` and must not use `clamp(1, max)`, which panics when a user-set config max is 0. Types are mixed (`u32` depth, `usize` elsewhere), so it must be generic.
- **Cost/confidence**: DOWNGRADE. S, medium-low.

#### SS-D06 `(state, tenant, caller, ctx)` travels as loose arguments (DECIDED, theme 3)
- **Where**: handler destructuring `Tenant { id: tenant, caller }` in 27 places (`crates/mindmount-server/src/api/admin.rs` 10, `api/tree_ops.rs` 4, `api/search.rs` 3, `api/history.rs` 3, `api/batch.rs` 3, `api/files.rs` 2, `api/browse.rs` 2). Store entry points with the signature `(state: &AppState, tenant: Uuid, caller: &Caller, ...)`: 28 functions, 16 followed by `request: &RequestContext` (for example `store/acl.rs:251,299,434`, `store/anchors.rs:105,179`, `store/moves.rs:304`, `store/write.rs:261`, `store/history.rs:92,355,419`, `store/batch/write.rs:97`, `api/idempotency.rs:49`; all under `crates/mindmount-server/src/`).
- **What**: Data clump. The same group of parameters travels together everywhere, and two partial bundles exist: `api::extract::Tenant { id, caller }` and `store::access::Access { tenant, caller, .. }`. `Mutation` bundles that plus `RequestContext`. The store unbundles and rebuilds them (`Access::new(tenant, caller)` at about 29 sites).
- **Evidence**: Handlers mix bundled and unbundled styles (`put_file` passes `&mutation`, `delete_file_handler` destructures it, `or_replay` takes the four pieces). Second review: `Access` (`store/access.rs:147-151`) carries a per-operation `PermCache`, so it is not a pure duplicate. `Tenant` (`api/extract.rs:25-28`) is built by scope-checking extractors in the API layer. `Caller.tenant` (a string) and `Tenant.id` (a `Uuid`) already carry the tenant twice, so settle that first.
- **Action**: DECIDED by the owner. Do it in theme 3 together with the `TenantId` newtype (see R-server-store-01). Introduce an `Operation` bundle (tenant id, caller, request context) that lives in `store/`, so the store layer owns it and the API layer builds it. Store entry points take `&Operation`. `Access` is built from it. First decide how `Caller.tenant` and `Tenant.id` relate. Do it as one mechanical change, not piecemeal.
- **Cost/confidence**: DOWNGRADE (as a standalone item; now decided as part of theme 3). M, medium. About 28 store signatures, about 30 handlers and integration tests that call store functions directly.

#### SS-D07 `item_index` is stored twice in an error and synced by hand
- **Where**: `crates/mindmount-server/src/error.rs:27` (`AppError.item_index`), `:53` (`Obstruction.item_index`), sync at `:83-89` (`obstructed_by`) and `:94-100` (`with_item_index`); the dummy `None` at `crates/mindmount-server/src/store/resolver.rs:63`; the only extension insert is in `into_response` (`error.rs:211-212`).
- **What**: Redundant state that code keeps consistent at runtime.
- **Evidence**: `Obstruction.item_index` is only read by `Obstruction::replaced_by` after the obstruction travels to the concealment middleware as a response extension. Both mutators copy the index into the obstruction, and producers fill in a dummy. `crates/mindmount-server/tests/it/resolver.rs:259,274` assert `obstruction.item_index` on the unrendered error and would need rewriting or removal.
- **Action**: Copy the index once in `AppError::into_response` (`obstruction.item_index = self.item_index` before inserting the extension). Remove the copying from `obstructed_by` and `with_item_index` and the dummy from producers. Rewrite or drop the two `resolver.rs` asserts.
- **Cost/confidence**: DOWNGRADE. S, medium. Small payoff: two sync points become one. Low priority.

### mindmount-server tests (prefix `ST-`)

All paths below are under `crates/mindmount-server/`.

#### ST-T01 Scope refusals re-asserted outside the scopes table
- **Where**: whole tests `tests/it/client_routes.rs:96-102` (`acl_needs_admin`) and `:250-262` (`admin_writes_need_admin`). Lines inside larger tests: `tests/it/acl.rs:240-256`, `:316-323`; `tests/it/anchors.rs:149-156`; `tests/it/links.rs:134-141`, `:181`; `tests/it/settings.rs:55-69`, `:154-162`; `tests/it/files_write.rs:175-183`; `tests/it/files_delete.rs:47-54`; `tests/it/batch.rs:398-399`; `tests/it/history.rs:699-704`.
- **What**: Duplicate coverage. Each is a row of the `scopes.rs` table, run again with a weaker assertion.
- **Evidence**: `tests/it/scopes.rs:137-150` has rows for every listed admin route (GET/PUT/DELETE acl, PUT anchors, POST/DELETE links, GET/PUT settings). `write_cases()` covers PUT/DELETE file, write-batch and restore with `fs:read`. `read_cases()` covers readable-ids with `fs:write`. Each row runs in JWT and open mode with `code == "forbidden"` (`scopes.rs:161-202`), and `every_routed_operation_has_a_scope_case` fails if a route has no row. The listed asserts check only the status. The two client_routes tests add no client coverage: they use the default scope `fs:read fs:write` (`client_routes.rs:20-26`, unit-tested in `src/auth/open.rs:91-97`), `acl()` and `put_anchor()` are already called by other tests, and error decoding goes through the shared `checked()` (client `transport.rs:333-339`), which `tests/it/client.rs:201` covers.
- **Action**: Delete the two client_routes tests. Delete the listed lines from the other tests and keep the rest of each test. Where a 403 is followed by a "nothing written" count (`links.rs:142-145`), delete that count with the 403. The `files_delete.rs:47-54` follow-up root delete adds nothing either, since the extractor refuses before any store call.
- **Cost/confidence**: KEEP. S, high.

#### ST-T02 Non-admin halves of "hidden link" tests are decided by the admin extractor
- **Where**: `tests/it/acl.rs:347-375` (non-admin half of `hidden_links_do_not_change_the_answer`), `tests/it/anchors.rs:180-196` (`denied` in `anchor_changes_through_a_link_apply_to_the_target`), `tests/it/links.rs:201-214` (`denied` in `links_through_a_hidden_link_need_admin_and_land_on_the_target`).
- **What**: The test name promises more than the test checks. The stored hidden link cannot affect the answer.
- **Evidence**: `AdminScope`/`AdminMutation` call `Caller::require_admin` in the extractor (`src/api/extract.rs:60-67,107-114`), which returns the fixed message "token lacks fs:admin" (`src/auth/mod.rs:93-99`) before any path is resolved. Each 403 is already a row of the scopes table (ST-T01). Second review: `acl.rs:342-343` states a design rule ("a non-admin gets the same answer whatever is stored"), and these halves are the only guard if admin rights ever become path-scoped or move into the store.
- **Action**: Optional. Delete the non-admin halves and keep the admin-through-the-link halves, or leave them as a guard for the design rule. Not a clear win.
- **Cost/confidence**: DOWNGRADE. S, low.

#### ST-T03 Restricted-token concealment scenario for PUT is copied outside `concealment.rs`
- **Where**: `tests/it/files_write.rs:427-449` (`structural_errors_outside_the_token_paths_are_not_revealed`, restricted half), against `tests/it/concealment.rs:106-120`. Related gap: `tests/it/files_write.rs:91-106` and `tests/it/concealment.rs:241-255`.
- **What**: Duplicate coverage (first part). A coverage gap (second part).
- **Evidence**: Both use the same fixture (`/shared` dir, `/shared/f.md`, link `/me/l`, token paths `["/me"]`), and the concealment test already loops `ALL_ROUTES`, which includes `Route::Put`. `concealment.rs:110-118` asserts `blocked_by_file == missing` and `403` for PUT, and `files_write.rs:439-443` asserts `code == "forbidden"` for the same request. Concealment's test has no positive control that shows the path really is obstructed. The second pair is not a duplicate: `files_write.rs:91-106` puts the carrier on the file (`make_carrier("/secret.md", ...)`), while `concealment.rs:241-255` puts it on the folder `/vault`, and concealment covers GET/DELETE/Stat only.
- **Action**: Narrowed. Delete the restricted half of `files_write.rs:427-449` and move its unrestricted `not_a_directory` control into the concealment test. Run `a_hidden_file_in_the_way_answers_not_found` over `ALL_ROUTES` (this fills the PUT, HEAD and List gap), with the file-carrier fixture of `files_write.rs:91-106` as a second fixture. Keep `files_write.rs:91-106` unless that second fixture replaces it.
- **Cost/confidence**: DOWNGRADE (narrowed to the first part; the third part was dropped, see the Dropped list). M, medium-high.

#### ST-T04 Unreadable-anchor link scenario asserted three times, fixture copied twice
- **Where**: `tests/it/links.rs:431-448` (fixture), `:450-463`, `:465-479`; `tests/it/tree.rs:162-208`.
- **What**: Duplicate coverage.
- **Evidence**: `tree.rs:167-178` repeats the `links.rs` fixture line for line (carriers on `/team`, `/team/shared`, `/vault`, `/pub`, plus links `/pub/team` and `/pub/vault`). `stat /pub/team` is 200 and `stat /pub/vault` is 404 in `links.rs:456,462`, again in `links.rs:471-472`, and again in `tree.rs:187-189`. `list /pub == ["/pub/team"]` is in `links.rs:473` and `tree.rs:190-200`.
- **Action**: Build one test, "stat, list, tree and lookup agree on links to unreadable anchors", from the shared fixture. Keep the tree walk (`tree.rs:202-207`), the `!can_write` check (`links.rs:458`) and both lookups. Delete the repeated parts and the other two tests.
- **Cost/confidence**: KEEP. S, high.

#### ST-T05 `a_retried_move_replays_the_move` is a subset of the overwriting-move test
- **Where**: `tests/it/idempotency.rs:238-252` against `tests/it/idempotency.rs:98-113`.
- **What**: Duplicate coverage.
- **Evidence**: Both record `KeyedOperation::Move { from, to }` (`src/store/moves.rs:408-418`; `overwrite` is not part of the key) and replay through `or_replay` to `NotFound` to `recall`. Both assert `(replayed.to, replayed.moved) == (first.to, first.moved)`. The overwriting test also checks the first status and the final content. The plain test does not assert the first move's status (line 243 calls `.json()` directly). A plain keyed move is also covered by `tests/it/client.rs:765` (`a_keyed_move_whose_response_is_lost_is_answered_by_the_retry`).
- **Action**: Delete `a_retried_move_replays_the_move`.
- **Cost/confidence**: KEEP. S, high.

#### ST-T06 Subtree "too small for one entry" is tested in client and server, and the server test checks the status only
- **Where**: `tests/it/client.rs:814-822` and `tests/it/batch.rs:1364-1377`.
- **What**: Duplicate coverage plus a weak assertion.
- **Evidence**: The client test re-runs the server's rule. Client wiring of `read_batch_page` is covered by `subtree_pages_follow_the_cursor`, and its error decoding by `api_errors_carry_the_server_error_body`. `batch.rs:1376` calls `error_of(response).await.0`, which reads the `code` and drops it. The 413 is a real status returned before streaming starts (`src/store/batch/read.rs:107-109`). `AppError::too_large` gives `ErrorCode::TooLarge`.
- **Action**: Delete the client test. In `batch.rs`, assert `(413, "too_large")` from the `error_of` tuple (`batch.rs:39-47`).
- **Cost/confidence**: KEEP. S, high.

#### ST-T07 Two client tests cover the same metadata-deadline timeout
- **Where**: `tests/it/client.rs:311-329` (`a_slow_metadata_call_times_out`) against `tests/it/client.rs:26-89`.
- **What**: Duplicate coverage.
- **Evidence**: Both end in `Deadline::Metadata` to `request_timeout` (client `transport.rs:216`) and assert `ClientError::Timeout` within a bound. The silent-server test already does this for `edit`, `changes` and `write_batch`. But `a_slow_metadata_call_times_out` is the matching half of `a_search_outlives_the_metadata_deadline` (`client.rs:331`): the same late-answering server shape shows that one call kind times out and the other survives, which documents the per-call deadline rule better.
- **Action**: Optional. Merge only together with ST-D05: add `fs.stat(..)` to the silent-server test and delete the slow test.
- **Cost/confidence**: DOWNGRADE. S, low.

#### ST-T08 `obstruction_travels_as_a_response_extension_and_is_not_serialized` never reads the body
- **Where**: `crates/mindmount-server/src/error.rs:263-274` (test).
- **What**: The name promises more than the test checks.
- **Evidence**: It asserts only `response.extensions().get::<Obstruction>()` and its fields. A change that serializes `link_carriers` or `node_carrier` into the JSON would pass. Second review: the body is the typed proto `ApiError` (`error.rs:198-204`), which has no obstruction fields, so a leak needs someone to add a field to a shared wire type.
- **Action**: Strengthen. Collect the body (`axum::body::to_bytes`) and assert it has no `obstruction`, `link_carriers` or `node_carrier` key. The test becomes async.
- **Cost/confidence**: DOWNGRADE. S, low-medium.

#### ST-T09 The positive-limits test iterates the production list it checks
- **Where**: `crates/mindmount-server/src/config.rs` test `limits_that_must_be_positive_are_validated`, test-only `Limits::positive_keys()` at `config.rs:189-205` (and `:765-778`).
- **What**: Circular test.
- **Evidence**: `let positive = Limits::default().positive_keys(); for limit in positive { ... set it to 0 ... expect_err }`. A limit left out of its group's `positive_limits()` is missing from both `validate` and this loop. Second review: the test is not a pure tautology. It sets `MINDMOUNT_LIMITS__<KEY>=0` through the real loader and requires the error to name the key, so a mislabelled `(key, value)` pair fails it.
- **Action**: Strengthen. Iterate a literal list (for example the `KEYS` array from `every_limits_env_key_sets_its_field` minus the keys allowed to be 0) and delete `positive_keys()`. If R-server-api-08 (`NonZero*` fields) is taken, this test and `positive_keys` go away.
- **Cost/confidence**: DOWNGRADE. S, medium.

#### ST-T10 Auth rejections asserted with `is_err()` where only one error code is correct
- **Where**: `crates/mindmount-server/src/auth/jwt.rs:496, 504, 510, 529, 545, 565, 579, 780, 809`; `src/auth/open.rs:107, 124`.
- **What**: The assertion is too weak for the value that matters.
- **Evidence**: Every JWT rejection in `JwtAuthenticator::authenticate` is `AppError::unauthenticated` (`jwt.rs:385,395,397,409`), and open-mode rejections are `invalid_request` (`open.rs:20,25-27`). `assert!(auth.authenticate(..).await.is_err())` also passes if an expired, wrong-audience or `alg: none` token starts failing as `Internal` or `Unavailable` (a 5xx with retry advice instead of a 401). Integration tests check 401 only for missing or expired tokens (`tests/it/isolation.rs:795`, `tests/it/health.rs:27`).
- **Action**: Strengthen. Assert `.unwrap_err().code == ErrorCode::Unauthenticated` (JWT) or `InvalidRequest` (open). `validate_hs256_secret` at `jwt.rs:610-611` can stay `is_err()`.
- **Cost/confidence**: KEEP. S, medium.

#### ST-T11 A list-tenant-path test drives the axum handler with a hand-built `Caller`
- **Where**: `tests/it/browse.rs:293-322` (`links_to_targets_outside_the_token_paths_are_not_listed`).
- **What**: Tied to implementation details, not behaviour. It builds `ReadScope(Tenant { id, caller })` and calls `browse::list(State(..), reader, Query(..))` directly (`browse.rs:318`).
- **Evidence**: It is the only test in the crate that calls a handler directly. Every other token-paths test, including the same-named `tests/it/tree.rs:223-272`, uses `TestApp::spawn_jwt` over HTTP. This one breaks when the extractor structs change and skips the auth layer whose `paths` claim is the point.
- **Action**: Rewrite over HTTP with `spawn_jwt` and a `paths: ["/me"]` token, as `tree.rs` does. Set the data up with a JWT admin token, because the testkit's open-mode root calls do not authenticate in JWT mode.
- **Cost/confidence**: KEEP. S, medium.

#### ST-D01 Raw `INSERT INTO nodes` fixtures are re-implemented per module
- **Where**: Dir anchor, same SQL as `tests/common/mod.rs:234-247` (`db_insert_anchor`): `tests/it/access.rs:41-47` (`add_shared_dir`), `tests/it/browse.rs:262-268` (adds `ON CONFLICT DO NOTHING`), `tests/it/resolver.rs:11-17`, `tests/it/concealment.rs:86-92`, `tests/it/files_write.rs:366-370`, `:394-398` (6 copies). Inline file row: `tests/it/resolver.rs:19-25`, `tests/it/concealment.rs:78-84`, `tests/it/browse.rs:345-348`, `tests/it/files_write.rs:399-403` (4 copies). Links with an explicit carrier: `tests/it/access.rs:50-58`, `tests/it/files_read.rs:186-193`, `tests/it/resolver.rs:27-35`, `tests/it/files_write.rs:371-376`, `:405-410`.
- **What**: Duplicated logic. Most copies also `format!` paths into the SQL string instead of binding them.
- **Evidence**: `access.rs::add_shared_dir` is byte-for-byte `db_insert_anchor("/shared")`. `resolver.rs::add_file` and `concealment.rs::add_file` are identical. Second review correction: carrier semantics are not uniform. `resolver.rs:27-35 add_link` always inherits the root's carrier, not the nearest ancestor's. `files_read.rs:172-178` is a plain root-carrier file link (`traverse = false`) that `db_insert_link` already handles, so it is not an explicit-carrier case.
- **Action**: In `tests/common`, add `db_insert_file(path)` and give `db_insert_link` an optional carrier path (`None` = nearest ancestor, today's behaviour; `Some("/")` covers `resolver.rs`). Make `db_insert_anchor` idempotent (keep the `ON CONFLICT` of `browse.rs`). Delete the local helpers and inline SQL.
- **Cost/confidence**: KEEP. M, high. Eight test files. No runtime risk.

#### ST-D02 "Enable snapshots on a folder" is written eight times; testkit `anchor()` cannot do it
- **Where**: `tests/it/jobs.rs:57-70` (`enable_snapshots`), `tests/it/history.rs:537-548` (`kept_anchor`), `:895-907` (`kept_anchor_as`, the JWT copy), `:798-808` (an inline copy of `kept_anchor_as` in the same file), `tests/it/edit.rs:115-125`, `tests/it/concurrency.rs:488-498`, `tests/it/batch.rs:363-372`, `tests/it/folders.rs:77-87`. Owner-SQL variants: `files_write.rs:239`, `resolver.rs:180`, `anchors.rs:235`.
- **What**: Duplicated logic. The testkit helper exists but hard-codes `snapshots: None` (`crates/mindmount-testkit/src/lib.rs:328-339`).
- **Evidence**: Every copy is `PutAnchorRequest { path, snapshots: Some(true) }` to `PUT /v1/anchors` and an assert. `edit.rs` and `batch.rs` do not check the response. `TestApp` derefs to `TestServer` (`tests/common/mod.rs:33-37`), so a testkit helper is reachable. The only caller of testkit `anchor` is `crates/mindmount-mount/tests/it/namespace.rs:196`.
- **Action**: Add `TestServer::snapshotted(path)` to the testkit (or a `snapshots: Option<bool>` argument on `anchor`) and use it in the open-mode copies. Quick fix: replace the inline copy at `history.rs:798-808` with the existing `kept_anchor_as`. A bearer-capable `Actor` (see R-tests-06) covers the JWT copies.
- **Cost/confidence**: KEEP. S, high.

#### ST-D03 Per-module request builders for the same routes
- **Where**: Move: `tests/it/moves.rs:18` (`move_as`), `:27` (`mv`), `:404` (`move_with_token`), `:467` (`conditional_move`, `move_as` plus `target_if_match`), `tests/it/concurrency.rs:150`, `tests/it/history.rs:33`. Stat: `tests/it/links.rs:38`, `tests/it/batch.rs:49`, `tests/it/edit.rs:311` (`batch.rs:49` and `edit.rs:311` are the same `stat`), `tests/it/browse.rs:34`, the `tree.rs:181` closure. Admin "status with token": `acl.rs:392`, `anchors.rs:215`, `links.rs:228`, `concealment.rs:51`.
- **What**: Duplicated logic. `Actor` offers only `put_text`/`get_file`/`delete_file` (`tests/common/mod.rs:377-398`), so every module writes its own builders.
- **Evidence**: `moves.rs` alone has three move builders for one body type. `idempotency.rs:48/52` add an `Idempotency-Key` header through `keyed(...)`, so a helper that returns a `Response` cannot serve them. `concealment.rs`'s `Route` arms belong to its table.
- **Action**: Narrowed. Add `Actor::{stat, list, move_path(&MoveRequest), edit(&EditRequest)}` returning `reqwest::Response` and delete the local copies in `moves.rs`, `concurrency.rs`, `history.rs`, `links.rs`, `batch.rs`, `edit.rs`. Leave `idempotency.rs` and the `concealment.rs` arms out (or have the helper return a `RequestBuilder`). With a bearer-capable `Actor` (R-tests-06) the four `status_with_token` copies collapse too. Do it module by module.
- **Cost/confidence**: DOWNGRADE. M, medium.

#### ST-D04 Scope strings are redefined in eight modules
- **Where**: `const ADMIN_SCOPE` in `tests/it/acl.rs:10`, `anchors.rs:9`, `links.rs:10`, equal to `common::ADMIN_SCOPES` (`tests/common/mod.rs:442`). `"fs:read fs:write"` as `WRITER_SCOPE` in `batch.rs:13`, `edit.rs:9`, `folders.rs:10`, `moves.rs:7`; as `READ_WRITE` in `concealment.rs:18`, `scopes.rs:19`; and as `const RW` in `access.rs:39` (a seventh copy the first review missed).
- **What**: A duplicated magic value.
- **Action**: Add `pub const READ_WRITE_SCOPES` next to `ADMIN_SCOPES` in `tests/common/mod.rs` and import both everywhere.
- **Cost/confidence**: KEEP. S, high.

#### ST-D05 `client.rs` starts a local HTTP stub five different ways
- **Where**: `tests/it/client.rs:244-246` (in `stub`), `:317-319`, `:337-339`, `:502-504`, `:672-674` (in `lossy_proxy`).
- **What**: Duplicated logic. Each is `TcpListener::bind("127.0.0.1:0")`, `format!("http://{addr}")`, `tokio::spawn(axum::serve(listener, app))`.
- **Evidence**: The silent server at `client.rs:28` and the one at `:435` bind without `axum::serve`, so they stay hand-written.
- **Action**: Add one `async fn serve(router: Router) -> String` and use it at the five sites.
- **Cost/confidence**: KEEP. S, high.

#### ST-D06 `make_carrier` is a DB-bypass fixture with a name that hides it
- **Where**: 66 calls of `make_carrier(path, &[("user", X, true, true)])` across 13 modules (`tests/it/batch.rs` 13, `browse.rs` 8, `moves.rs` 8, `concealment.rs` 7, `links.rs` 6, `access.rs` 5, `files_write.rs` 5, `edit.rs` 4, `files_read.rs` 4, `tree.rs` 3, others 1). Definition `tests/common/mod.rs:109-111`, `:139-162`.
- **What**: Two fixtures for one arrangement: `make_carrier` (DB) and the testkit's `restrict(path, user)` (API, used 36 times).
- **Evidence**: Second review: the evidence overstated the difference. `make_carrier` creates the dir anchor when none exists and mirrors `make_carrier_locked` (`src/store/acl.rs:72-104`). The real differences are the missing audit row (`set_acl` records a change, `store/acl.rs:276-282`) and the API's `FollowFinal::Yes` link-following. Some single-user read-write calls are states the API path differs on (a carrier on a file: `files_write.rs:94`, `:183`). `restrict` is open-mode only, and a swap risks changing `changes` counts.
- **Action**: Narrowed. Rename `make_carrier` to `db_make_carrier` to match `db_insert_*`, so the bypass is visible at the call site. Do not mass-replace it with `restrict`.
- **Cost/confidence**: DOWNGRADE. S, low.

Minor notes (not ranked, from the first review):
- `crates/mindmount-server/tests/it/batch.rs:505` `an_edit_body_above_the_default_json_limit_reaches_the_app` tests `/v1/edit` and belongs in `edit.rs`.
- `crates/mindmount-server/tests/it/browse.rs:83-92` repeats the cursor loop that `all_pages` (`browse.rs:175-186`) already implements.
- `crates/mindmount-server/tests/it/client.rs:356-358` `token_path()` temp files are removed by hand at the end of each test, so they leak on a failing assert (same class as R-tests-11).

### mindmount-cli and mindmount-client (prefix `CC-`)

#### CC-T01 The text output of grep, glob, log, versions and restore is asserted nowhere
- **Where**: `crates/mindmount-cli/tests/it/every_command.rs:71-75`, `:96-118` (the only text-mode check); formatters `crates/mindmount-cli/src/commands/search.rs:84-120`, `crates/mindmount-cli/src/commands/history.rs:59-96`; flag mapping `search.rs:38-46` (`grep_output`).
- **What**: Weak assertion. The test reaches real code but checks only that stdout is not empty in text mode.
- **Evidence**: `every_command.rs` checks `ran.stdout.is_empty() == (case.text == Empty)`. `crates/mindmount-cli/tests/it/basics.rs:31-45` checks grep, glob and log in `--json` only. `crates/mindmount-cli/tests/it/files.rs:96-104` only counts `versions` lines. No unit test exists for `GrepResults`, `GlobResponse`, `ChangesResponse` (including its `<redacted>` branch, `history.rs:62-65`) or `VersionsResponse`. `grep -l` and `grep -c` are never sent to a server (`search.rs:115-135` tests only that clap rejects both together), so a swapped `GrepOutput::Count`/`Files` would pass.
- **Action**: Add pure unit tests like `tree_indents_by_depth_and_marks_folders` (`crates/mindmount-cli/src/commands/files.rs:338`): grep `path:line:text`, `path:count`, bare `path`; glob one path per line; log `time\tactor\top\tpath` with a `None` path printing `<redacted>`; versions' five columns. Add one assertion each for `grep -l` and `grep -c` in an integration test or a unit test of `grep_output`. See also R-tests-09 (snapshot testing).
- **Cost/confidence**: KEEP. S, high.

#### CC-T02 The client `Auth` tests check setters; the header mapping they feed is untested
- **Where**: `crates/mindmount-client/src/auth.rs:177-221` (3 tests); untested logic `crates/mindmount-client/src/transport.rs:188-209` (`Client::request`, `:197-207` for the header rules).
- **What**: Tests of trivial setters while the behaviour they exist for has no test.
- **Evidence**: `open_defaults_to_root_without_groups_or_scope` and `builders_set_their_field_on_open_mode` compare the fields just set. The real rule is in `request()`: `groups.join(",")`, groups header omitted when empty, scope header. No test sends groups or a scope through the client. `with_groups` is reached only through testkit `open_auth` (`crates/mindmount-testkit/src/lib.rs:250-256`), always with `&[]` (callers: `TestServer::client` and `crates/mindmount-mount/tests/common/mod.rs:70,90`). `with_scope` has no caller outside `auth.rs:199,219`. `builders_leave_other_modes_alone` enshrines the silent no-op flagged by R-client-cli-09. `request` is `pub(crate)`, so a unit test in `transport.rs`'s `mod tests` (line 382) can call `.build()` and inspect headers.
- **Action**: Replace the three tests with one in `transport.rs`'s `tests`: `Client::new("http://x", Auth::open("t").as_principal("ann").with_groups(["a","b"]).with_scope("fs:read")).request(Method::GET, "/").build()`, asserting the four headers (`x-mindmount-groups == "a,b"`). A second case with `Auth::open("t")` asserts only the tenant header. A third with `Auth::Bearer` asserts `Authorization: Bearer ...`. Delete `builders_leave_other_modes_alone`. If CC-D05 drops `with_scope`, leave the scope case out.
- **Cost/confidence**: KEEP. S, high.

#### CC-T03 `anchor_set_turns_snapshots_on` repeats `every_command`'s setup, and two tests bypass `anchor set` with a stale reason
- **Where**: `crates/mindmount-cli/tests/it/admin.rs:89-110` (the deleted test is at `:97-110`), `crates/mindmount-cli/tests/it/cat.rs:40-55`, `crates/mindmount-cli/tests/it/files.rs:78-87`.
- **What**: Duplicate coverage (snapshot half) and a stale comment.
- **Evidence**: `every_command.rs:46-58` already runs `anchor set /w --snapshots on`, puts twice and reads the last version; `snapshot_count` (`:125-139`) covers the snapshot half. `cat.rs:40/46` says "the admin API is used directly here because `anchor set` arrives in Task 7", but `anchor set` exists, and `files.rs:80` uses the same client call without a comment. Second review: `admin.rs:109` is the only test that pins the exact key `{"anchor_removed": "/n"}`, which `README.md:146-147` documents. `output.rs:179` pins only `deleted`, and `every_command`'s `--json anchor rm` only checks that the output parses (`every_command.rs:110`), so renaming the `AnchorRemoved` variant (`output.rs:123-128`) would pass every other test.
- **Action**: Narrowed. Move the `anchor_removed` assertion into an existing test (for example `every_command`, or next to `unlinked` in `admin.rs:93`), then delete `anchor_set_turns_snapshots_on`. In `cat.rs` and `files.rs`, replace `fs.server.client().put_anchor(..)` with `fs.run(&["anchor", "set", "/n", "--snapshots", "on"]).await.ok()` and drop the stale comment.
- **Cost/confidence**: DOWNGRADE. S, medium.

#### CC-T04 `a_path_argument_must_be_a_valid_fs_path` re-tests the argument's type parser
- **Where**: `crates/mindmount-cli/src/commands/files.rs:307-311`. Related, to keep: `crates/mindmount-cli/src/commands/token.rs:84-101`.
- **What**: Tests type behaviour with an `is_err()`-only assertion.
- **Evidence**: `ls`'s argument is `path: FsPath` (`files.rs:22`), and `FsPath::parse("/a/../b")` is tested in `crates/mindmount-proto/src/path.rs:289`. The CLI-level outcome (`ls relative` exits 2) is in `crates/mindmount-cli/tests/it/basics.rs:66-71`. Second review: `mint_rejects_a_ttl_that_does_not_fit_a_u32` (`token.rs:84-101`) is a regression guard for an earlier bug (`docs/specs/2026-10-25-mindmount-clean-code-review.md:224`, "C9. `ttl: i64` accepts negatives"; the refactor chose `u32`). Reverting to `i64` would still compile at `token.rs:52`, and only this test's `-1` case would catch it. `mount_root_must_be_a_valid_fs_path` (`main.rs:180`) also stays.
- **Action**: Narrowed. Delete only `a_path_argument_must_be_a_valid_fs_path`. Keep the `ttl` test, and optionally tighten it to assert the error kind (`ValueValidation` or `InvalidValue`) instead of `is_err()`.
- **Cost/confidence**: DOWNGRADE. S, medium.

#### CC-D01 `Text` impls write notices straight to stderr, outside the printer
- **Where**: `crates/mindmount-cli/src/commands/files.rs:274-279` (lines 275, 278), `search.rs:102`, `:115-117` (116), `history.rs:74-76` (75); contract at `crates/mindmount-cli/src/output.rs:1-2`, `:12-15`.
- **What**: A function doing two jobs. `text(&self, out)` renders to `out` and also prints to the process's stderr.
- **Evidence**: 5 `eprintln!` calls inside `Text::text`. `eprintln!("results truncated: {reason:?}")` is written three times (tree, grep, glob), with a Debug name. They bypass `out`, so `output::tests::printed` cannot see them, and no test asserts any notice. This contradicts the module doc at `output.rs:1-2`.
- **Action**: Give `Text` a second method with a default, `fn notices(&self) -> Vec<String> { Vec::new() }`, and have `Printer::print` write them to stderr in text mode. One helper `truncated_notice(reason)` serves tree, grep and glob (fixing the `{:?}` once). Notices become unit-testable. `--json` is unaffected.
- **Cost/confidence**: KEEP. S-M, high. Medium value: nothing is broken today.

#### CC-D02 `Text for CatFile` and `Text for Vec<CatFile>` exist only to satisfy a trait bound
- **Where**: `crates/mindmount-cli/src/commands/cat.rs:72-85`; the only `print` calls are in the `if printer.is_json()` block, `cat.rs:123-131`.
- **What**: Dead code that misdescribes behaviour.
- **Evidence**: Text-mode `cat` streams raw bytes (`stream_to_stdout`, `cat.rs:116`). In the JSON branch `render` always takes `write_json` (`output.rs:55-60`), so `text` is never called. `Printer::print` takes `&dyn Output`, which needs `Serialize + Text`. The cat unit tests (`cat.rs:158-181`) use `serde_json::to_value`, not `printed`, so a `print_json` helper breaks none of them.
- **Action**: Add `Printer::print_json<T: Serialize>(&self, value: &T)` (what `write_json` already does), call it from `cat`, and delete both `Text` impls.
- **Cost/confidence**: KEEP. S, high.

#### CC-D03 Auth selection is written twice
- **Where**: `crates/mindmount-cli/src/commands/mod.rs:64-71` (`Connection::client`); `crates/mindmount-cli/src/mount.rs:53`, `:78-85` (`auth`).
- **What**: Duplicated logic in two places that must change together.
- **Evidence**: Both map `token: Some(t) => Auth::Bearer(t.clone())`, `None => Auth::open(tenant)`. The mount copy is Linux-only, so a macOS build would not flag a mismatch. Second review: `Client::new(connection.server.clone(), auth)` at `mount.rs:53` is already a one-liner, so a `client_with` adds nothing.
- **Action**: Narrowed. Add only `Connection::auth(&self) -> Auth`, and in mount use `args.token_file.clone().map_or_else(|| connection.auth(), Auth::TokenFile)`. `a_token_file_wins_over_a_token` keeps covering it.
- **Cost/confidence**: DOWNGRADE. S, high on facts; low payoff.

#### CC-D04 Every endpoint must remember `.checked()` after `send`
- **Where**: `crates/mindmount-client/src/endpoints/files.rs:133-135`, `:168-171`, `:220-223`, `crates/mindmount-client/src/endpoints/admin.rs:77-79`, `crates/mindmount-client/src/transport.rs:346`, `:356` (6 checked call sites); the one unchecked use is `endpoints/files.rs:186-190` (`get_if_changed`, which needs the 304).
- **What**: The unsafe path is the default. A new endpoint that forgets `.checked()` treats a 4xx/5xx as success (`delete` would return `Ok(())` on 404).
- **Evidence**: `send` returns an unchecked `Buffered`. All current call sites are correct, and streaming goes through its own `stream_from` and `checked` (`files.rs:155-163`). Second review: the check must stay outside the attempt loop. `is_transient` (`transport.rs:139-149`) retries only `Ok(answer)` with a 5xx status. If `checked()` ran inside the `send` closure, a 5xx would become `Err(ClientError::Api)`, which is not transient, and server-error retries would silently stop.
- **Action**: Narrowed. Rename the current `send` to `send_unchecked` (used by `get_if_changed`) and make `send(..) = send_unchecked(..).await?.checked()`, applied after `attempts` returns.
- **Cost/confidence**: DOWNGRADE. S, high on facts; low payoff today.

#### CC-D05 Open-mode builders allow a request the server rejects; `with_scope` has no caller
- **Where**: `crates/mindmount-client/src/auth.rs:46-62`; server rule `crates/mindmount-server/src/auth/open.rs:22-29`; testkit `open_auth(principal: Option<_>, groups)` at `crates/mindmount-testkit/src/lib.rs:250`.
- **What**: A type that allows invalid states, plus an API with no user. (This is the same issue as R-client-cli-09, which is skipped in Part B in favour of this entry.)
- **Evidence**: `Auth::open("t").with_groups(["a"])` (no principal) compiles and sends `x-mindmount-groups`. The server answers `invalid_request: x-mindmount-groups and x-mindmount-scope require x-mindmount-principal`. `with_scope` has no non-test caller in the workspace. `with_groups` is only called with an empty list. Testkit `open_auth` also expresses "groups without a principal", although every caller passes `&[]`. `Auth::Bearer("t".into()).as_principal("ann")` compiles and silently returns the bearer auth unchanged (`auth.rs:34-62`, enshrined by the test at `:214-221`).
- **Action**: Pick one option together with CC-T02. Option 1: split into `pub struct OpenIdentity { tenant, principal, groups, scope }` with the builders on it, `Auth::Open(OpenIdentity)`, and a typed `Auth::open_as(tenant, principal)` builder that alone has `with_groups` and `with_scope`. Then the CC-T02 test covers both headers. Option 2 (smaller): drop `with_scope` until a caller needs it, and also drop the scope branch at `transport.rs:205-207` and CC-T02's scope case.
- **Cost/confidence**: KEEP. S-M, medium. Public API change with no external users. Testkit, CLI and mount tests touch it.

### mindmount-mount (prefix `M-`)

All paths below are under `crates/mindmount-mount/`.

#### M-T01 One of two append tests in `write.rs` duplicates `append.rs`, and the append tests live in two modules
- **Where**: `tests/it/write.rs:643` (`an_append_handle_sends_one_append_with_only_the_new_bytes`) against `tests/it/append.rs:35` (`appending_to_a_large_file_sends_only_the_new_bytes_in_one_request`) and `append.rs:57`. Related, to keep and move: `tests/it/write.rs:670` (`a_lost_append_response_is_replayed_not_applied_twice`), `append.rs:159`.
- **What**: Duplicate coverage. Append tests live in two modules (`write.rs` has a "// Appends (`>>`)" section at `:640`).
- **Evidence**: `write.rs:643` and `append.rs:35` have the same arrange (open with `append_mode()`, write at the current size, flush, release) and assert `(Append, Put/Get, Range...) == (1, 0, 0, 0)` plus server bytes. They differ only in file size, and size does not pick a branch (`src/core/write.rs:340-344`, `new_write_state` takes `start_append` for any size when `mode.append && !mode.read`). `write.rs:670` is not covered by `append.rs:159`: `append.rs:159` writes `c\n` before the fsync, which makes the handle dirty anyway. A regression where fsync with no new bytes skips the pending replay would pass `append.rs:159`. Only `write.rs:670`'s `Append == 1` count catches it, because the dropped response was applied on the server so the bytes still read `a\nb\n`.
- **Action**: Narrowed. Delete only `write.rs:643`. Keep `write.rs:670` and move it to `append.rs`. Move the rest of the `write.rs` append section (`:691` seek, `:713` reader, `:734` large append) into `append.rs`, so all append tests live in one module.
- **Cost/confidence**: DOWNGRADE. S, high for `:643`.

#### M-T02 "Recovered" lookups asserted with `is_ok()`, which a `NotFound` passes
- **Where**: `tests/it/failures.rs:64`, `:82-85`.
- **What**: A vacuous `is_ok()` where the value matters.
- **Evidence**: `assert!(h.core.lookup(ROOT_INO, "a").await.is_ok());` after `proxy.set(Mode::Pass)`. `/a` and `/b` exist on the server (`:56`, `:71-72`). `Lookup::NotFound` is an `Ok` variant (`src/attr.rs:64-69`), so a regression that cached the failure as absence still passes.
- **Action**: Strengthen. Assert `matches!(.., Ok(Lookup::Found(_)))` on both lines, as `failures.rs:226-229` already does for the status file.
- **Cost/confidence**: KEEP. S, high.

#### M-T03 `!reachable()` cannot fail, because it is also true before any request
- **Where**: `tests/it/remote.rs:45` (`an_unreachable_server_is_reported_and_fails_fast`).
- **What**: A vacuous assertion. The claim "is reported" is never checked.
- **Evidence**: `assert!(!remote.health().reachable());`. `Health::reachable` returns `false` for `(None, _)` (`src/remote.rs:206`), the state before any request. The `assert!(remote.stat(..).await.is_err())` at `:43` accepts any error. A refused connection reaches the `Err(error)` arm of `Remote::record` (`remote.rs:340-353`) and the error is `ClientError::Http` (`crates/mindmount-client/src/error.rs:26-34`).
- **Action**: Strengthen. Assert `remote.health().is_known_down()` (true after a failure with no success; `remote.rs:211-213`) and that the error is `ClientError::Http(_)` rather than any `Err`. `last_failure.is_some()` adds nothing once `is_known_down()` is asserted.
- **Cost/confidence**: KEEP. S, high.

#### M-T04 "Not on the server" asserted as `stat(..).is_err()`, so any error passes (13 sites)
- **Where**: `tests/it/failures.rs:166`; `tests/it/namespace.rs:35, 93, 114, 279, 326, 359, 523, 695`; `tests/it/write.rs:30, 169, 293, 572`.
- **What**: Weak assertion. These are the main checks of "never recreated", "nothing uploaded" and "left nothing on the server".
- **Evidence**: `assert!(h.api().stat(&p("/f.txt")).await.is_err());` (`namespace.rs:114`). `h.api()` is a direct server client, not routed through the proxy (`tests/common/mod.rs:111-113`). A missing path gives `ClientError::Api { status: 404, .. }` (`crates/mindmount-client/src/error.rs:37-43`), the predicate `errno::is_not_found` uses (`src/errno.rs:126`). A non-404 error on an existing path is not a realistic way to pass wrongly.
- **Action**: Cleanup. Add `Harness::server_lacks(path) -> bool` in `tests/common/mod.rs` using `matches!(.., Err(ClientError::Api { status: 404, .. }))` and use it at the 13 sites.
- **Cost/confidence**: DOWNGRADE. S, low. The value is removing 13 copies and stating intent, not catching regressions.

#### M-T05 `errors_keep_their_number` checks libc and fuser, not our code
- **Where**: `src/adapter.rs:643-647`.
- **What**: Tautology; tests a library.
- **Evidence**: `assert_eq!(fuse_errno(Errno::ESTALE).code(), libc::ESTALE)`. The constants are `Errno(libc::$name)` (`src/errno.rs:11`) and `fuse_errno` is `FuseErrno::from_i32(errno.0)` (`adapter.rs:74-76`). The test only round-trips an integer through fuser.
- **Action**: Delete.
- **Cost/confidence**: KEEP. S, high. Low value either way.

#### M-T06 The `direct_io` flag conversion is untested
- **Where**: `src/adapter.rs:632-641` (`open_flags_carry_cache_decisions`, `a_directory_handle_opens_without_flags`); code `adapter.rs:122-131` (the `FOPEN_DIRECT_IO` branch at `:127-129`).
- **What**: One of the two branches in `fopen_flags` has no test.
- **Evidence**: The tests cover only `keep_cache` and the empty case. Status files depend on `FOPEN_DIRECT_IO` to show their current size. `tests/it/read_small.rs:168` checks `opened.direct_io` at the core, but nothing checks that the adapter passes it to the kernel. The kernel path is partly covered by `docker/mount-e2e/tests/test_failures.py:49-65`. The first review also proposed renaming `a_directory_handle_opens_without_flags`. That is wrong: `opendir` replies through `Opened::fresh` (`adapter.rs:529-534`, whose doc says exactly that), so the name matches the real call site.
- **Action**: Narrowed. Add a case where `Opened { direct_io: true, .. }` yields `FOPEN_DIRECT_IO`. Do not rename the second test. Runs only in the Linux check (`docker/dev/linux-check.sh`).
- **Cost/confidence**: DOWNGRADE. S, high.

#### M-T07 A leaked permit hangs `releases_its_permit_after_every_request` instead of failing it
- **Where**: `tests/it/remote.rs:49-72` (joins at `:68-70`).
- **What**: A weak failure mode for an interaction contract.
- **Evidence**: The tasks are awaited with no timeout (`for task in tasks { task.await.unwrap(); }`), so a regression hangs the whole `it` binary with no message. The same file bounds its waits elsewhere (`hold.entered()`). Bounded waits already exist in `src/locks.rs:105` (`tokio::time::timeout(..).expect("no deadlock")`) and `tests/it/failures.rs:182`.
- **Action**: Strengthen. Wrap the joins in `tokio::time::timeout(Duration::from_secs(5), ..)` with `.expect("a request kept its permit")`.
- **Cost/confidence**: KEEP. S, medium.

#### M-D01 `core/dir.rs` unit tests start a second set of Postgres and S3 containers in the lib test binary
- **Where**: `src/core/dir.rs:253-416` (6 `#[tokio::test]`s calling `TestServer::spawn()` at `:271`). It is the only `#[cfg(test)]` module in `src` that does so.
- **What**: It breaks the CLAUDE.md rule "one `tests/it` binary per crate; each binary costs link time and container start-up" (also stated in `tests/it/main.rs:1-2`).
- **Evidence**: Testkit containers are per process (`static ENV: OnceLock<TestEnv>`, `crates/mindmount-testkit/src/lib.rs:49`), so `cargo test -p mindmount-mount` starts containers twice and the lib's unit tests cannot run without Docker. Most tests can be rewritten against the public API: `opendir`, `readdir`, `readdir_each`, `request_counts` and `mkdir` (`src/core/namespace.rs:17`, adds `Origin::LocalFolder`) are `pub`. `add_local(.., PendingCreate)` becomes `core.create(..)` without a flush; `add_local(.., LocalFolder)` becomes `core.mkdir`; `folder_ino` becomes `Harness::ino`. Two are harder. `a_server_name_wins_over_a_local_entry_of_the_same_name` needs a local pending create shadowed by a later server put (`core.create` without a flush, then `h.put`). `the_hidden_status_folder_gets_no_inode` asserts that the inode table has no entry for `/.mindmount`; `Harness::ino("/.mindmount")` goes through the virtual lookup and returns `STATUS_DIR_INO` regardless, so it tests a different property.
- **Action**: Move the 6 tests into `tests/it/dirs.rs`, rewritten against the public API, and delete the `Fixture` in `dir.rs`. For `the_hidden_status_folder_gets_no_inode`, add a `test-seams` accessor (like `tracks_file_state`) or drop it as already covered by `links_are_symlinks_and_the_status_folder_is_hidden` (`tests/it/dirs.rs:57`).
- **Cost/confidence**: KEEP. M (corrected from S-M), high. Saves one container start-up and makes `cargo test --lib` Docker-free.

#### M-D02 Content-cache keys are built from an `EntryMeta` inline at four sites
- **Where**: `src/core/read.rs:157-161`, `src/core/write.rs:715-718`, `src/core/write.rs:754`, `src/core/prefetcher.rs:292-302` (`:295-296`).
- **What**: Duplicated logic. The rule "a record names a cacheable version only when it has both `node_id` and `version`" is spelled out at each site.
- **Evidence**: `meta.node_id.zip(meta.version).map(|(node, version)| ContentKey::whole(node, version))` appears verbatim at `read.rs:158-161` and `write.rs:716-718`. `write.rs:754` and `prefetcher.rs:295` build the same pair and then call `ContentKey::whole`. Second review: `ContentKey::chunk(file.node_id, file.version, index)` (`read.rs:377, 405, 421, 481`) is a plain constructor call with no rule inside.
- **Action**: Narrowed. Add `ContentKey::whole_of(meta: &EntryMeta) -> Option<ContentKey>` in `src/content.rs` and use it at the four sites. Do not add `RangedFile::chunk_key`.
- **Cost/confidence**: DOWNGRADE. S, high.

#### M-D03 The "path to log for an inode" fallback is copied four times, and one copy differs
- **Where**: `src/core/write.rs:176-179` (`buffer_failure_of`), `:405-408` (`write`), `src/core/read.rs:361-363` (`log_read_failure`), `src/core/shutdown.rs:77` (`record_unsaved`).
- **What**: Duplicated logic that has already drifted.
- **Evidence**: Three sites use `self.path_of(ino).unwrap_or_else(|_| self.inner.config.root.clone())`. `shutdown.rs:77` uses `unwrap_or_else(|_| FsPath::root())`. With `--root /proj`, the shutdown error line names `/` while the others name `/proj`, and that path is also pushed into `report.failed`. The fallback is reachable only when a live write's inode has left the table, which is rare.
- **Action**: Add one `MountCore::path_for_log(&self, ino) -> FsPath` next to `path_of` (`src/core/mod.rs:214`), pick one fallback (the mount root), and use it at all four sites. Low priority.
- **Cost/confidence**: KEEP. S, high.

#### M-D04 Test helpers are re-declared instead of shared
- **Where**: `fn p(raw: &str) -> FsPath` re-declared in 8 src test modules (`src/attr.rs:239`, `src/meta.rs:129`, `src/names.rs:116`, `src/inodes.rs:291`, `src/own_change_log.rs:143`, `src/prefetch.rs:186`, `src/core/binding.rs:63`, `src/core/dir.rs:287`), although `mindmount_testkit::p` exists (`crates/mindmount-testkit/src/lib.rs:215`) and is a dev-dependency (`Cargo.toml:35`). The offline `core()` builder with `UNUSED_SERVER` is verbatim at `src/core/mod.rs:500-507` and `src/core/prefetcher.rs:317-324`. The `ReadBatchItem` file builder is verbatim at `src/prefetch.rs:190-201` and as `file_item` at `src/core/prefetcher.rs:326-337`. The exclusive-create `OpenMode { write: true, exclusive: true, .. }` literal is repeated four times (`tests/it/write.rs:229, 244, 258`; `tests/it/prefetch.rs:235`), while `tests/common/mod.rs` has `write_mode`, `append_mode` and `truncate_mode`.
- **What**: Duplicated test fixtures.
- **Action**: Use `mindmount_testkit::p` in the unit tests. Add one `#[cfg(test)] pub(crate) fn offline_core(&TempDir)` and one `file_item` builder in a crate-private test-support module. Add `exclusive_mode()` to `tests/common`.
- **Cost/confidence**: KEEP. S, medium. Lowest value item in this crate.

### Dropped in Part A

Whole findings dropped by the second review:
- **P-T01** (`from_str_validates_like_parse`, `crates/mindmount-proto/src/path.rs:300-305`): not a tautology. Two of its three asserts expect errors, and a `from_str` that skips validation would fail both. `FromStr` is a real production path: clap derives its parser from it for every `FsPath` CLI argument. At most a nit: the first assert (`"/a/b"`) adds nothing.
- **SS-D04** (outcome-to-HTTP-status mapping "exists twice", `crates/mindmount-server/src/api/idempotency.rs:29-35` and `crates/mindmount-server/src/store/idempotency.rs:84-108`): the two are not copies. `stored`/`from_stored` is the persisted encoding of the enum, and a replay derives its status through `success_status`. The proposed `stored() = status().as_u16()` would let an HTTP status change silently break decoding of existing `idempotency` rows, and would pull `http::StatusCode` into the store. At most, reword the comment at `store/idempotency.rs:86` ("the value matches the HTTP status, but is a stable code").
- **ST-T12** (route count pinned in `tests/it/isolation.rs:746-759` and `tests/openapi.rs:43,152`): the two 30s count different things. `openapi.rs:66-71` counts operations in the served OpenAPI document. `isolation.rs:758` counts what the source-regex parser `common::routed_operations()` finds, which feeds the coverage checks in `scopes.rs:172-179` and `isolation.rs:739-743`. If the regex missed a method, those checks would shrink quietly, and only the `len() == 30` line would catch it. (A better fix, if wanted: compare `routed_operations()` with the document's operations.)

Parts of kept findings that were dropped:
- **ST-T03**, third sub-bullet (`tests/it/browse.rs:342-411` against `tests/it/files_read.rs:185-237`): the fixtures differ in ways that matter. In `browse.rs`, `/shared` is unreadable and only the descendant fallback shows it, and the test runs list/stat on the link itself. In `files_read.rs`, `/shared` is readable and the test GETs `/hid/l/sub`, expecting 404 against `409 is_a_directory`. That is a different handler and a different error being concealed.
- **ST-T03**, second sub-bullet: not a duplicate (see the finding for the narrowed form).
- **M-T01**: the proposal to delete `write.rs:670`. It is kept and moved.
- **M-T06**: the proposed rename of `a_directory_handle_opens_without_flags`.
- **M-D02**: `RangedFile::chunk_key`.
- **CC-T04**: deleting `mint_rejects_a_ttl_that_does_not_fit_a_u32`.

## Part B: open rust-skills findings

These come from the second-pass best-practices reports (`diag2`, six files). The audit of `main` at 0bc86d4 classified 94 of the 96 unique findings as OPEN and 2 as PARTIAL; none was applied. PR #3 fixed only part of one finding (`R-server-store-08`) and part of another (`R-client-cli-05`). Both are marked PARTIAL and list only the remaining part. Locations are current. Where PR #3 moved code, the audit's current location is used.

ID is `R-<report>-NN`, where the report is `client-cli`, `mount-core`, `mount-rest`, `server-api`, `server-store` or `tests`, and NN is the finding's order in that report. Each finding gives the rule IDs from the rust-skills rulebook, the impact, Where, Evidence (one short quote), Fix and a Theme tag:
- Theme 1: test code.
- Theme 2: clean code, production (duplication, dead code, size, one-user abstractions, layering, copy-pasted docs).
- Theme 3: Rust rules, production (types and errors, serde, conversions, async, observability, API shape).

Five findings are duplicates and are not counted. They are listed in their reports with a pointer and no body: `R-client-cli-09` (see CC-D05), `R-mount-rest-03` (see R-mount-core-08), `R-mount-rest-04` (see R-mount-core-03), `R-server-api-06` (see R-server-store-01) and `R-server-api-10` (see R-client-cli-02).

Not in this file: the first-pass `diag` findings (bugs, security, performance). Only the second pass is carried here.

### client-cli report (proto, client, CLI, testkit)

#### R-client-cli-01 Wire enums have no uniform name API
- **Rules**: type-display-vs-debug, conv-fromstr-parsing. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-proto/src/types.rs:22-30` (`NodeKind::as_str`), `:55-71` (`ChangeOp::as_str`), `crates/mindmount-proto/src/api.rs:48-63` (`PrincipalType::as_str` + `from_stored`), `crates/mindmount-proto/src/error.rs:6` (`ErrorCode`, no name accessor), `crates/mindmount-proto/src/api.rs:306` (`TruncatedReason`, none); consumers `crates/mindmount-cli/src/output.rs:99-104`, `crates/mindmount-server/src/store/acl.rs:231`. Five wire enums, three conventions.
- **Evidence**: `fn code_name(code: ErrorCode) -> String { serde_json::to_value(code).ok()....unwrap_or_else(|| format!("{code:?}")) }` is the only way to get `ErrorCode`'s wire name; `PrincipalType::from_stored(raw) -> Option<Self>` is a bespoke parser.
- **Fix**: Give every wire enum the same trio: `as_str(self) -> &'static str`, `impl Display` (delegating to `as_str`) and `impl FromStr` (replacing `from_stored`). Keep the "wire strings are stable" tests and extend them to `ErrorCode` and `TruncatedReason`. `code_name` becomes `api.code.as_str()`, and about 10 `.as_str()` calls in the CLI drop. It also fixes the `{reason:?}` truncation notice (CC-D01).

#### R-client-cli-02 Wire query structs carry `path: String`; `Client::tree` takes an unvalidated path
- **Rules**: type-no-stringly. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-proto/src/wire.rs:46-91` (`StatQuery`, `ListQuery`, `ChangesQuery`, `PathQuery`, `TreeQuery`, `VersionsQuery`); client `crates/mindmount-client/src/endpoints/tree.rs:16-17,29`, `history.rs:15,29`, `admin.rs:13-17`; public `Client::tree(&TreeQuery)` at `crates/mindmount-client/src/endpoints/search.rs:14`, caller `crates/mindmount-cli/src/commands/files.rs:141-146`; duplicate server struct `crates/mindmount-server/src/api/extract.rs:155-158`. Server side (merged from `R-server-api-10`): `parse_query_path` at 14 sites in `crates/mindmount-server/src/api/` (`browse.rs:27-28,43-44`, `admin.rs:90-91,139-140,189-190,206-207`, `search.rs:56`, `history.rs:31,57`) plus `check_requested_path(&caller, &body.path)` in about 10 handlers (`tree_ops.rs`, `admin.rs`, `batch.rs`).
- **Evidence**: `let query = TreeQuery { path: path.as_str().to_owned(), depth, per_dir, limit };`; server: `let path = parse_query_path(&query.path)?; check_requested_path(&caller, &path)?;`.
- **Fix**: The `String` is deliberate on the server (an invalid `?path=` must answer `invalid_path`, not axum's plain-text rejection), so keep that for deserialization. Give the client typed entry points: `tree(&self, path: &FsPath, limits: TreeLimits)` (or `TreeQuery::new(&FsPath)`) and `From<&FsPath>` for `StatQuery`/`PathQuery`. Delete the server's duplicate `PathQuery` and use `mindmount_proto::wire::PathQuery`. Server side: once an `ApiQuery<T>` rejection wrapper exists (first-pass finding), change the query structs to `path: FsPath` and add an extractor (for example `RequestedPath<Q>`) that runs `check_requested_path`, as `FsPathParam` does for `/v1/files`. Related: P-T02 (wire-name test).

#### R-client-cli-03 The client's endpoints use three calling conventions
- **Rules**: api shape (api-*). **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-client/src/endpoints/history.rs:22-40` (`changes(path, recursive, limit)` hard-codes `since/until/actor/op/cursor = None`), `tree.rs:22-35` (`list(path, cursor, limit)`), `tree.rs:51-77` (`move_with(&MoveRequest, key)` vs `move_path(from, to, overwrite)`), `files.rs:82-108` (`put(.., content_type)` vs `WriteOptions::media_type`), `batch.rs:43` (`write_batch(Vec<WriteBatchItem>)`, owned). About 25 pub methods.
- **Evidence**: `pub async fn changes(&self, path: &FsPath, recursive: bool, limit: Option<usize>) -> Result<ChangesResponse>` builds `ChangesQuery { .., since: None, until: None, actor: None, op: None, cursor: None, limit }`.
- **Fix**: One rule: each endpoint takes its proto request or query type by reference (`changes(&ChangesQuery)`, `list(&ListQuery)`), plus at most one documented convenience wrapper (`list_all`, `move_path`). Name the convenience parameter `media_type`. Take `write_batch(&[WriteBatchItem])` through a borrowing body struct. `changes` cannot page today, which is why the CLI says "raise -n or narrow the query" (`history.rs:75`) although the server returns a cursor.

#### R-client-cli-04 `Client::new`/`with_config` panic when the HTTP client cannot be built
- **Rules**: err-result-over-panic. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-client/src/transport.rs:157-161` (audit: `:170`); callers `crates/mindmount-cli/src/commands/mod.rs:70`, `crates/mindmount-cli/src/mount.rs:53`, `crates/mindmount-testkit/src/lib.rs:240-247`.
- **Evidence**: `reqwest::Client::builder().connect_timeout(..).build().expect("the HTTP client builds with default TLS settings")`. `crates/mindmount-cli/src/main.rs:96-97` already works around this; CLAUDE.md lists a "No CA certificates were loaded" mount panic as known and unfixed. Check whether that panic comes through this `expect`.
- **Fix**: `pub fn with_config(..) -> Result<Self>` with a `ClientError::Build(#[source] reqwest::Error)` variant (or map to `Http`). The CLI's `Connection::client()` returns `anyhow::Result<Client>`. If an infallible constructor stays, add a `# Panics` doc line, but the CLI and mount should call the fallible one.

#### R-client-cli-05 CLI local commands propagate bare I/O and DB errors (PARTIAL)
- **Rules**: err-context-chain. **Impact**: MEDIUM. **Theme**: 3.
- **Where (remaining part only)**: `crates/mindmount-cli/src/commands/token.rs:54` (`std::fs::read_to_string(args.key)?`), `crates/mindmount-cli/src/commands/keys.rs` `write_key` (`file.set_permissions(..)?; file.write_all(..)?`, no context), `crates/mindmount-cli/src/commands/migrate.rs:23-24` (`PgPool::connect(..).await?`, `MIGRATOR.run(&pool).await?`), `crates/mindmount-cli/src/commands/lifecycle.rs:61,69,72` (`.build()?`, `send().await?`). Fixed in PR #3: `create_dir_all` and the key-file `open` in `keys.rs` now add context.
- **Evidence**: `mint_token(&std::fs::read_to_string(args.key)?, &request)?` prints `Error: No such file or directory (os error 2)` for a mistyped `--key`.
- **Fix**: One `.with_context` per site: `"reading the signing key {}"`, `"writing {}"`, `"connecting to the migration database"`, `"applying migrations"`, `"putting the bucket's lifecycle rules"`. Never include `database_url` in the context (it holds the password).

#### R-client-cli-06 API and local commands share one enum, so dispatch needs an `unreachable!` arm
- **Rules**: type-enum-states, pat-exhaustive-enum. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-cli/src/main.rs:27-57`, `:98-104`, `:117-129` (audit: `:128`).
- **Evidence**: `Command::File(_) | Command::Search(_) | Command::History(_) | Command::Admin(_) => { unreachable!("API commands are dispatched by `run`") }`. A new API command forgotten in `run` compiles and panics at runtime.
- **Fix**: Nest the API families in their own flattened enum: `enum Command { #[command(flatten)] Api(ApiCommand), Serve {..}, Migrate(..), Keys {..}, Token {..}, Mount(..) }`, and match it first (`Command::Api(api) => respond(api, ..).await, local => run_local(local, ..).await`). `run_local` then matches only local variants, with no `unreachable!`. `ApiCommand` can carry `check_usage`.

#### R-client-cli-07 The client's public methods do not state their retry class or expected error codes
- **Rules**: doc-all-public, err-doc-errors. **Impact**: LOW. **Theme**: 2.
- **Where**: `crates/mindmount-client/src/endpoints/*.rs`: `stat`, `list`, `delete`, `delete_with`, `edit`, `glob`, `tree`, `grep`, `lookup`, `write_batch`, `move_with`, `move_path`, `readable_ids`, `tenant_settings`, `put_anchor`, `create_link`, `delete_link`, `changes`, `Client::new`, `with_config` (about 20 of about 30 pub fns; `stat` at `tree.rs:15`, `glob` at `search.rs:9`, `lookup` at `batch.rs:19`).
- **Evidence**: `pub async fn edit(&self, request: &EditRequest) -> Result<EntryMeta>` is sent once (`Retry::No`), but nothing says so.
- **Fix**: One line per method: what it does, "Sent once: an edit is not idempotent" or "Retried on transient failures", and the notable codes (`VersionConflict` with `if_version`).

#### R-client-cli-08 `ClientError::Decode` says "malformed NDJSON line" for every JSON decode failure
- **Rules**: err-* (message accuracy). **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-client/src/error.rs:15-17`; used at `crates/mindmount-client/src/transport.rs:337` (`json`) and `:367` (`parse_ndjson`).
- **Evidence**: `serde_json::from_slice(&answer.body).map_err(ClientError::Decode)` in `json()`; variant doc "A line of a streamed (NDJSON) response that is not the expected JSON." A proxy HTML page on `stat` prints `error: malformed NDJSON line`.
- **Fix**: `#[error("cannot decode the response: {0}")]` and update the doc. Keep the NDJSON wording in a separate variant for `parse_ndjson` if wanted.

#### R-client-cli-09 `Auth` builder methods silently do nothing on non-open variants
- **Skipped as a duplicate**: see CC-D05 (same issue, same `OpenIdentity` split; the Part A entry carries the evidence and the action). Not counted.

#### R-client-cli-10 ETags are plain `String`s
- **Rules**: anti-stringly-typed. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-proto/src/types.rs:133-147` (`etag`, `snapshot_etag`, `parse_etag`), `crates/mindmount-proto/src/types.rs:86` (`EntryMeta.etag: Option<String>`); client `crates/mindmount-client/src/endpoints/files.rs:22-23` (`Fetched::Content { etag: String }`), `:33` (`WriteCondition::IfMatch(String)`), `:118`, `:211` (`if_match: &str`). About 8 signatures in proto and client, more in mount and server.
- **Evidence**: `pub fn append(&self, path: &FsPath, bytes: Bytes, base_size: u64, if_match: &str, idempotency_key: Uuid)`.
- **Fix**: `pub struct ETag(String)` in proto (`#[serde(transparent)]`, `Display`, `AsRef<str>`) with `ETag::live(node_id, version)`, `ETag::snapshot(node_id, change_id)` and `ETag::parse(&str) -> Option<(Uuid, i64)>`. Worth it together with the mount's use of etags (R-mount-core-02, R-mount-core-03).

#### R-client-cli-11 `change_id` and `version` are both bare `i64`
- **Rules**: type-newtype-ids. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-proto/src/api.rs:593-597` (`RestoreRequest { change_id: i64, path, if_version: Option<i64> }`), `:571` (`VersionEntry.change_id`), `ChangeEntry.id`, `EntryMeta.version`; client `crates/mindmount-client/src/endpoints/files.rs:150` (`read_at(path, change_id: i64)`); CLI `crates/mindmount-cli/src/commands/history.rs:25-30`.
- **Evidence**: A version number and a change id are both small integers shown next to each other in `versions` output; passing one for the other compiles and fails at runtime with a misleading 404 or 412.
- **Fix**: `ChangeId(i64)` and `Version(i64)` with `#[serde(transparent)]` and `sqlx(transparent)` under the `sqlx` feature. Do it with R-server-store-01 (the server-side id newtypes).

#### R-client-cli-12 The `Run` trait has one meaningful implementation
- **Rules**: anti-over-abstraction. **Impact**: LOW. **Theme**: 2.
- **Where**: `crates/mindmount-cli/src/commands/mod.rs:33-36`; impls `keys.rs:17-18` (audit: `:31`), `token.rs:39-40`, `migrate.rs:20-21` take `_connection` and ignore it; only `mount.rs:40-48` uses it.
- **Evidence**: `async fn run(self, _connection: &Connection) -> anyhow::Result<()>` (three times). The trait is never used generically.
- **Fix**: Drop `Run`. Give each local command an inherent `async fn run(self)`. `MountArgs::run(self, &Connection)` keeps its argument. (`Respond` is fine: four impls, all use both arguments.)

#### R-client-cli-13 CLI arguments stay strings past parsing
- **Rules**: api-parse-dont-validate, type-no-stringly. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-cli/src/commands/files.rs:32` (`Put { local: String, .. }`, compared to `STDIN_MARKER`), `crates/mindmount-cli/src/commands/token.rs:33-34` (`paths: Option<Vec<String>>`), `crates/mindmount-cli/src/commands/admin.rs:30-31`, `:110-119`, `:140-141` (`ln` paths as `Vec<FsPath>` checked twice).
- **Evidence**: `} if paths.len() != 2 => Err("ln takes <target> <link>".into())` in `check_usage`, and again `<[FsPath; 2]>::try_from(paths).map_err(|_| anyhow::anyhow!("ln takes <target> <link>"))?` in `respond`.
- **Fix**: `local: PathBuf` (`local.as_os_str() == STDIN_MARKER`); `paths: Option<Vec<FsPath>>` mapped to strings for `TokenRequest`, so `token mint --paths relative` fails at the prompt; split `ln` into `Ln { target: FsPath, link: FsPath, traverse }` and an `Unlink { link }` (or `ln -d <link>` as its own variant), which removes `check_usage`'s `Ln` arms and the `try_from`.

#### R-client-cli-14 `cat.rs` builds its JSON output by pop-then-push-back
- **Rules**: clean code (CLAUDE.md). **Impact**: LOW. **Theme**: 2.
- **Where**: `crates/mindmount-cli/src/commands/cat.rs:123-131` (audit: `:124`).
- **Evidence**: `match (requested, read.pop()) { (1, Some(only)) => .., (1, None) => {}, (_, last) => { read.extend(last); printer.print(&read)?; } }`.
- **Fix**: `if requested == 1 { if let Some(only) = read.pop() { printer.print(&only)?; } } else { printer.print(&read)?; }`. Related: CC-D02 touches the same block.

#### R-client-cli-15 Testkit `admin()` re-implements three client calls with raw reqwest and a `u16` status
- **Rules**: test helpers, anti-duplication. **Impact**: LOW. **Theme**: 1.
- **Where**: `crates/mindmount-testkit/src/lib.rs:258-340` (audit: `:258-337`); related `crates/mindmount-client/src/error.rs:7-9` (`status: u16`).
- **Evidence**: `self.admin(reqwest::Method::PUT, ACL, serde_json::to_value(request).unwrap(), StatusCode::OK.as_u16()).await;`
- **Fix**: `self.client().set_acl(&request).await.unwrap_or_else(|e| panic!("set_acl {path}: {e}"))` (same for link and anchor), deleting `admin()`. The helper adds a second HTTP path (a new `reqwest::Client` per call, hand-set tenant header) that can drift from the real one. Optionally make `ClientError::Api.status` a `reqwest::StatusCode`. Related: ST-D02.

#### R-client-cli-16 `AmbiguousReadBatchTarget` hand-writes Display and Error
- **Rules**: err-thiserror-lib. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-proto/src/api.rs:209-220` (audit: `:214,220`); contrast `PathError` at `crates/mindmount-proto/src/path.rs:35-55` using `thiserror::Error`.
- **Evidence**: hand-written `impl Display`/`impl Error` in a crate that already depends on thiserror.
- **Fix**: `#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)] #[error("set exactly one of paths or prefix")]`.

#### R-client-cli-17 `skip_serializing_if` is applied to a few optional request fields and not their neighbours
- **Rules**: serde-skip-empty. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-proto/src/api.rs:187-201` (`ReadBatchRequest.max_bytes` emitted as `null`, `cursor` and `inline_max_bytes` skipped), `:133` (`MoveRequest.target_if_match` skipped, `overwrite` not), `crates/mindmount-proto/src/error.rs:28-32`; responses never skip.
- **Evidence**: no behavioural effect (missing and `null` both deserialize to `None`), but the mix makes a reader look for a reason that is not there.
- **Fix**: Pick one rule and state it in the module doc, for example "responses always carry every field (explicit `null`); request fields added after v1 skip `None`". Apply it to `ReadBatchRequest.max_bytes`. Keep the wire shape stable for P-D01.

#### R-client-cli-18 Small gaps on the shared types
- **Rules**: api-common-traits, own-*. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-proto/src/path.rs:229-240`, `:28-33`, `:244-248`; `crates/mindmount-proto/src/error.rs:23-24` (`ApiError`); wire query types; client `Fetched`, `ReadBatchPage`.
- **Evidence**: `impl TryFrom<String> for FsPath { fn try_from(value: String) -> .. { Self::parse(&value) } }` copies again, so every path deserialized from the wire allocates twice.
- **Fix**: Split `parse` into `validate(&str) -> Result<(), PathError>` and have `try_from` wrap the owned `String` without copying. Add `impl AsRef<str> for FsPath`. Derive `PartialEq` on `ApiError`, `ReadBatchItem`, `ReadBatchPage`, `Fetched` and the wire query types.

#### R-client-cli-19 The three tenant setting keys are spelled in three places
- **Rules**: name-consts. **Impact**: LOW. **Theme**: 2.
- **Where**: `crates/mindmount-cli/src/commands/settings.rs:45-51` (parser and its "known:" message), `crates/mindmount-cli/src/commands/admin.rs:224-242` (`Text for TenantSettings`).
- **Evidence**: the same three key strings appear in the parser, the error message and the printer.
- **Fix**: `const SETTING_KEYS: [&str; 3]` (or an `as_str` on a key enum) used by all three, with `SETTING_KEYS.join(", ")` in the message.

### mount-core report (`crates/mindmount-mount/src/core/`)

#### R-mount-core-01 Four shared tables are raw `pub Mutex<_>` fields locked from every file
- **Rules**: own-mutex-interior. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-mount/src/core/mod.rs:71-81` (`pub inodes: Mutex<InodeTable>`, `pub meta: Mutex<MetaCache>`, `pub handles: Mutex<HashMap<u64, Handle>>`, `pub dirs: Mutex<HashMap<u64, Vec<DirItem>>>`); `crates/mindmount-mount/src/core/prefetcher.rs:168` (`install(.., meta: &Mutex<MetaCache>)`); about 50 `self.inner.X.lock().unwrap()` sites in `dir.rs`, `namespace.rs`, `read.rs`, `write.rs` and tests that reach into `core.inner.inodes`.
- **Evidence**: `let ino = self.inner.inodes.lock().unwrap().ino_for(&path, Kind::File);` (`write.rs:221`); the lock order lives in a field comment: "Taken after the prefetcher's lock, never before it" (`mod.rs:72`).
- **Fix**: Wrap each in a small owner type like `FileTable`: `Handles { insert(Handle) -> u64, get_cloned(fh), remove(fh) }`, `OpenDirs`, and thin `Inodes`/`Metadata` wrappers whose methods are the 10-12 operations core uses. `install` then takes `&Metadata`. One private `fn lock()` per wrapper (like `SubtreePrefetcher::lock`, `prefetcher.rs:80`) is the single place for the poison policy. The crate already does this for `FileTable`, `ChunkFetches`, `ReleasedWrites` and `SubtreePrefetcher`.

#### R-mount-core-02 An append buffer's base version is an `Option` checked at runtime in two places
- **Rules**: type-enum-states. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-mount/src/core/write.rs:551-555` (`switch_to_whole`), `:651-653` (`send_append`), constant `:31` (`APPEND_WITHOUT_BASE`); state created at `:345-347` from `base_etag_for(..)`.
- **Evidence**: `let Some(base) = state.base_etag.clone() else { return Err(self.log_failure(Op::Append, &path, Errno::EIO, APPEND_WITHOUT_BASE)); };`
- **Fix**: Carry the base in the mode, `BufferMode::Append { base_size: u64, base_etag: String }`, and have `new_write_state` decide up front (no base etag means open as a whole-file buffer, or refuse once). Both `let Some(base) .. else` blocks and the constant go away.

#### R-mount-core-03 `WriteState` is built with placeholders and patched through public fields
- **Rules**: type-enum-states, api-typestate. **Impact**: MEDIUM. **Theme**: 3. (Merged with `R-mount-rest-04`.)
- **Where**: `crates/mindmount-mount/src/core/write.rs:202` (`WriteState::new(0, ..)`), `:218`, `:224-225`, `:233`, `:321`, `:819-820`, `:678-682`; fields declared `pub` in `crates/mindmount-mount/src/buffer.rs:241-259` (`pub on_server: bool`, `pub base_etag: Option<String>`, `pub handles: u32`) beside the doc "The buffer and its mode change only through its methods, which keep `facts` current".
- **Evidence**: `let mut state = WriteState::new(0, self.new_buffer(&path)?, None);` ... `state.ino = ino;`, and `match (&state.base_etag, state.on_server) { (_, false) => WriteCondition::IfAbsent, (Some(base), true) => WriteCondition::IfMatch(base.clone()), (None, true) => WriteCondition::None }`.
- **Fix**: Named constructors for the four real starting points (`plain_create(ino, buffer)`, `exclusive_create(ino, buffer, etag)`, `truncated(..)`, `appending(..)`); create the buffer first and the state once `ino` is known. Replace the pair with `enum SaveCondition { NotOnServer, IfMatch(String), Unconditional }` (or `SaveBase { NotOnServer, OnServer { etag: Option<String> } }` with `fn condition(&self) -> WriteCondition`) that `send_whole` maps 1:1 to `WriteCondition`. Make `ino` and `handles` private with `join_handle()` and `leave_handle() -> bool /* last */`. Inode `0` is a fake value that lives through an `await`, and `(Some(etag), false)` is representable and meaningless.

#### R-mount-core-04 Rename and unlink track the source as parallel `Option`s bridged by `.expect`
- **Rules**: type-enum-states, err-expect-bugs-only. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-mount/src/core/namespace.rs:104-121` (`ino`, `inode`, `origin` as three `Option`s; `expect` at `:117`), `:173-236` (`source_ino`, `source_origin`, `source_origin == Some(..)` tested at `:222`, `:227`, `:231`; `source_ino.expect(..)` at `:223`).
- **Evidence**: `if source_origin == Some(Origin::PendingCreate) { let source = source_ino.expect("an origin comes from a known inode"); ..`
- **Fix**: One enum resolved once after locking, for example `enum RenameSource { LocalFolder, PendingCreate(Ino), Server { ino: Option<Ino>, kind: Kind } }` (unlink: `Option<(Ino, Origin)>`). The tail of `rename` becomes one `match source { .. }` and both `expect`s disappear. `move_on_server(from, to, overwrite: bool, target_if_match)` can take the `ReplacePlan` directly instead of the tuple built at `:211-220`.

#### R-mount-core-05 Some `EIO`s and local-disk failures drop their cause and write no log line
- **Rules**: err-source-chain, anti-empty-catch. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-mount/src/core/read.rs:537` (`Err(_) => return Err(Errno::EIO)` in `read_at`), `:299-303` (`open_ranged`: record without node, version or etag gives a bare `EIO`), `crates/mindmount-mount/src/core/write.rs:351`, `:523` (`meta.etag.clone().ok_or(Errno::EIO)?`), `crates/mindmount-mount/src/core/read.rs:447` (`let _ = core.inner.content.insert(key, &bytes);`), `crates/mindmount-mount/src/core/write.rs:762-766` (`cache_saved` uses `.is_ok()`), `crates/mindmount-mount/src/core/shutdown.rs:47` (`Ok(Err(_)) | Err(_)`).
- **Evidence**: `Err(_) => return Err(Errno::EIO),` (`read.rs:537`), while the sibling `buffer_failure` (`write.rs:168-174`) keeps `raw_os_error()` and logs `error.to_string()`.
- **Fix**: Have `read_at` return `io::Result<Bytes>` and map it at the caller through one helper like `buffer_failure` (keeps the OS errno, logs the message). Log the protocol-violation `EIO`s with a detail ("record has no ETag"), as `store_whole` does at `read.rs:233-240`. Log background cache-insert failures once via `tracing::debug!` or `warn!` (or count them in `/.mindmount/status`) instead of `let _`. In `shutdown`, pass "timed out" vs "failed: {errno}" vs "panicked" as the detail. Today an `EIO` can have no line in `/.mindmount/errors`, and a full cache disk is invisible.

#### R-mount-core-06 `write.rs` mixes four jobs; `rename` and `create` do several things each
- **Rules**: function and module size (CLAUDE.md). **Impact**: MEDIUM. **Theme**: 2.
- **Where**: `crates/mindmount-mount/src/core/write.rs` (876 lines: name checks `:143-185`, open/join `:187-361`, load `:363-400`, write/flush/setattr/truncate `:402-568`, upload protocol `:570-790`, read-from-buffer and release `:792-875`); `crates/mindmount-mount/src/core/namespace.rs:151-238` (`rename`, 88 lines); `crates/mindmount-mount/src/core/write.rs:190-252` (`create`, two creation strategies inline).
- **Evidence**: `create` holds both `if mode.exclusive { /* PUT If-None-Match, apply_own_change, ino_for */ } else { /* mark_dirty, on_server=false, add_local */ }` before the shared install.
- **Fix**: Split `write.rs` into `write/open.rs` (create, open_for_write, join/new state, load_into), `write/upload.rs` (the commit protocol and its types: `Attempt`, `UploadOutcome`, `commit`, `upload_once`, `send_append`, `send_whole`, `after_upload`, `cache_saved`, `conflict_detail`) and `write/release.rs` (flush, fsync, release, `ReleasedWrites`). Split `create` into `create_exclusive(&path) -> (Ino, WriteState, EntryMeta)` and `create_local(&path) -> (Ino, WriteState)`. `rename` shrinks once R-mount-core-04 exists; also extract `resolve_rename_source(..)`.

#### R-mount-core-07 Handle table: duplicated insert code and a second enum that mirrors `ReadSource`
- **Rules**: anti-duplication. **Impact**: LOW. **Theme**: 2.
- **Where**: `crates/mindmount-mount/src/core/read.rs:79-118` (local `enum Source` with three variants re-stating `ReadSource` plus `readable`), handle inserts at `read.rs:55-62`, `:133-138`, `:271-278`, `:313-320`, `write.rs:295-304` (5 copies of `let fh = self.new_fh(); self.inner.handles.lock().unwrap().insert(fh, ..)`).
- **Evidence**: `Handle::Read { source: ReadSource::Buffer(state), .. } => Source::Buffer(state.clone(), true), Handle::Write { state, readable, .. } => Source::Buffer(state.clone(), *readable),`
- **Fix**: `#[derive(Clone)]` on `Handle` and `ReadSource` (all payloads are `Arc` or `Bytes`), then `let handle = self.handles.get_cloned(fh).ok_or(EBADF)?;` and match after the lock is gone. One `insert_handle(Handle) -> u64`, part of the `Handles` wrapper in R-mount-core-01.

#### R-mount-core-08 Error-log operation labels are half `Op`, half string literals
- **Rules**: type-no-stringly. **Impact**: LOW (MEDIUM in `R-mount-rest-03`). **Theme**: 3. (Merged with `R-mount-rest-03`.)
- **Where**: `crates/mindmount-mount/src/core/write.rs:172` (`"buffer"`), `:411` (`"write"`), `:832`, `:863` (`"release"`), `crates/mindmount-mount/src/core/shutdown.rs:80` (`"shutdown"`), versus `op.label()` at `crates/mindmount-mount/src/core/mod.rs:477`; `crates/mindmount-mount/src/status.rs:34` (`pub fn record(&self, op: &str, ..)`); label test `crates/mindmount-mount/src/errno.rs:246-248`.
- **Evidence**: `self.inner.errors.record("release", &path, Errno::EIO, DISCARDED_AT_RELEASE);`. The errors file is a documented interface that scripts parse, and the label test does not cover these five labels.
- **Fix**: Add `Op::Buffer`, `Op::Write`, `Op::Release`, `Op::Shutdown` (or a separate `LoggedOp` if they must not reach `errno_for`/`api_errno`), make `ErrorLog::record` take `Op`, and extend the label test.

#### R-mount-core-09 Boolean literal arguments where an enum exists or would read better
- **Rules**: api-newtype-safety (bool modelling). **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-mount/src/core/write.rs:432`, `:438` (`save_handle(fh, true)` / `save_handle(fh, false)`), `:619`, `:623` (`after_upload(.., true/false)`), `crates/mindmount-mount/src/core/namespace.rs:264` (`overwrite: bool` with `target_if_match: Option<String>`).
- **Evidence**: `self.after_upload(state, path, meta, sent_len, false); state.mark_unsaved_after_replay();`. `RecordOnFailure` (`mod.rs:93`) shows the crate's own better pattern.
- **Fix**: `enum SaveRequest { Flush, Fsync }`; pass a `BufferVersion::{Current, Older}` (or let `after_upload` take the `UploadOutcome` arm); pass `&ReplacePlan` to `move_on_server`.

#### R-mount-core-10 Panic-unsafe flag reset in `refresh_root_in_background`
- **Rules**: async cancellation safety. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-mount/src/core/lookup.rs:108-117` (audit: `:109`, `:115`).
- **Evidence**: `let _ = core.fetch_meta(&root).await; core.inner.refreshing_root.store(false, Ordering::SeqCst);`. If the spawned task panics or is dropped, `refreshing_root` stays `true` and the root is never refreshed again.
- **Fix**: A tiny guard struct that clears the flag in `Drop`, created right after the `swap` succeeds, like `ReadingSubtree` (`prefetcher.rs:52-62`) and `ForgetChunkFetch` (`read.rs:502-520`). `SeqCst` is also stronger than needed.

#### R-mount-core-11 A few rule-bearing functions have no doc comment
- **Rules**: doc-all-public, CLAUDE.md doc convention. **Impact**: LOW. **Theme**: 2.
- **Where**: `crates/mindmount-mount/src/core/write.rs:402` (`write`), `:325` (`new_write_state`), `:672` (`send_whole`), `crates/mindmount-mount/src/core/read.rs:324` (`read_ranged`), `crates/mindmount-mount/src/core/write.rs:457` (`setattr`), `crates/mindmount-mount/src/core/lookup.rs:17`, `:41` (`lookup`, `getattr`), `crates/mindmount-mount/src/core/read.rs:529` (`read_at`), `crates/mindmount-mount/src/core/dir.rs:240` (`parent_ino`), `crates/mindmount-mount/src/core/shutdown.rs:15` (`pub struct ShutdownReport`).
- **Evidence**: `pub async fn write(&self, fh: u64, offset: u64, data: Bytes) -> Result<u32, Errno> {` with no `///`, although it holds the EFBIG check, the append-to-whole switch and the released-handle log.
- **Fix**: One or two lines each stating the rule, in the style of `flush`'s doc. The other about 40 undocumented functions are self-explanatory.

#### R-mount-core-12 Small readability items in `dir.rs`, `namespace.rs`, `read.rs`
- **Rules**: pat-exhaustive-enum, name-*, clean code. **Impact**: LOW. **Theme**: 2.
- **Where**: `crates/mindmount-mount/src/core/dir.rs:82,114,150,175,198,206,225` (`Vec<(String, Attr)>` in 7 signatures); `dir.rs:136-142` vs `:157-163` (same per-entry loop in `list_server_folder` and `entries_from_snapshot`); `crates/mindmount-mount/src/core/namespace.rs:324` (`_ => RenameTarget::LocalFile` over `Kind`); `fetch_meta(&path).await?.ok_or(Errno::ENOENT)?` at `write.rs:332`, `:515`, `lookup.rs:137` while `read.rs:150` wraps it as `meta_for_open`; `MountCore::note_served` (`read.rs:285`) returns `bool` while `FileTable::note_served` returns `KernelCopy`.
- **Evidence**: tuple `(name, _)` destructuring in seven signatures; two near-identical loops.
- **Fix**: `struct Listed { name: String, attr: Attr }`; one `push_listed(&self, folder, meta, at, &mut entries)` used by both loops; `Kind::File | Kind::Symlink =>`; rename `meta_for_open` to `existing_meta` and use it at all four sites; rename the core method `keep_kernel_cache_for(..)`.

### mount-rest report (`crates/mindmount-mount/src/` outside `core/`)

#### R-mount-rest-01 Inode numbers and file handles are bare `u64`
- **Rules**: type-newtype-ids. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-mount/src/attr.rs:6` (`pub type Ino = u64;`, an alias), `:187` (`Opened { pub fh: u64 }`), `crates/mindmount-mount/src/adapter.rs:271-586` (about 25 `.0` unwraps), `crates/mindmount-mount/src/core/dir.rs:17,50,63,78` (`opendir -> Result<u64, Errno>`, `readdir(fh: u64, offset: u64)`). About 40 core signatures take `Ino`, about 10 take `fh: u64`, next to other `u64` arguments (offset, size).
- **Evidence**: `self.respond(reply, async move { core.read(fh.0, offset, size).await });`. fuser 0.18 passes `INodeNo` and `FileHandle`; the adapter strips them.
- **Fix**: `#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)] pub struct Ino(u64);` and `pub struct Fh(u64);`. Keep `ROOT_INO` and `STATUS_*` as constants. Convert at the adapter with `From<INodeNo> for Ino` and `From<Ino> for INodeNo` (and the same for handles). Mechanical but wide: do it in its own commit. Swapping `fh` and `ino` or `fh` and `offset` compiles today and fails at runtime with a wrong `EBADF` or `ENOENT`.

#### R-mount-rest-02 Every fuser callback repeats the same clone/parse/spawn boilerplate
- **Rules**: macro-prefer-functions (DRY). **Impact**: MEDIUM. **Theme**: 2.
- **Where**: `crates/mindmount-mount/src/adapter.rs:266-269`, `:336-339`, `:347-350`, `:356-359`, `:442-445` (the `name_of` match, 5 times, plus a 2-name variant at `:414-417`); `let core = self.core.clone();` 17 times.
- **Evidence**: `let name = match name_of(name) { Ok(name) => name, Err(errno) => return reply.err(errno) }; let core = self.core.clone(); self.respond(reply, async move { core.unlink(parent.0, &name).await });`
- **Fix**: `fn respond<R: Respond, F>(&self, reply: R, work: impl FnOnce(MountCore) -> F)` that hands the task its own `MountCore` clone, and move the name check into the future (`core.unlink(parent.0, &name?).await`). Each callback becomes one line and every callback replies through `respond`. Pairs with R-mount-rest-08 (the associated type lets `respond` infer the output).

#### R-mount-rest-03 Error-log operation names are half an enum, half string literals
- **Skipped as a duplicate**: see R-mount-core-08. Not counted.

#### R-mount-rest-04 `WriteState` encodes the save base as two public fields
- **Skipped as a duplicate**: see R-mount-core-03 (it carries the `SaveBase` enum variant of the fix). Not counted.

#### R-mount-rest-05 `MountConfig::apply` returns `Result<(), String>` and flattens the globset error
- **Rules**: err-custom-type, err-source-chain. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-mount/src/config.rs:94`, `:124` (`RejectedNames::new(&patterns).map_err(|e| e.to_string())?`), `:130-135` (`greater_than_zero`), `crates/mindmount-cli/src/mount.rs:73` (`config.apply(settings).map_err(anyhow::Error::msg)?`). PR #3 added another hand-built string error at `crates/mindmount-mount/src/config.rs:117-119` (`Err(format!("range_chunk_bytes must be at most {MAX_RANGE_CHUNK_BYTES}"))`).
- **Evidence**: `pub fn apply(&mut self, settings: MountSettings) -> Result<(), String>`; the test compares message text.
- **Fix**: `#[derive(Debug, thiserror::Error)] pub enum ConfigError { #[error("{0} must be greater than 0")] Zero(&'static str), #[error("range_chunk_bytes must be at most {max}")] TooLarge {..}, #[error("invalid rejected_names pattern")] RejectedNames(#[from] globset::Error) }`. The CLI then uses plain `?`.

#### R-mount-rest-06 Settings are validated one by one, with mixed policies
- **Rules**: api-parse-dont-validate. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-mount/src/config.rs:94-127` (audit: `:97-140`).
- **Evidence**: `attr_ttl_ms = 0` is rejected; `max_in_flight = 0` is clamped silently (`n.max(1)`); `negative_ttl_ms = 0` and `shutdown_flush_deadline_secs = 0` are accepted; `cache_capacity_bytes = 0` is accepted and every store then bypasses the cache.
- **Fix**: One policy, stated in the `apply` doc: reject anything out of range, with no silent clamps. Use `NonZeroU64`/`NonZeroUsize` in `MountSettings` where zero is invalid (serde rejects 0 at parse time) and keep `apply` for unit conversion. Where 0 is meaningful (`negative_ttl_ms`), say so in a doc comment on the field. Same idea as R-server-api-08.

#### R-mount-rest-07 Error-number conversions are ad-hoc functions, and one uses a catch-all
- **Rules**: conv-tryfrom-fallible, err-from-impl, pat-exhaustive-enum. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-mount/src/names.rs:104-110` (`join_errno`, used at `crates/mindmount-mount/src/core/dir.rs:140,161`, `crates/mindmount-mount/src/core/write.rs:200`, `crates/mindmount-mount/src/core/mod.rs:225`, `crates/mindmount-mount/src/core/namespace.rs:22,165`), `crates/mindmount-mount/src/core/write.rs:169` (`error.raw_os_error().map_or(Errno::EIO, Errno)`), `crates/mindmount-mount/src/adapter.rs:74` (`fuse_errno`, 9 calls).
- **Evidence**: `match error { PathError::TooLong | PathError::SegmentTooLong => Errno::ENAMETOOLONG, _ => Errno::EINVAL }`. The `_` arm maps any future `PathError` variant to `EINVAL`.
- **Fix**: In `errno.rs`, add `impl From<PathError> for Errno` with every variant listed and `impl From<&io::Error> for Errno` (raw os error, else `EIO`). In `adapter.rs`, add `impl From<Errno> for fuser::Errno`. The six `.map_err(join_errno)` calls become `?`. `errno_for(error, op)` stays a function because it depends on `op`.

#### R-mount-rest-08 `Respond<T>` is generic, but each reply type answers with one value type
- **Rules**: trait-associated-type-vs-generic. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-mount/src/adapter.rs:139-246` (9 impls, each with an identical `fn err(self, errno) { self.error(fuse_errno(errno)); }`).
- **Evidence**: `impl Respond<()> for ReplyEmpty`, `impl Respond<Entry> for ReplyAttr`, `impl Respond<Lookup> for ReplyEntry`; no reply implements the trait twice.
- **Fix**: `trait Respond: Send + 'static { type Value; fn ok(self, v: Self::Value); fn err(self, e: Errno); }`. Optionally a small `macro_rules! reply_error { ($($t:ty),*) => .. }` for the nine `err` bodies. Do it with R-mount-rest-02.

#### R-mount-rest-09 A test-only notifier ships in the production API
- **Rules**: proj-pub-crate-internal. **Impact**: LOW. **Theme**: 1.
- **Where**: `crates/mindmount-mount/src/notify.rs:19-35` (`pub struct RecordingNotifier`, used only by `crates/mindmount-mount/tests/common/mod.rs` and `#[cfg(test)]` modules in core).
- **Evidence**: `crates/mindmount-mount/src/remote.rs:216-305` gates its test seams behind `#[cfg(any(test, feature = "test-seams"))]`; `RecordingNotifier` is not gated.
- **Fix**: `#[cfg(any(test, feature = "test-seams"))]` on `RecordingNotifier` and its impls. `NoopNotifier` is also unused outside the crate; check whether anything needs it.

#### R-mount-rest-10 `Op::Append` doc says it is unused, but it is used
- **Rules**: doc (stale). **Impact**: LOW. **Theme**: 2.
- **Where**: `crates/mindmount-mount/src/errno.rs:58`.
- **Evidence**: `/// An append whose outcome or base is unknown (not mapped today; kept for exhaustiveness).` It is used at `crates/mindmount-mount/src/core/write.rs:541`, `:554`, and the mapping test covers it (`errno.rs:233`).
- **Fix**: `/// An append whose outcome or base is unknown; maps like Save.`

#### R-mount-rest-11 `Health::reachable()` sits next to `is_known_down()`
- **Rules**: name-is-has-bool. **Impact**: LOW. **Theme**: 2.
- **Where**: `crates/mindmount-mount/src/remote.rs:202`, `:211`; callers `remote.rs:212` and the status file in core.
- **Evidence**: `pub fn reachable(&self) -> bool` and `pub fn is_known_down(&self) -> bool` on the same type.
- **Fix**: Rename to `is_reachable`. (M-T03 uses these accessors.)

#### R-mount-rest-12 Bare `bool` and `(u32, u32)` parameters read ambiguously at call sites
- **Rules**: api-newtype-safety. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-mount/src/remote.rs:465` (`move_path(from, to, overwrite: bool, target_if_match, key)`), `crates/mindmount-mount/src/attr.rs:200` (`Opened::new(fh, keep_cache: bool)`), `:106` (`Attr::new(ino, kind, size, mtime, can_write: bool, owner)`, audit: `attr.rs:111`), `crates/mindmount-mount/src/config.rs:65` (`MountConfig::new(root, cache_dir, uid: u32, gid: u32)`), `crates/mindmount-mount/src/runner.rs:35` (`process_owner() -> (u32, u32)`); core `rename(..., no_replace: bool)`. `attr::Owner { uid, gid, read_only }` already exists.
- **Evidence**: `Opened::new(1, true)` and `move_path(a, b, true, None, key)` cannot be read without opening the signature.
- **Fix**: Return and accept a `ProcessOwner { uid, gid }` (or reuse `Owner`). For flags, use small enums (`Overwrite::{Allow, Refuse}`, `PageCache::{Keep, Drop}`) or named constructors (`Opened::keeping_cache(fh)`). Related: R-mount-core-09.

#### R-mount-rest-13 Anonymous tuples and a repeated nested map type hold state
- **Rules**: clean code (names reveal intent). **Impact**: LOW. **Theme**: 2.
- **Where**: `crates/mindmount-mount/src/prefetch.rs:19` (`run: Option<(FsPath, usize, Instant)>`), `crates/mindmount-mount/src/meta.rs:18` (`HashMap<FsPath, (EntryMeta, Instant)>`, read as `.0`/`.1` at `:105-111`, `:120`), `crates/mindmount-mount/src/status.rs:21` (`Mutex<Option<(String, Instant)>>`); `crates/mindmount-mount/src/prefetch.rs:73`, `:145`, `:163` spell out `HashMap<FsPath, BTreeMap<String, Fresh<EntryMeta>>>` three times.
- **Evidence**: `(_, at)` versus `(meta, _)` depends on position; meta.rs explains "stamped when the request was *sent*" only in prose.
- **Fix**: Small private structs (`Run { root, opendirs, last_at }`, `Record { meta, asked_at }`) and `type FolderEntries = HashMap<FsPath, BTreeMap<String, Fresh<EntryMeta>>>;`. Optionally merge `ErrorLog`'s two mutexes (`lines`, `previous`) into one `Mutex<Inner>`.

#### R-mount-rest-14 `token_expiry` walks a `serde_json::Value`
- **Rules**: serde (typed parse). **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-mount/src/status.rs:83-84`.
- **Evidence**: `let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?; DateTime::from_timestamp(claims.get("exp")?.as_i64()?, 0)`
- **Fix**: `#[derive(Deserialize)] struct Claims { exp: i64 }` and `serde_json::from_slice::<Claims>(&bytes).ok()?.exp`. A small clarity gain.

### server-api report (`crates/mindmount-server/src/`: api, auth, app, config, error, tenancy, blobs, ingest, jobs)

#### R-server-api-01 `AppError` carries only a message string, so every cause is flattened by `to_string()`
- **Rules**: err-source-chain. **Impact**: MEDIUM. **Theme**: 3. (Overlaps `R-server-store-03`, which covers naming the failing operation.)
- **Where**: `crates/mindmount-server/src/error.rs:20-32` (no source field), `:239` (`Self::internal(error.to_string())` for every non-retryable sqlx error), `crates/mindmount-server/src/blobs/s3.rs:22-27` (`BlobError::Storage(other.to_string())`), `crates/mindmount-server/src/api/idempotency.rs:88`, `crates/mindmount-server/src/api/responses.rs:32`, `crates/mindmount-server/src/store/idempotency.rs:113`, `crates/mindmount-server/src/store/settings.rs:55`, `crates/mindmount-server/src/store/batch/mod.rs:33`, 22 `AppError::internal(` call sites.
- **Evidence**: `_ => Self::internal(error.to_string()),` (`error.rs:239`); `other => BlobError::Storage(other.to_string()),` (`s3.rs:25`). Also `crates/mindmount-server/src/store/node.rs:161` `map_err(|_| AppError::internal("invalid stored path"))`.
- **Fix**: Add `source: Option<Arc<dyn std::error::Error + Send + Sync>>` to `AppError` (an `Arc`, so `Clone` still holds) with `#[source]`, and a constructor `AppError::internal_from(message, err)`. Make `BlobError::Storage` hold `#[source] object_store::Error` instead of a `String`. The public message stays unchanged because `public_message` already hides internal details.

#### R-server-api-02 Errors are logged in three different places, some twice and some never
- **Rules**: obs-error-chain. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/error.rs:192-194` (Internal logged in `into_response`), `:236` (retryable sqlx logged inside `From`), `crates/mindmount-server/src/blobs/mod.rs:60-63` (storage errors logged inside `From`), `error.rs:232-234` (`PoolTimedOut`, `Io`, `PoolClosed` become a 503 with no log), `crates/mindmount-server/src/jobs.rs:227` + `:155` (double log), `crates/mindmount-server/src/auth/jwt.rs:121` (`%error` on an `anyhow::Error`).
- **Evidence**: `BlobError::Storage(message) => { tracing::error!(%message, "object storage error"); AppError::unavailable(STORAGE_UNAVAILABLE) }`. A failing `list_older_than` in `sweep_orphan_objects` logs at the conversion and again in `run_once` with a second line that carries no information. An exhausted DB pool turns every request into a 503 and leaves no log.
- **Fix**: One policy. `into_response` logs every `is_system_failure()` error once, with its source chain, and the `From` impls stop logging. Background jobs log at the top (`run_once`) only. For anyhow use `error = format!("{error:#}")` or `?error`.

#### R-server-api-03 `ingest` takes any `E: Display` stream error, so append rebuilds the lost error through an `Arc<Mutex<Option<AppError>>>` side channel
- **Rules**: err-custom-type. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/ingest.rs:56-58`, `:73-84`, `:158-169`; `crates/mindmount-server/src/api/files.rs:649-713` (audit: `:654`).
- **Evidence**: `fn interrupted(error: impl Display) -> AppError { AppError::invalid_request(format!("upload interrupted: {error}")) }`, then `let current_failure = Arc::new(Mutex::new(None)); let head = current_content_stream(state, current, current_failure.clone());`.
- **Fix**: Let the stream's error say who is at fault. Either `S: Stream<Item = Result<Bytes, AppError>>` (callers map client body errors with `interrupted`, `current_content_stream` yields its storage `AppError` as is) or `enum IngestSourceError { Client(axum::Error), Storage(AppError) }`. `ingest` then propagates the error unchanged, and `current_failure`, `remember` and the `map_err` swap are deleted (about 30 lines).

#### R-server-api-04 No spans outside the HTTP request, and the request span has no tenant
- **Rules**: obs-instrument-spans. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/jobs.rs:221-263` (job pass and per-tenant run), `crates/mindmount-server/src/auth/jwt.rs:365-377` (JWKS refresher), `crates/mindmount-server/src/app.rs:170-182` (request span: method, route and request_id only); no `#[instrument]` anywhere in the crate.
- **Evidence**: `tracing::info_span!("request", method = %request.method(), route = tracing::field::Empty, request_id)`; `async fn run_for_tenant(state: &AppState, tenant: Uuid) -> AppResult<()> {` has no span.
- **Fix**: `#[tracing::instrument(skip(state), fields(%tenant))]` on `run_for_tenant`, an `info_span!("jobs_pass")` around `run_once`, `tenant = Empty` in `request_span` and `Span::current().record("tenant", ..)` in `Tenant::with_scope` once the tenant is resolved (the tenant UUID, not the principal). Related: R-server-store-03 (spans on store entry points).

#### R-server-api-05 Issuer key sources are three loose `Option`s, checked in two places and partly only at startup
- **Rules**: serde-try-from-validate. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/config.rs:95-128` (`IssuerConfig`, `keys()`; audit: `:96`, `:114`), `:86-93` (`AuthConfig::validate` calls `keys()` only to discard it), `crates/mindmount-server/src/auth/jwt.rs:304` (`keys()` parses the URL a second time), `:326-331` (an issuer with no key source passes `Config::validate` and fails only in `build_authenticator`), `:237-240` (`mode = jwt` with no issuers likewise); `crates/mindmount-server/src/config.rs:142` + `crates/mindmount-server/src/blobs/s3.rs:39` (`endpoint: Option<String>` checked with `starts_with("http://")`).
- **Evidence**: `pub jwks_url: Option<String>, pub public_key_file: Option<PathBuf>, pub hs256_secret_env: Option<String>,`.
- **Fix**: Deserialize into the parsed shape with `#[serde(try_from = "RawIssuerConfig")]`: `struct IssuerConfig { issuer, audience, keys: IssuerKeys }` with `enum IssuerKeys { PublicKeyFile(PathBuf), Jwks(Url), Hs256Env(String) }`. Check "at least one issuer when mode = jwt" in `Config::validate`. `load_issuer` becomes a plain `match config.keys`.

#### R-server-api-06 Tenant ids, node ids and digests are bare `Uuid` / `Vec<u8>`
- **Skipped as a duplicate**: see R-server-store-01 (the server-store entry is the superset). The digest part (`StoredBody::Blob(Vec<u8>)` at `crates/mindmount-server/src/api/files.rs:285`, `NodeRow::blob_sha256`, `crates/mindmount-server/src/jobs.rs:123`, against `[u8; 32]` in `crates/mindmount-server/src/ingest.rs:21` and `crates/mindmount-server/src/api/headers.rs:156`) belongs to the `Sha256` newtype there. Not counted.

#### R-server-api-07 Concealment drops its own failure without a trace
- **Rules**: anti-empty-catch. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/app.rs:148-152`.
- **Evidence**: `Err(_) => obstruction.concealed().into_response(),`. Answering `not_found` is the right safe default, but a DB outage or pool timeout then looks like a run of 404s with no log line.
- **Fix**: `Err(error) => { tracing::warn!(error = %error.message, code = ?error.code, "could not decide obstruction answer; concealing"); obstruction.concealed().into_response() }`.

#### R-server-api-08 "At least 1" limits are checked after parsing with eight hand-written validators
- **Rules**: type-newtype-validated. **Impact**: LOW. **Theme**: 3. (Related: ST-T09, R-mount-rest-06.)
- **Where**: `crates/mindmount-server/src/config.rs:177-218`, `:257-514` (each limits group has `positive_limits()` + `validate()`, plus the test-only `positive_keys()`), `:541-548` (`JobsConfig::validate` for `interval_secs`).
- **Evidence**: `fn positive_limits(&self) -> [NamedLimit; 5] { [("max_file_bytes", self.max_file_bytes), ...] }`. A new key left out of the list is silently allowed to be 0.
- **Fix**: Declare the fields as `NonZeroU64`, `NonZeroUsize` or `NonZeroU32`. serde rejects 0 at parse time and figment's error names the key; use sites call `.get()`. This deletes `NamedLimit`, `require_positive`, `widen`, every `positive_limits`/`validate` pair and `ConfigError::NotPositive`/`ZeroJobInterval`. If the `.get()` churn in `store/` is too high, keep the current approach.

#### R-server-api-09 `jobs.*_secs` stay raw `u64`, while `limits.*` durations deserialize to `Duration`
- **Rules**: serde-custom-with. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/config.rs:516-525` (audit: `:520-524`); conversions at `crates/mindmount-server/src/jobs.rs:237`, `:239`, `:241`, `:255`.
- **Evidence**: `let unreferenced_grace = Duration::from_secs(jobs.unreferenced_grace_secs);`. `Limits` documents the rule ("a `Duration` drops the key's unit suffix"); `JobsConfig` does not follow it.
- **Fix**: `#[serde(rename = "interval_secs", deserialize_with = "duration_from_secs")] pub interval: Duration`, and the same for the three grace and retention fields.

#### R-server-api-10 Query paths arrive as `String`, and each handler repeats parse plus scope check
- **Skipped as a duplicate**: see R-client-cli-02 (the server half is merged into that entry). Not counted.

#### R-server-api-11 The resolve-then-check preamble is copied three times in `files.rs`
- **Rules**: clean code (CLAUDE.md). **Impact**: LOW. **Theme**: 2.
- **Where**: `crates/mindmount-server/src/api/files.rs:49-59`, `:347-359`, `:626-637` (8 `resolve(..., state.config.limits.links.max_link_hops)` call sites crate-wide).
- **Evidence**: `let resolved = resolve(&mut tx, tenant.id, path, FollowFinal::Yes, state.config.limits.links.max_link_hops).await?; let mut access = Access::new(tenant.id, &tenant.caller);`
- **Fix**: A helper such as `async fn resolve_file(state, tx, tenant: &Tenant, path) -> AppResult<(Resolved, Access)>`, or `AppState::resolve(&mut tx, tenant, path, follow)` that supplies the hop limit. Related: SS-D06 (`Operation` bundle).

#### R-server-api-12 Inline reads copy the text they already own
- **Rules**: mem/own. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/api/files.rs:480-486`, `:495-497` (audit: `:481`), `:450-459` (`content.etag.clone()`, `media_type.clone()`).
- **Evidence**: `let bytes = bytes::Bytes::copy_from_slice(text.as_bytes());`. Every inline GET copies up to `max_inline_text_setting` (1 MiB by default) on a hot path, because `body_response` matches on `&content.payload` only so that `file_headers(&content)` can borrow it later.
- **Fix**: Set the headers first, or move the payload out (`std::mem::replace(&mut content.payload, Payload::Headers)`), then `Bytes::from(text)` and `.slice(..)`.

#### R-server-api-13 Stored `i64` sizes become `u64` in three different ways
- **Rules**: conv-tryfrom-fallible. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/api/files.rs:301` (`node.size_bytes.unwrap_or(0) as u64`), `:317` (`snapshot.size_bytes as u64`), `:692` (`u64::try_from(node.size_bytes.unwrap_or(0)).unwrap_or(0)`). See also R-server-store-17.
- **Evidence**: the same DB column gets a wrapping cast in one place and a checked conversion in another.
- **Fix**: Convert once at the row boundary (`NodeRow::size(&self) -> u64`, `SnapshotRow::size`) with `u64::try_from(..).unwrap_or(0)` and a comment on why negatives cannot occur.

#### R-server-api-14 `AppError`'s `Display` prints the `Debug` form of the code
- **Rules**: type-display-vs-debug. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/error.rs:21` (`#[error("{code:?}: {message}")]`); shown in `crates/mindmount-server/src/api/files.rs:657` and `crates/mindmount-server/src/jobs.rs:227`, `:299`.
- **Evidence**: logs read `Unavailable: object storage unavailable`, while the wire and the client use `unavailable`, so grepping logs for a code a client reported misses it.
- **Fix**: Render the wire name: `#[error("{code}: {message}")]` with a `Display` for `ErrorCode` in proto (see R-client-cli-01).

#### R-server-api-15 Background tasks are detached with no handle
- **Rules**: async-cancellation-token. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/jobs.rs:254-263` (job loop), `crates/mindmount-server/src/auth/jwt.rs:365-377` (one JWKS refresher per issuer; audit `:367`).
- **Evidence**: `tokio::spawn(async move { ... loop { interval.tick().await; ... } });` with the `JoinHandle` dropped. Graceful shutdown drains HTTP but cannot stop or wait for a job pass, and each `build_state` leaves a JWKS refresher running. The JWKS interval keeps the default `Burst` missed-tick behaviour, while the jobs loop chose `Delay` on purpose.
- **Fix**: Pass a `CancellationToken` (or return the `JoinHandle`s in `AppState` or `serve`) and `select!` on `token.cancelled()` in both loops. Cancel it after `axum::serve` returns. Set `MissedTickBehavior::Delay` on the JWKS interval.

#### R-server-api-16 JWT rejections leave no diagnostic, and validation is rebuilt per candidate key
- **Rules**: obs-levels-filter. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/auth/jwt.rs:256-279` (`verify` returns `Option<Claims>` and drops `jsonwebtoken`'s `ErrorKind`), `:268-272` (`Validation` built inside the per-key loop).
- **Evidence**: `if let Ok(data) = decode::<Claims>(token, &candidate.key, &validation) { return Some(data.claims); }`. A wrong `audience` or a skewed issuer clock answers "invalid or expired token" with nothing in the logs.
- **Fix**: Keep the last `ErrorKind` and emit `tracing::debug!(reason = ?kind, alg = ?header.alg, "token rejected")` (never the token). Build the `Validation` once per issuer, outside the candidate loop. Related: ST-T10.

#### R-server-api-17 Auth depends on api, and tenancy holds an endpoint body
- **Rules**: proj (module layering). **Impact**: LOW. **Theme**: 2.
- **Where**: `crates/mindmount-server/src/auth/open.rs:5` (`use crate::api::headers::text_header`), `crates/mindmount-server/src/tenancy.rs:42-70` (audit: `:47`; `readable_ids` builds a `ReadableIdsResponse` from store queries).
- **Evidence**: authentication is a layer below the HTTP handlers but imports from them; `readable_ids` sits apart from the ACL code in `store::acl`.
- **Fix**: Move `text_header` to a small `http_util` module (or into `auth`) used by both. Move `readable_ids` into `store::acl` next to `readable_carriers_within_paths`.

#### R-server-api-18 The same header parameter docs are copy-pasted 15 times in OpenAPI annotations
- **Rules**: openapi, DRY. **Impact**: LOW. **Theme**: 2.
- **Where**: `"x-mindmount-context" = Option<String>, Header, description = "JSON audit context recorded with the change"` in `crates/mindmount-server/src/api/admin.rs` (6), `tree_ops.rs` (4), `files.rs` (3), `batch.rs` (1), `history.rs` (1); the idempotency-key and files-path params repeat the same way in `files.rs` and `tree_ops.rs`.
- **Evidence**: header names are typed again as literals next to the proto constants (`CONTEXT_HEADER`, `IDEMPOTENCY_KEY_HEADER`).
- **Fix**: `#[derive(utoipa::IntoParams)] #[into_params(parameter_in = Header)] struct ContextHeader { #[param(rename = "x-mindmount-context")] context: Option<String> }` (and `IdempotencyHeader`, `FilePathParam`), then `params(ContextHeader)` in each `#[utoipa::path]`. The OpenAPI snapshot must stay equal.

### server-store report (`crates/mindmount-server/src/store/`)

#### R-server-store-01 Tenant, node, carrier and operation ids are all `Uuid`; hashes are `Vec<u8>`/`[u8; 32]`; versions and change ids are both `i64`
- **Rules**: type-newtype-ids. **Impact**: HIGH. **Theme**: 3. (Merged with `R-server-api-06`.)
- **Where**: `crates/mindmount-server/src/store/audit.rs:92-120` (constructors), `crates/mindmount-server/src/store/acl.rs:107-127` (`repoint_descendants(.., from: Uuid, to: Uuid)`), `crates/mindmount-server/src/store/anchors.rs:19-26` (`insert_anchor(conn, tenant: Uuid, physical, acl_node_id: Uuid, ..)`), `crates/mindmount-server/src/store/preconditions.rs:30` (`existing: Option<(Uuid, i64)>`), `crates/mindmount-server/src/store/audit.rs:216-224` (`SnapshotRecord { blob_sha256: Option<&[u8]>, content_sha256: &[u8] }`), `crates/mindmount-server/src/store/history.rs:456-460` (Vec to `[u8;32]` re-validation), `crates/mindmount-server/src/api/files.rs:654-` (`AppendBase { node_id: Uuid, version: i64 }`), `crates/mindmount-server/src/error.rs:46-50` (`link_carriers: Vec<Uuid>`, `node_carrier: Uuid`). About 60 store signatures take `tenant: Uuid` next to other `Uuid`s; 127 `tenant: Uuid` parameters crate-wide. Digests are `Vec<u8>` in `crates/mindmount-server/src/api/files.rs:285` (`StoredBody::Blob`), `NodeRow::blob_sha256` and `crates/mindmount-server/src/jobs.rs:123`, but `[u8; 32]` in `crates/mindmount-server/src/ingest.rs:21` and `crates/mindmount-server/src/api/headers.rs:156`.
- **Evidence**: `pub fn moved(node_id: Uuid, old_path: &FsPath, path: &FsPath, old_acl_node_id: Uuid, acl_node_id: Uuid)` and `pub fn acl(node_id: Uuid, path: &FsPath, acl_node_id: Uuid, old_acl_node_id: Uuid)` put old and new carriers in opposite orders; `ChangeRecord::acl(carrier, &resolved.physical, carrier, resolved.carrier_id)` (`acl.rs:280`) is four positional ids where any swap compiles.
- **Fix**: `#[derive(Copy, Clone, Eq, Hash, sqlx::Type)] #[sqlx(transparent)] struct TenantId(Uuid); struct NodeId(Uuid); struct CarrierId(Uuid);` (`NodeId::as_carrier()` where a node becomes one), `struct Sha256([u8; 32])` with a `sqlx::Decode` that checks length once, `struct Version(i64)`, `struct ChangeId(i64)` (see R-client-cli-11 for the proto side). Start with `ChangeRecord`, `Precondition`, `Resolved.carrier_id`, `NodeRow.{id, acl_node_id}`; the compiler then finds the rest. Align argument order (old before new) or make the audit constructors take a small struct. `TenantId` has the most call sites and is done together with the `Operation` bundle of SS-D06 (decided).

#### R-server-store-02 "Readable carriers" is `Option<&[Uuid]>`, where `None` means "everything"
- **Rules**: type-option-nullable, type-enum-states. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/store/access.rs:108,181,366-369,392-413`, `crates/mindmount-server/src/store/write.rs:92-94,189`, `crates/mindmount-server/src/store/history.rs:194`, `crates/mindmount-server/src/store/listing.rs:73,265`, `crates/mindmount-server/src/store/search.rs:48`, `crates/mindmount-server/src/store/acl.rs:404`; about 25 signatures (9 `Option<&[Uuid]>` in the audit's count) and 3 hand-written `is_none_or(|ids| ids.contains(..))` copies.
- **Evidence**: `readable_carrier_ids` returns `Ok(None)` for "no filter" and `Ok(Some(Vec::new()))` for "nothing readable"; `write.rs:189` binds `readable.unwrap_or_default()`, which turns "all" into "none" (harmless there because it feeds an `ORDER BY`).
- **Fix**: `enum Readable { All, Only(Arc<[CarrierId]>) }` with `fn allows(&self, c: CarrierId) -> bool` and `fn sql_filter(&self) -> Option<&[CarrierId]>` (the one place the `NULL`-means-all SQL convention lives). It deletes `write.rs::is_readable` and the two inline closures. This is the ACL filter: one `unwrap_or_default()` in a `WHERE` would hide or reveal everything.

#### R-server-store-03 Every sqlx failure becomes `internal(error.to_string())` with no operation named
- **Rules**: err-context-chain, err-source-chain. **Impact**: MEDIUM. **Theme**: 3. (Overlaps `R-server-api-01`.)
- **Where**: 69 `fetch_*`/`execute` sites in `crates/mindmount-server/src/store/` ending `.await?` through `impl From<sqlx::Error> for AppError` (`crates/mindmount-server/src/error.rs:229-241`); `crates/mindmount-server/src/store/node.rs:161`-`165` (`stored_path` drops the parse error).
- **Evidence**: `fetch_node` (`node.rs:168-176`) on a vanished id logs "no rows returned by a query that expected to return at least one row"; nothing says it was `fetch_node` called from `set_metadata`, `create_link` or `put_anchor`.
- **Fix**: A small extension trait that keeps the retryable classification and adds the op: `trait DbContext<T> { fn db(self, op: &'static str) -> AppResult<T>; }` used as `.await.db("fetch_node")?`, or `#[tracing::instrument(skip_all, fields(tenant = %tenant))]` on the public store entry points (`commit_write`, `move_path`, `delete_folder`, `set_acl`, ...). Have `stored_path` include the raw path and the `PathError` in the message (as `node.rs::link_target` does through `ColumnDecode`).

#### R-server-store-04 Write bodies are 80-115 line closures inside `with_locked_retry`
- **Rules**: function size and single responsibility (CLAUDE.md). **Impact**: MEDIUM. **Theme**: 2.
- **Where**: `crates/mindmount-server/src/store/moves.rs:325-423` (move body about 100 lines; audit: `:320`), `crates/mindmount-server/src/store/write.rs:304-418` (`write_locked` about 115 lines; audit `:272`), `crates/mindmount-server/src/store/links.rs:91-164` (`create_link` about 75; audit `:86`), `crates/mindmount-server/src/store/search.rs:366-459` (`glob` about 95), `crates/mindmount-server/src/store/tree.rs:36-125` (about 90 lines, closure-in-loop `entry(..)`).
- **Evidence**: `crates/mindmount-server/src/store/batch/write.rs:115-119` already shows the better shape: `|Locked { tx, resolved, .. }| Box::pin(write_locked_batch(tx, tenant, caller, request, items, resolved))`. `grep` was split into `grep_scope` + `GrepRun`, but `glob` was not.
- **Fix**: Name each body (`async fn move_locked(..)`, `async fn create_link_locked(..)`) and split along the steps the comments name: in `move_path`, `replaced_destination(..) -> Option<NodeRow>` and `destination_carrier(..)`; in `write_locked`, `store_content(..) -> (inline, blob_sha, orphan)` and `upsert_node(..)`; in `glob`, a `glob_scope(..)` mirroring `grep_scope`.

#### R-server-store-05 Duplicated SQL fragments: the subtree range predicate and the `NODE_COLUMNS` loaders
- **Rules**: anti-duplication. **Impact**: MEDIUM. **Theme**: 2.
- **Where**: subtree predicate `(path = $2 OR (path > $3 AND path < $4))` with the same four binds at `crates/mindmount-server/src/store/subtree.rs:31`, `folders.rs:24`, `:85`, `moves.rs:27`, `:203`, `:217` (6). `SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND ...` at `node.rs:169`, `batch/write.rs:454`, `resolver.rs:69`, `listing.rs:215` (byte-identical to `resolver.rs`), `batch/lookup.rs:35`. `DELETE FROM nodes WHERE tenant_id = $1 AND id = $2` at `files.rs:131`, `links.rs:197`, `anchors.rs:223`. Identical row structs `files.rs:34 LinkToFile` and `folders.rs:27 LinkRow`. (All under `crates/mindmount-server/src/store/`.)
- **Evidence**: `listing.rs:215-221` re-implements `resolver::rows_at` (`chain_sql()` is the same string).
- **Fix**: `node.rs` owns `fetch_nodes_by_ids` and `fetch_nodes_by_paths` (`listing` calls the latter); a `struct SubtreeRange { root, lower, upper }` from `FsPath` with a `bind_to(query)` helper and one `const SUBTREE_WHERE`; one `delete_node(conn, tenant, id)`; one `LinkRow`. The range form is load-bearing (RLS index rule: bounds must be bound parameters), so every copy must be exact.

#### R-server-store-06 Positional tuple rows of same-typed `String`s
- **Rules**: type-no-stringly, anti-stringly-typed. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/store/search.rs:109` (`type ScopeRow = (String, String, String, String, Option<Uuid>)`), `crates/mindmount-server/src/store/moves.rs:240` (`(String, String, Uuid)`), `:119` (`(Uuid, String)`), `crates/mindmount-server/src/store/write.rs:176` (`(String, Uuid, String)`), `crates/mindmount-server/src/store/acl.rs:220` (`(String, String, bool, bool)`), `crates/mindmount-server/src/store/idempotency.rs:174` (`(i16, Option<Value>)`), `crates/mindmount-server/src/store/history.rs:496` (`(String, i64)`).
- **Evidence**: `for (link, target, target_carrier) in pairs` (`moves.rs:247`): swapping `l.path, t.path` in the SQL compiles and silently inverts the "link inside its own target" check.
- **Fix**: `#[derive(sqlx::FromRow)] struct LinkInSubtree { link_path: String, target_path: String, target_carrier: Uuid }` etc., with `AS` aliases in the SQL. The file already uses named `FromRow` structs elsewhere (`SubtreeRow`, `ChangeRow`, `VersionRow`).

#### R-server-store-07 Stored paths are `String` in row types and re-parsed at 17 call sites
- **Rules**: api-parse-dont-validate. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/store/node.rs:63` (`NodeRow.path`), `SubtreeRow.path`, `LinkRow.path`, `ChangeRow.{path, old_path}`, `SnapshotRow.recorded_path`, `VersionRow.recorded_path`; `stored_path(&row.path)?` at 17 sites (`files.rs:150`, `folders.rs:106,110`, `moves.rs:153,248,249,270`, `acl.rs:140,457`, `history.rs:195,196,244,297,504`, `batch/lookup.rs:51`, `batch/read.rs:480`) plus `tree.rs:83` re-implementing it.
- **Evidence**: `node.rs:118-121` already decodes `target_path` into `FsPath` at the row boundary (`ColumnDecode`), while `path` next to it stays a `String`. (The dead `NodeRow::fs_path` helper the report mentions was removed in PR #3.)
- **Fix**: Implement `sqlx::Decode/Type` for `FsPath` (or a `StoredPath` wrapper in the server crate if proto must stay sqlx-free) and type the row fields as `FsPath`. The `stored_path` calls disappear. Related: the open `listing.rs:338` first-pass finding and the `batch/read.rs:415/:480` item in the PR #3 section.

#### R-server-store-08 Wildcard arms over owned enums (PARTIAL)
- **Rules**: pat-exhaustive-enum. **Impact**: MEDIUM. **Theme**: 3.
- **Where (remaining part only)**: `crates/mindmount-server/src/store/search.rs:728` (`_ => usize::from(matching.next().is_some())` over `GrepOutput`) and `crates/mindmount-server/src/store/batch/read.rs:113` (`_ => None` over `(ReadBatchTarget, bool)`). Fixed in PR #3: `Precondition::check_named` (`crates/mindmount-server/src/store/preconditions.rs:46-66`) now lists every `(Self, Option)` pair with no wildcard.
- **Evidence**: `_ => usize::from(matching.next().is_some()),` (`search.rs:728`). A new variant takes the wildcard path without a compile error.
- **Fix**: List the remaining cases explicitly in both matches, so a new variant is a compile error.

#### R-server-store-09 Two ways to detect "ran out of the search budget", one a heuristic
- **Rules**: err-custom-type. **Impact**: MEDIUM. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/store/budget.rs:43-56` (`within_budget` on `sqlx::Error`, by SQLSTATE) vs `:59-61` (`ran_out_of_time`: `code == Unavailable && now >= deadline`), used at `tree.rs:138-142`, `search.rs:216-220`; the `limit_statement_time == Exceeded` match is repeated at `tree.rs:135`, `search.rs:208,279,412,760`, `history.rs:114`.
- **Evidence**: `ran_out_of_time` exists because `From<sqlx::Error>` already flattened the timeout into a generic 503. Any other `Unavailable` (pool timeout, "database busy; retry") after the deadline is reported as a partial result instead of an error.
- **Fix**: Map SQLSTATE 57014 to a distinct marker in `From<sqlx::Error>` (for example a `statement_timeout: bool` on `AppError`, or a reason enum) and offer one helper `async fn budgeted<T>(conn, deadline, f) -> AppResult<Option<T>>` that sets the timeout and maps the timeout to `None`. Needs R-server-api-01 (a source or kind on `AppError`) first.

#### R-server-store-10 `search.rs` is three features in 1042 lines, and `impl Access` is spread over four files
- **Rules**: proj-mod-by-feature. **Impact**: MEDIUM. **Theme**: 2.
- **Where**: `crates/mindmount-server/src/store/search.rs` (scope discovery `open_search_root`, `SCOPES_SQL`, `visible_scopes` used by `tree.rs`; glob; grep). `impl Access<'_>` blocks at `crates/mindmount-server/src/store/access.rs:160`, `subtree.rs:41`, `links.rs:216`, `write.rs:96`. `line_bytes` lives in `crates/mindmount-server/src/store/batch/mod.rs` but `search.rs:18` uses it; `edit::validate_metadata` is used by `batch/write.rs`; `node.rs` holds both the row type and the `stat` operation.
- **Evidence**: `tree` depends on `search` for its root, which is a surprising edge, and finding what `Access` can check means grepping four modules.
- **Fix**: `store/search/{mod.rs (SearchRoot, scopes), glob.rs, grep.rs}`; keep `Access` methods in `access.rs` (move `check_subtree_writable`, `link_target_perm`, `check_file_write`, `check_single_file_write`); move `line_bytes` to a small `ndjson.rs`; move `stat` to `stat.rs` or `files.rs`.

#### R-server-store-11 Duplicated small helpers
- **Rules**: anti-duplication. **Impact**: LOW. **Theme**: 2.
- **Where**: `x.if_version.map_or(Precondition::None, Precondition::IfVersion)` at `crates/mindmount-server/src/store/edit.rs:90,175`, `history.rs:437`, `batch/write.rs:285`; audit-context wrapping `RequestContext { context: Some(json!({.., "caller_context": request.context})), ..request.clone() }` at `links.rs:146`, `anchors.rs:84`, `acl.rs:242`; `serde_json::to_value(..).map_err(|e| AppError::internal(e.to_string()))` at `settings.rs:55` though `idempotency::to_json` exists.
- **Evidence**: the same three lines in three places.
- **Fix**: `impl From<Option<i64>> for Precondition` (or `Precondition::if_version(Option<i64>)`); `RequestContext::with_audit_fields(serde_json::Value)`; reuse `to_json`.

#### R-server-store-12 Audit `context` JSON is written and read through ad-hoc keys
- **Rules**: type-no-stringly. **Impact**: LOW. **Theme**: 3.
- **Where**: written with `json!({"target": .., "traverse": .., "caller_context": ..})` at `crates/mindmount-server/src/store/links.rs:147`; read via `const LINK_TARGET_FIELD: &str = "target"` at `crates/mindmount-server/src/store/history.rs:56,241`; anchors `json!` variants at `crates/mindmount-server/src/store/anchors.rs:52-63`.
- **Evidence**: the redaction in `conceal_link_target` depends on the writer using the same key, and the constant is not used by the writer.
- **Fix**: `#[derive(Serialize, Deserialize)] struct LinkAuditContext { target: FsPath, traverse: bool, caller_context: Option<Value> }` used on both sides (same for `AnchorChange::context`).

#### R-server-store-13 Whole `NodeRow`s (including `metadata` JSON) are cloned to read two fields
- **Rules**: own-borrow-over-clone. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/store/access.rs:335` (`check_existing_file` returns `file.clone()`), `links.rs:193`, `anchors.rs:206-208`, `acl.rs:324-326`, `moves.rs:357` (about 5 places).
- **Evidence**: `Ok((file.clone(), perm))`.
- **Fix**: Return `&'r NodeRow` from `check_existing_file`, like `classify_target` does (`Target::Entry(&'r NodeRow, Perm)`); elsewhere use `resolved.node.as_ref().filter(..)`. `batch/read.rs::read_item` owns its `Resolved`, so it can `resolved.node.take()`.

#### R-server-store-14 `Destination::File` carries nothing and points at `Resolved::node`
- **Rules**: type-enum-states. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/store/moves.rs:36-42`, then `:357-359` (audit: `:358`).
- **Evidence**: `destination.node.clone().ok_or_else(|| AppError::internal("a file destination without its node"))`.
- **Fix**: `Destination::File(&'r NodeRow)` (as `Target::Entry` does); the internal-error branch goes away.

#### R-server-store-15 One concept with three names; two types named `Scope`; `locks` vs `locking`
- **Rules**: name-*. **Impact**: LOW. **Theme**: 2.
- **Where**: carrier id is `Resolved.carrier_id`, `LinkTarget.carrier`/`NodeBelow.carrier`, `NodeRow.acl_node_id`/`ChangeRecord.acl_node_id`; `Resolved.snapshots: bool` vs `NodeRow.snapshots: SnapshotPolicy`; `crates/mindmount-server/src/store/history.rs:173 Scope` and `crates/mindmount-server/src/store/search.rs:36 Scope`; `crates/mindmount-server/src/store/batch/read.rs:24 Budget` next to the `budget` module (a different budget); modules `crates/mindmount-server/src/store/locks.rs` (advisory locks, 52 lines) and `crates/mindmount-server/src/store/locking.rs` (resolve, lock, retry).
- **Evidence**: three names for the carrier id; two `Scope` types.
- **Fix**: Settle on "carrier" in Rust (`carrier_id`) and keep `acl_node_id` only in SQL; rename to `keeps_snapshots`, `ChangeScope`/`SearchScope`, `ResponseBudget`; fold `locks.rs` into `locking.rs` or rename it `advisory_locks.rs`. Do it with R-server-store-01.

#### R-server-store-16 Map indexing that panics on a broken invariant inside a request
- **Rules**: anti-panic-expected. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/store/batch/write.rs:312` (`nodes[id]`), `:352` (`inserted[p.resolved.physical.as_str()]`), `:482`, `:502` (`nodes[id]`), `:500` (`change_ids[id]`); `crates/mindmount-server/src/store/search.rs:342` (`&physical[scope.physical.as_str().len() + 1..]`).
- **Evidence**: a planner or RLS surprise becomes a worker panic instead of a 500.
- **Fix**: `.get(..).ok_or_else(|| AppError::internal("batch row missing"))?`.

#### R-server-store-17 Lossy or sign-changing `as` casts
- **Rules**: conv-tryfrom-fallible. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/store/files.rs:51` (`node.size_bytes.unwrap_or(0) as u64`), `crates/mindmount-server/src/store/listing.rs:83,92` (`(2 * limit + 2) as i64`), `crates/mindmount-server/src/store/search.rs:163` (`as i64`), `crates/mindmount-server/src/store/batch/write.rs:176` (`len() as i64`), page-size comparisons `page.len() as i64 == PREFIX_PAGE` at `crates/mindmount-server/src/store/batch/read.rs:470`, `crates/mindmount-server/src/store/search.rs:431,781`. See also R-server-api-13.
- **Evidence**: `node.size_bytes.unwrap_or(0) as u64` wraps a negative `i64`.
- **Fix**: Declare page constants as `usize` and convert once with `i64::try_from` at the bind; `u64::try_from(size).unwrap_or(0)` for sizes.

#### R-server-store-18 Positional booleans at call sites
- **Rules**: anti-stringly, bool params. **Impact**: LOW. **Theme**: 3.
- **Where**: `create_link(.., traverse: bool)` (`crates/mindmount-server/src/store/links.rs:83`), `NodeRow::to_entry(shown, can_write: bool)` (about 12 calls, many `true`), `WriteKind::change_op(created: bool)` (`crates/mindmount-server/src/store/write.rs:51`), the `tree.rs:84` closure `entry(kind, implicit, link_target, size_bytes)`.
- **Evidence**: `to_entry(shown, true)` cannot be read without the signature.
- **Fix**: Pass `Perm` to `to_entry` (it exists) and use a `Traverse::{Yes, No}` like `FollowFinal`; build `TreeEntry` with a named helper.

#### R-server-store-19 Hand-written `Ok/Err` re-wrapping
- **Rules**: pat-let-else, err-question-mark. **Impact**: LOW. **Theme**: 2.
- **Where**: `crates/mindmount-server/src/store/idempotency.rs:206-209` (`match resolve(..).await { Ok(r) => access.check(..).await.map(|_| ()), Err(e) => Err(e) }`), `crates/mindmount-server/src/store/batch/write.rs:330-333`, `crates/mindmount-server/src/store/batch/read.rs:175-185`.
- **Evidence**: `Err(error) => Err(error)` re-wraps an error unchanged.
- **Fix**: An inner `async fn` using `?`, whose `AppResult` the caller classifies once.

#### R-server-store-20 `with_locked_retry` needs `BoxFuture` + `PhantomData` + `Box::pin` at 12 call sites
- **Rules**: closure-fn-trait-bounds. **Impact**: LOW. **Theme**: 3.
- **Where**: `crates/mindmount-server/src/store/locking.rs:63-102` (audit: `:68`, `:80`); every caller wraps `Box::pin(async move { .. })`.
- **Evidence**: `PhantomData<&'c &'env ()>` and `BoxFuture` to express a borrow.
- **Fix**: A spike: `body: impl AsyncFnMut(Locked<'_, L::Locked>) -> AppResult<T>` should express the same borrow without boxing or the phantom lifetime. If higher-ranked inference with borrowed arguments does not compile cleanly, keep the current documented design.

#### R-server-store-21 The central types have no field docs
- **Rules**: doc-all-public. **Impact**: LOW. **Theme**: 2.
- **Where**: `crates/mindmount-server/src/store/resolver.rs:17-31` (`Resolved`; audit `:24-31`), `crates/mindmount-server/src/store/node.rs:60` (`NodeRow`), `crates/mindmount-server/src/store/audit.rs:35` (`ChangeRecord`), `crates/mindmount-server/src/store/write.rs:25` (`WriteRequest`); undocumented pub fns `fetch_node`, `locked_version` (it takes a row lock), `record_change` (returns the change id), `commit_write`.
- **Evidence**: what `requested`, `physical`, `carrier_id` and `snapshots` mean is learnt only from callers.
- **Fix**: One line per field or fn stating the rule, matching `write.rs` and `access.rs`.

#### R-server-store-22 Pure helpers are tested only through container-backed integration tests
- **Rules**: test-cfg-test-module. **Impact**: LOW. **Theme**: 1.
- **Where**: `crates/mindmount-server/src/store/edit.rs:26` (`edited_len`, `apply_edit`), `crates/mindmount-server/src/store/listing.rs:122` (`displaced_folder_candidates`, byte-order reasoning), `crates/mindmount-server/src/store/batch/read.rs:405` (`walk_start`), `crates/mindmount-server/src/store/batch/write.rs:34` (`first_nesting_ancestor`), `crates/mindmount-server/src/store/resolver.rs:113` (`evaluate_chain`), `crates/mindmount-server/src/store/moves.rs:178` (`check_rebased_lengths`), `crates/mindmount-server/src/store/history.rs:188` (`visible_entry`), `crates/mindmount-server/src/store/acl.rs:26` (`validate_entries`).
- **Evidence**: no `#[cfg(test)]` in `edit.rs`, `listing.rs`, `batch/*`, `resolver.rs`, `moves.rs`, `history.rs`, `acl.rs`.
- **Fix**: Small `#[cfg(test)] mod tests` like `preconditions.rs`, `locking.rs` and `search.rs` have. They run in milliseconds without Docker.

#### R-server-store-23 Single-file and batch writes duplicate the node UPDATE/INSERT column lists
- **Rules**: anti-duplication. **Impact**: LOW. **Theme**: 2.
- **Where**: `crates/mindmount-server/src/store/write.rs:340-379` (audit: `:341`) vs `crates/mindmount-server/src/store/batch/write.rs:377-445` (audit: `:378`); audit and snapshot steps `write.rs:383-412` vs `batch/write.rs:466-512`.
- **Evidence**: a new node column, or a change to `coalesce` semantics, must be made in four statements.
- **Fix**: The batch form is deliberately `unnest`-based, so full unification may not pay. At least keep the column list in one `const` and add a test that both paths produce identical rows.

### tests report (server, mount, CLI test code)

All findings here are theme 1. Related Part A findings are named where they overlap.

#### R-tests-01 Setup writes discard their response
- **Rules**: test-fixture, weak arrange. **Impact**: HIGH. **Theme**: 1.
- **Where**: about 262-265 statements of the form `app.root().put_text(..).await;` across `crates/mindmount-server/tests/it` (for example `moves.rs:112-114`, `tree.rs:52-53`, `browse.rs:296-297`, `files_write.rs:365`, `idempotency.rs:378`). `Actor::put_text` (`crates/mindmount-server/tests/common/mod.rs:377`) returns `reqwest::Response`, which is not `#[must_use]`.
- **Evidence**: `app.root().put_text("/a/x.md", "x").await;` then `assert_eq!(mv(&app, "/a", "/a/inside", false).await.status(), 400);`. If the seed fails, the test fails later with "expected 400, got 404" or passes, because several refusal tests assert a 4xx that a missing source also produces (`moves.rs:129`, the 404 checks in concealment and links).
- **Fix**: A seeding helper that asserts: `pub async fn seed_text(&self, fs_path: &str, body: &str) -> EntryMeta` that panics with the server's error body on a non-success status. Use it for all arrange-phase writes. Keep `put_text` for tests that assert on the write itself. `jobs.rs:28 put_blob` already does this check; generalise it.

#### R-tests-02 Refusals asserted by status code only, error code unchecked
- **Rules**: test-arrange-act-assert. **Impact**: HIGH. **Theme**: 1.
- **Where**: about 135 `assert_eq!(..status(), 4xx)` in `crates/mindmount-server/tests/it` against 24 checks of the body's `code` in the workspace. Heaviest: `history.rs` (39), `files_read.rs` (23), `idempotency.rs` (22), `acl.rs` (18), `edit.rs` (16), `moves.rs` (15). Examples: `moves.rs:115-129`, `history.rs:847-858`, `acl.rs:392-405` (`status_with_token` returns only the status), `concealment.rs:51-59`. PR #3 added another case: `settings.rs` `tenant_settings_need_a_token_whose_paths_cover_the_root` (see the PR #3 section).
- **Evidence**: `assert_eq!(mv(&app, "/b.md", "/c.md", false).await.status(), 409);`. 409 is shared by `already_exists`, `version_conflict`, `external_key_conflict`, `not_a_folder`.
- **Fix**: One typed helper in `tests/common`: `pub async fn assert_refused(response: reqwest::Response, status: u16, code: ErrorCode)` that checks the status and the typed `ErrorBody.code`, with the message in the failure. For concealment (a 404 that must look exactly like a real miss), also compare the body with the body of a genuinely missing path. It replaces the two local `error_of` helpers (`batch.rs`, `scopes.rs`). Related: ST-T01, ST-T06, ST-T10.

#### R-tests-03 Positive conditions are waited for with a fixed sleep instead of polling
- **Rules**: test-tokio-async (timing). **Impact**: HIGH. **Theme**: 1.
- **Where**: `crates/mindmount-server/tests/it/batch.rs:307` (the racer commits after a fixed 500 ms and the test assumes the batch is blocked on its INSERT; `files_write.rs:345-362` already polls `pg_stat_activity`); `crates/mindmount-mount/tests/it/read_large.rs:64,90,105,139,146,253` and `prefetch.rs:264` (`sleep(300ms)` "so the read-ahead finishes", then exact request counts); `crates/mindmount-mount/tests/it/write.rs:79` (`sleep(20ms)` so the mtime differs).
- **Evidence**: `tokio::time::sleep(Duration::from_millis(300)).await; assert_eq!(h.counts().since(&before)[RequestKind::Range], 2 + 4, ..)`.
- **Fix**: One `wait_until` helper per test crate (bounded, fixed or exponential poll, panics with a message): `pub async fn wait_until<F: Future<Output = bool>>(what: &str, mut ready: impl FnMut() -> F)`. Read-ahead: `wait_until("read-ahead", || async { h.counts().since(&before)[Range] == 6 })`. `batch.rs:307`: reuse the `files_write.rs` "blocked node insert" probe before committing.

#### R-tests-04 Five hand-rolled "poll until blocked" loops with their own constants
- **Rules**: test-fixture-raii, duplication. **Impact**: MEDIUM. **Theme**: 1.
- **Where**: `crates/mindmount-server/tests/it/concurrency.rs:95-124` (`LOCK_WAIT_POLL`/`LOCK_WAIT_LIMIT`), `concurrency.rs:585-599`, `locks.rs:146-161` (`POLL`/`WAIT_FOR_BLOCK`), `jobs.rs:~279-290` (`LEAD_POLL`), `files_write.rs:343-362` (`for _ in 0..200` x 50 ms, opens its own admin pool); also `crates/mindmount-server/tests/bench.rs:174`.
- **Evidence**: each is `loop { query; if done { return } assert!(started.elapsed() < LIMIT, ..); sleep(POLL) }`.
- **Fix**: Move `wait_until` (R-tests-03) and the "a statement waits on a lock" probe into `tests/common`.

#### R-tests-05 Metadata-freshness tests sleep past the real 1 s window
- **Rules**: test-tokio-async. **Impact**: MEDIUM. **Theme**: 1.
- **Where**: `crates/mindmount-mount/tests/it/`: about 24 sleeps of 1100 ms plus one 5.5 s (`LONG_AFTER_FAILURE`): `write.rs:129,198,882,938,962`; `read_small.rs:36,56,91,151`; `namespace.rs:44,141,657`; `read_large.rs:166`; `append.rs:103`; `lookup.rs:55`; `prefetch.rs:96`; `failures.rs:216,246,268,270`; `emptied_folders.rs:120,132,227,238,271`. The 1100 is a bare literal in 6 files and a separate `PAST_FRESHNESS` const in 2 (`failures.rs:207`, `emptied_folders.rs:15`).
- **Evidence**: `tokio::time::sleep(Duration::from_millis(1100)).await; // the cached record expires`. About 30 s of sleep in the core suite, with a 100 ms margin that a loaded box can eat.
- **Fix**: A `Harness::with_short_freshness()` (for example 50 ms) and one shared `const PAST_FRESHNESS` in `tests/common` derived from it. `MountConfig::metadata_freshness` is already configurable and `prefetch.rs:259` shows the pattern (sets 200 ms). Keep the 1 s default only in the test that asserts the default.

#### R-tests-06 JWT-mode tests have no typed actor
- **Rules**: test-fixture-raii. **Impact**: MEDIUM. **Theme**: 1.
- **Where**: 30 `spawn_jwt` uses and 78 raw `.bearer(..)`/`bearer_auth` calls in `crates/mindmount-server/tests/it`; local helpers `put_with_token` (`acl.rs:407`, `search.rs:303`), `status_with_token` (`acl.rs:392`, `concealment.rs:51`, +1), `jwt_app` (`history.rs:367`); `tree.rs:225-226`, `links.rs`, `anchors.rs` repeat `jwt.token(&app.tenant, "setup", ADMIN_SCOPES, None)` inline (7 times).
- **Evidence**: `history.rs:795-893`, a 98-line test, is mostly request plumbing around 6 assertions.
- **Fix**: Let `Actor` carry an optional bearer token (`app.with_token(&token)`) so the same `put_text/get_file/...` helpers work in both modes, and add `TestApp::spawn_jwt_with_admin()` returning the admin token. Lift the JWT keypair and issuer setup into the testkit: the CLI harness (`crates/mindmount-cli/tests/it/harness.rs:76-108`, `Issuer`) is a near copy of `crates/mindmount-server/tests/common/mod.rs:302-330` (`JwtIssuer`). Related: ST-D02, ST-D03.

#### R-tests-07 Grab-bag tests whose name hides part of what they assert
- **Rules**: test-descriptive-names, test-arrange-act-assert. **Impact**: MEDIUM. **Theme**: 1.
- **Where**: `crates/mindmount-server/tests/it/moves.rs:110` `rejects_bad_moves` (8 refusal cases, then a successful overwrite and its content); `crates/mindmount-cli/tests/it/every_command.rs:41` `every_command_runs_in_text_and_json` (lines 121-131 assert snapshot inheritance of anchors); `crates/mindmount-server/tests/it/history.rs:795` (98 lines, 3 behaviours); `folders.rs:73` (74 lines); `acl.rs:75` (70 lines). About 25 tests over 50 lines.
- **Evidence**: `assert_eq!(mv(&app, "/b.md", "/c.md", true).await.status(), 200);` at the end of `rejects_bad_moves`.
- **Fix**: Split the trailing "and also this works" parts into their own tests. For case tables, use an array of `(description, from, to, overwrite, status, code)` and pass `description` as the assert message (`concealment.rs` and `scopes.rs` already do).

#### R-tests-08 Invariants checked with a few hand-picked cases (no proptest)
- **Rules**: test-proptest-properties. **Impact**: MEDIUM. **Theme**: 1.
- **Where**: `crates/mindmount-proto/src/path.rs` tests (`to_url_tail`/`from_url_tail` round trip with 1 sample, `descendant_bounds` 2 samples, `rebase`, `is_same_or_descendant_of`; the server's subtree SQL depends on the bounds property); `crates/mindmount-server/src/store/search.rs:967-996` `required_literals` (6 patterns; correct only if "regex matches text implies text contains one of the literals"); `crates/mindmount-mount/src/buffer.rs` (`write_at`, `read_at`, `set_len`, `drop_front`, `append_from` against a `Vec<u8>` model; 20 hand-written cases).
- **Evidence**: no `proptest` in any `Cargo.toml`.
- **Fix**: Add `proptest` as a dev-dependency of proto, server and mount and write one property each, for example `FsPath::from_url_tail(&path.to_url_tail()).unwrap() == path` and "the descendant bounds contain exactly the descendants" (byte-order comparison mirrors `COLLATE "C"`; keep one DB-level check that the column uses it). Keep the example tests as documentation. Related: P-T04 (rebase cases).

#### R-tests-09 CLI output contract is checked only as "empty / non-empty / parses as JSON"
- **Rules**: test-snapshot-testing. **Impact**: MEDIUM. **Theme**: 1.
- **Where**: `crates/mindmount-cli/tests/it/every_command.rs:96-118` (text mode asserts only `stdout.is_empty() == (case.text == Empty)`; JSON mode only that stdout parses). `basics.rs` pins exact text for 5 commands; about 30 commands have no output check. Same idea for `crates/mindmount-server/tests/openapi.rs:47` (`openapi_document`).
- **Evidence**: `if mode == "json" { ran.json(); } else { assert_eq!(ran.stdout.is_empty(), case.text == Empty, ..) }`. A renamed JSON field or a changed column order passes today.
- **Fix**: `insta` snapshots per command and mode in this table test, with redactions for ids, etags and timestamps (`insta::with_settings!({filters => ..})`). A committed `openapi.json` snapshot would make API contract changes visible in review. Related: CC-T01 (unit tests for the text formatters; do both or pick one).

#### R-tests-10 Concurrency tests run on a current-thread runtime
- **Rules**: test-tokio-async. **Impact**: MEDIUM. **Theme**: 1.
- **Where**: no `flavor = "multi_thread"` anywhere in the workspace's tests; the testkit server is `tokio::spawn`ed onto the test's runtime (`crates/mindmount-testkit/src/lib.rs:230`). Affects `crates/mindmount-server/tests/it/concurrency.rs`, `tenancy.rs:37` (`resolve_is_stable_and_safe_under_concurrency`), and the mount `write.rs:420-440`, `namespace.rs`, `append.rs` races built on `tokio::spawn` + `is_finished()`.
- **Evidence**: with one thread, the std `Mutex`es, the file table and `InodeLock` are never contended in parallel; only Postgres-level interleavings are exercised.
- **Fix**: `#[tokio::test(flavor = "multi_thread", worker_threads = 4)]` on the tests whose point is in-process concurrency (mount core races, tenancy resolve, `concurrency.rs` cases not gated by a DB lock). Leave the rest on the default runtime.

#### R-tests-11 Temp files are cleaned up by hand or not at all
- **Rules**: test-fixture-raii. **Impact**: LOW. **Theme**: 1.
- **Where**: `crates/mindmount-mount/tests/common/mod.rs:259` (`unreachable_core` creates `temp_dir()/mindmount-mount-<uuid>` and never removes it); `crates/mindmount-server/tests/common/mod.rs:306-317` and `crates/mindmount-cli/tests/it/harness.rs:79-94` (write a public-key file and `let _ = remove_file` after spawn, which leaks when spawn panics); `crates/mindmount-server/tests/it/client.rs:356-358` (`token_path()`).
- **Evidence**: `let _ = remove_file(..)` after spawn.
- **Fix**: `tempfile::TempDir` or `NamedTempFile` (already a mount dev-dependency) held for the scope. For `unreachable_core`, return the `TempDir` with the core or store it in a small struct.

#### R-tests-12 Every owner-SQL helper opens and closes a fresh Postgres pool
- **Rules**: perf (tests). **Impact**: LOW. **Theme**: 1.
- **Where**: `crates/mindmount-server/tests/common/mod.rs:13-17` (`owner_pool()`, used by `owner_sql`, `owner_raw`, `make_carrier`, `db_insert_link`, `db_insert_anchor`; about 218 call sites); `files_write.rs:344` does the same inline.
- **Evidence**: each call pays a TCP connect and SCRAM auth, on the critical path of hundreds of tests and of the "testkit flakes under load" problem.
- **Fix**: A lazily built owner pool on `TestServer`, or a process-wide `OnceCell<PgPool>` in `tests/common`, reused by all helpers.

#### R-tests-13 `tests/common/mod.rs` layout
- **Rules**: proj, readability. **Impact**: LOW. **Theme**: 1.
- **Where**: `crates/mindmount-server/tests/common/mod.rs`: `use` items at lines 3-6 and again 19-23 mid-file; `impl TestApp` split into four blocks (40, 195, 300, 450); blanket `#![allow(dead_code)]` (also `crates/mindmount-mount/tests/common/mod.rs:1`, `crates/mindmount-cli/tests/it/harness.rs:1`). Unchanged by PR #3.
- **Evidence**: imports mid-file; one type split over four `impl` blocks.
- **Fix**: Imports at the top, one `impl TestApp` (or split by concern into `common/acl.rs`, `common/jwt.rs`, `common/routes.rs`). Since `tests/it/main.rs` compiles common once, drop `dead_code` or narrow it to the few items only `openapi` and `query_plans` use.

#### R-tests-14 `Ran::ok()` panics, shadowing the `Result::ok` idiom
- **Rules**: test-descriptive-names. **Impact**: LOW. **Theme**: 1.
- **Where**: `crates/mindmount-cli/tests/it/harness.rs:53-54` (`pub fn ok(self) -> Self`, asserts exit 0); used everywhere in CLI tests (`fs.run(..).await.ok();`).
- **Evidence**: `.ok()` reads as "discard the error", the opposite of what it does.
- **Fix**: Rename to `assert_success()` (or `succeeded()`).

#### R-tests-15 A few bare `is_ok()`/`is_err()` where the error is known
- **Rules**: test-arrange-act-assert. **Impact**: LOW. **Theme**: 1.
- **Where**: `crates/mindmount-server/tests/it/schema.rs:119` (`assert!(rejected.is_err(), "read transactions are READ ONLY")`; any error passes); `crates/mindmount-mount/tests/it/workdir.rs:102`; a few `is_some()` on optional fields (`history.rs:247`, `client.rs:188`). About 13 places, most fine. New instance from PR #3: see the PR #3 section. Related: ST-T10, M-T02, M-T04.
- **Evidence**: `assert!(rejected.is_err(), ..)` also passes on a syntax error.
- **Fix**: `schema.rs:119` should assert SQLSTATE `25006` (`read_only_sql_transaction`) via `err.as_database_error().unwrap().code()`.

## Introduced by PR #3

PR #3 (0bc86d4) made the audit find these new or worsened instances of existing patterns. Apart from the last item they fall under rules already listed in Part B. Section 4 of the audit found no regression in production code beyond these.

| # | Where | What | Related finding | Theme |
|---|---|---|---|---|
| 1 | `crates/mindmount-server/tests/it/settings.rs` `tenant_settings_need_a_token_whose_paths_cover_the_root` | `assert_eq!(put(limited.clone()).await.unwrap().status(), 403)` and `assert_eq!(get.status(), 403)` with no error code check. A 403 for another reason (scope instead of paths) would pass. Fix: assert the code through `assert_refused` (R-tests-02) | R-tests-02 | 1 |
| 2 | `crates/mindmount-server/src/auth/jwt.rs` test `rejects_a_token_that_is_not_valid_yet` | `assert!(auth.authenticate(&bearer(&future)).await.is_err())`: any rejection passes, not specifically the `nbf` one. Fix: assert `ErrorCode::Unauthenticated` (and that the cause is the `nbf` check). `crates/mindmount-server/tests/it/client.rs`'s `assert!(glob.is_ok(), "{glob:?}")` is fine | ST-T10, R-tests-15 | 1 |
| 3 | `crates/mindmount-mount/src/config.rs:117-119` | `Err(format!("range_chunk_bytes must be at most {MAX_RANGE_CHUNK_BYTES}"))`: `MountConfig::apply` gained another hand-built string error, and one more one-by-one check. Fix: the `ConfigError` enum of R-mount-rest-05, one policy as in R-mount-rest-06 | R-mount-rest-05, R-mount-rest-06 | 3 |
| 4 | `crates/mindmount-cli/src/commands/keys.rs` `write_key` | `file.set_permissions(Permissions::from_mode(mode))?;` and `file.write_all(pem.as_bytes())?;` without context. `open` names the file, but a failed chmod or write does not. Fix: `.with_context(\|\| format!("writing {}", ..))` on both | R-client-cli-05 | 3 |
| 5 | `crates/mindmount-server/src/store/batch/read.rs:415` (cursor) and `:480` (`shown: stored_path(..)?.rebase(&resolved.physical, prefix)`) | `FsPath::rebase` stays public and unchecked. The resolver now uses `try_rebase` and moves have `check_rebased_lengths`, but read-batch can still build a shown path over 4096 bytes, which a client then fails to deserialize as `FsPath`. Same class as the OPEN first-pass finding at `crates/mindmount-server/src/store/listing.rs:338`. Not a PR #3 regression. **Out of scope: behaviour bug, goes to GitHub issues.** Related, not out of scope: P-T04 (the `rebase` root test) | none | none |

Neutral note: `check_whole_tenant` (`crates/mindmount-server/src/api/admin.rs:29`) adds two more handler-level `check_requested_path` calls (at `:42` and `:57`). It is a named helper, so it does not make R-client-cli-02's "each handler repeats parse plus scope check" worse.
