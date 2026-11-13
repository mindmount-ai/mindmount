# Speed, faster lookups: design

**Status:** the three changes below were approved by the owner on 2026-11-13; this spec writes
them down with the rules the code must keep. Stacked on branch `feat/speed-fast` (PR #48, spec
`2026-11-12-speed-fast.md`) and judged with the same harness, `docker/mount-bench/`.

## Problem

PR #48's cloud-like run (`20261113T082225Z`: Postgres +1 ms, S3 +20 ms per round trip) still
misses its gates (`npm ci` 29×, `rm -rf node_modules` 789×). The largest cost is now
`GET /v1/stat`:

| Step | Stats (of which 404) | Server time in stat, summed | Other |
|---|---|---|---|
| `npm ci` | 30,500 (14,244) | 280.4 s, about 9 ms each | 1,548 batches, 71.6 s |
| `npm install after the bump` | 14,352 (3,023) | 108.4 s | |
| `rm -rf node_modules` | 15,762 (8) | 109.9 s | 3,840 batches of 2–3 items, 126.0 s |
| `git checkout` | 10,743 (1,527) | 72.5 s | |
| `git status` | 4,317 (169) | 31.5 s | |

Two causes:

1. **A stat costs several Postgres round trips.** `store/stat.rs` opens a read transaction, then
   `resolve` (one query for the path's chain), then `Access::classify_target`: one query for the
   carrier's permission and, for a missing name or an implicit folder, one for the readable
   carriers and one for "something readable below". With the commit, a `404` costs six round
   trips, each paying the profile's delay.
2. **The mount asks once per name.** `npm` probes many names that do not exist in folders that
   do; each is its own `404` stat. `rm -rf` stats each file before it unlinks it (the record is
   older than 1 s by then), and each `unlink` waits for that stat before its delete is queued, so
   the deletes reach the queue a few at a time and leave in tiny batches.

How many stats each folder took could not be counted: the server log has no paths.

## Changes

### 1. One-query `stat` (server)

- **Common case:** no link anywhere on the requested path's chain. One statement loads the
  chain's rows, the caller's permission on each of their carriers, and, only when the answer
  depends on it (no row at the path, or a folder row the caller cannot read), whether anything
  readable lies below the path. With opening and committing the read transaction, a stat costs
  three round trips: open, query, commit.
- The rows go through the resolver's existing chain rule (`evaluate_chain`), so a file on the
  way gives the same `not_a_directory` with the same obstruction as today, and the answer goes
  through the same decision as `Access::classify_target`, moved into one pure function both use.
- **Links:** when the chain holds a link (on the way, or the final entry, which needs the link
  target check), the stat runs today's code (`resolve`, `classify_target`, `link_target_perm`) in
  the same transaction.
- **Same answers as today:** file, link, anchor, implicit folder, anchor the caller cannot read
  (shown as an implicit folder), `404` for missing and for hidden, `403` outside the token's
  paths, the obstruction rules. An `fs:admin` caller bypasses the ACL as today.

### 2. `unlink` uses an older record (mount)

- `unlink` of a name whose record is a file or a link with an ETag queues its delete on that
  record, whatever its age, as long as the mount still holds it (records are dropped once their
  request was sent more than 120 s ago, spec "Read path and caching"). No stat.
- This is safe because the queued delete carries `IfMatch(base ETag)`: the server refuses it if
  the file changed since the record.
- Unchanged: no record means a stat, as today; a record of a folder (or no ETag) means a stat
  too, so `EISDIR` is never answered from an old record; `unlink` of a local folder is `EISDIR`;
  local origins (a create not saved yet, a local folder) behave as today; a path the queue hides
  answers `ENOENT` without a request.
- **A later refusal** is reported as group commit reports any refused queued delete (spec
  `2026-11-12-speed-fast.md` §5, "Failures of one item", `delete_failed`): the `unlink` had
  already returned 0; when the batch's answer refuses the item (the file changed on another
  mount: `412`, so `ESTALE`; a folder now at the path: its error), a line goes to
  `.mindmount/errors`, the record is dropped and the file shows again at its next lookup, with
  the folders above it that a local `rmdir` hid, and handles still open on the unlinked file get
  the error at their next `fsync` or `close`. A file already deleted elsewhere (`404`) counts as
  done, as today.

### 3. Folder prefetch (mount)

- **When:** the second lookup miss in one folder within 1 s (`metadata_freshness`) of the
  first. A miss is a lookup that would send a stat: no fresh record, no local answer (status
  folder, local entry, new-folder note). The first miss stats as today.
- **What:** one `GET /v1/list` page of that folder (at most 1,000 names, `LIST_PAGE_SIZE`),
  stored as an opendir listing stores its entries (`push_listed`: records, hides, own changes,
  local kinds win). Lookups in that folder that miss while it is in flight wait for it instead
  of sending their own stat.
- **Answers,** for 1 s (`metadata_freshness`) from when the listing request was sent:
  - name listed: its record from the listing (fresh for the same time), so `lookup`, `getattr`
    and `unlink` need no stat;
  - name not listed, inside the covered range: not found, and the kernel caches that only for
    the time left (at most `negative_ttl`);
  - the covered range: every name for a listing without a next page; with a next page, names up
    to the last listed one in byte order (the server sorts names `COLLATE "C"`). Outside it,
    stat as today.
- **This mount's own changes win** (spec "Newest answer wins"): a name is never answered "not
  found" from a listing while this mount has an inode at that path, a queue entry at or below it
  (`holds_at_or_below`), or a change of the path since the listing request was sent
  (`path_changed_since`). A delete this mount made meanwhile is answered from the queue's hide
  or the dropped record. A folder this mount emptied and keeps (`keep_emptied_folder`) is still
  found.
- **Failures:** a listing that fails never means "not found", and the folder's misses count
  from zero. A listing that gets no HTTP answer (a timeout or a transport error) fails the
  lookup, and every lookup waiting on it, with the error a stat would get (`ETIMEDOUT`, `EIO`),
  without a stat: against a hung server a stat would only wait for the same timeout again. After
  an HTTP error answer (`5xx`, `404`, any other status) the lookups stat.
- **Complete listings answer too:** an opendir listing (every page) and a fresh recursive-read
  snapshot of the folder give the same answers for the same time, covering every name.
- **Freshness across mounts stays at 1 s:** a name another mount creates shows within 1 s.
- No new setting.

## What does not change

API routes and wire types; the batch and group commit rules; `rmdir`'s local answer
(`LastListings` is fed by opendir only); new-folder notes; the kernel's 1 s caches; the paths
with links on the server.

## Tests

- Server: the answers of `stat` for every kind of path, before and after (a guard test); a
  statement count proving one statement besides `BEGIN`, `set_config` and `COMMIT` for the
  common case (through `pg_stat_statements`, enabled in the testkit's Postgres, for a login role
  only that test uses); `query_plans` covers the new statement.
- Mount, core: `unlink` with old, missing and folder records, and a refused delete; folder
  prefetch triggers, answers, ranges, own changes winning, failed listings, single flight.
- Mount, e2e (kernel path): the negative entry's cache time and a name another mount creates;
  a file rewritten on another mount showing again after `rm`; request budgets in `bench.py`.

## How it is measured

One run of `docker/mount-bench/run.sh --profile cloud-like` at the end, alone on the box, and
`run.sh compare` against `20261113T082225Z`: time, ratio, stats and batches per step. Same
gates as PR #48. Never the remote-mount profile (the owner runs it at the very end).

## Out of scope

A change feed, a server folder delete, the remote-mount benchmark.
