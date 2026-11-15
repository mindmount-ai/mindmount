# Speed cleanup: simpler code for fewer lookups and cheaper batches

**Branch:** `feat/speed-fast` (PR #48). **Scope:** code added by the fewer-lookups and
cheaper-batches stages (`9fa1198~1..2816b09`). **Source:** a four-angle review (reuse,
simplification, efficiency, altitude) of that range, approved by the owner on 2026-11-15
(items A and B). The deeper redesign, one store for folder listings, comes after this plan.

## Global constraints

- **No behaviour change.** Same answers, same requests, same SQL semantics, same errors. Every
  existing test passes unchanged except where a test helper moves; no assertion is weakened.
- **Check each finding first.** Read the code before editing. If a finding is false or its fix
  would change behaviour, skip it and say why in the report. Do not widen the scope.
- **One commit per item or per small group of items in one file**, message
  `refactor(<scope>): <what>` or `perf(mount): <what>`, ending with
  `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Stage files by explicit path.
- Doc comments follow the surrounding style: the rule and its reason. No comments narrating
  the refactor.
- One `cargo test` at a time. No benchmark run.

## Task 1: server

1. **`store/batch/bulk.rs` `write_checked`:** the updates and inserts return full `NodeRow`s with
   `path`. Replace `inserted_ids`, `put_ids`, `nodes` and `written` with one
   `HashMap<String, NodeRow>` keyed by physical path; `written_node` returns `&NodeRow`; the two
   "missing" internal errors that cannot occur go away.
2. **`bulk.rs` `BulkWrite<T>` and `write_in_bulk`:** they only rename `Result`. Remove both;
   `check_and_write` matches `write_checked`'s result directly (or returns `TxEnd` itself,
   whichever is shorter).
3. **`store/locking.rs` `Opening` and `db.rs` `TxOpening`:** one enum for how a write transaction
   opens. Pass it to one `Db` method; remove `tenant_tx_generic_plans` and the `match` in
   `with_locked_attempt`. Keep the read-only opening out of the write path. If `TxEnd::split`
   has one call site, inline it as a `match` and drop its unit test.
4. **`store/batch/run.rs`:** the two `with_locked_attempt` call bodies (link-free lock first,
   and resolve-lock-resolve) differ only in the lock target and in where the settings come
   from. One body, parameterised by those two.
5. **`store/audit.rs` `insert_changes_sql!`:** replace the macro with a plain
   `INSERT_CHANGES_SQL` (`$1..$12`) and number the remember-keys statement after it inside
   `CHANGES_AND_KEYS_SQL`. Verify first which callers use `REMEMBER_KEYS_SQL` alone
   (`idempotency.rs`, `query_plans.rs`); keep their statements valid. Move `KeyColumns` and
   `check_keys_recorded` next to their one caller if that is the case. `query_plans` must pass.
6. **`batch/prefetch.rs` `BelowRow` and `write.rs` `NodeBelowRow`:** one row type (derive both
   `FromRow` and `Deserialize`) with one conversion to `NodeBelow`; share the bounds set-up if
   it is the same.
7. **The batch `UPDATE_FILES_SQL` and the single-file update in `write.rs`:** share the SET
   column list as a constant, as `NEW_FILE_COLUMNS` does for inserts, with the same kind of test
   tying them.
8. **`store/stat.rs` permission capping:** the scope cap (`bypass || (x && caller.scopes.x)`)
   is written three times. One helper in `store/access.rs` used by `stat.rs` and, where it is
   the same rule, by `carrier_perm`/`carrier_perms`.
9. **Tests:**
   - Move the statement-counting helpers (`counted_statements`, `opens_or_commits` in
     `tests/it/batch.rs`) to `tests/common/mod.rs` next to `statements_of`; `browse.rs` uses
     them instead of its own closures.
   - One `spawn_counting()` helper for the counting-app set-up (role, one connection, warm-up),
     used by its five copies, with the one-connection comment once.
   - `tests/query_plans.rs`: one plan-tree walker (`plan_nodes`) used by `seq_scans`,
     `arbiters`, `prunes_at_start`, `index_names`, `uses_index` and, if it fits, `violations`.

Checks: `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`,
`cargo test -p mindmount-server --test it`, `cargo test -p mindmount-server --test query_plans`.
The statement-count tests must still show 5/5/5.

## Task 2: mount

10. **`Entry::saves_on_base()`:** one method for "a save carrying `If-Match`", used by
    `queue.rs` `carries_if_match` and by the sender's `must_match` set (`sender.rs`). Check the
    two current rules agree on deletes before merging them.
11. **`core/recent_listings.rs`:** `note_miss` and `note_miss_in_local_folder` become one
    `note_miss(folder, now, made_here)`; one `Listed::new` replaces the two constructions in
    `record` and `ListTicket::listed`.
12. **`core/lookup.rs` `server_meta_for_lookup`:** after `Miss::Stat` nothing was awaited, so
    skip the second `known_without_asking` and go straight to `fetch_meta`. Re-check only after
    `Miss::List` and `Miss::Wait`.
13. **`group_commit/queue.rs` `holds_at_or_below`:** it scans every queued and waiting path
    under the writers' lock, from each kept "not found" answer. Make it cheaper without changing
    its answer: an exact-path lookup first, then a range query for descendants if the maps can be
    ordered (`BTreeMap`, range from `path + "/"`). If that is not a small, clean change, skip it
    and say so.
14. **`meta.rs`:**
    - `own_change_above`: update ancestor records in place (`get_mut`) instead of remove and
      re-insert.
    - `drop_absences_above`: return early when no absence is held (keep a count of absence
      records, or check cheaply), so most `put_at`/`put_own` calls walk no ancestors.
15. **`recent_listings.rs` `touch`:** clone the folder path only when inserting a new entry;
    leave recency untouched when the folder is already the newest.
16. **Tests and small reuse:**
    - `is_missing`/`is_found` (three copies in `tests/it/`) move to `tests/it/common`.
    - `folder_prefetch.rs`: `WINDOW + MARGIN` is `PAST_DEFAULT_FRESHNESS`; use it.
    - `is_local_folder` (`lookup.rs`) and `is_folder_here` (`own_changes.rs`) share one inode
      lookup helper.
    - `core/write/upload.rs` `outcome_unknown` uses `errno.rs` `is_no_answer`.

Checks: fmt, clippy, `cargo test -p mindmount-mount --lib`, `cargo test -p mindmount-mount --test it`.

## Task 3: whole-branch checks

`cargo test --workspace`, the CLI dependency check, and `docker/mount-e2e/run.sh --bench` (no
request budget may be raised: the requests must not change).
