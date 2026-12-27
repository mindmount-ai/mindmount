# Keep a file when another is renamed over it

**Status:** approved by the owner on 2026-12-27, and built. Follows `2026-12-27-parent-write-and-kept-permissions.md` and replaces its
rule 2.

## Problem

Many programs save by writing a temp file and renaming it over the old one. The server treats that as
one file replacing another. `report.md` has 10 versions, and an editor saves it that way. Then:

- `report.md` has a new id, and its version list starts again. The 10 versions belong to the old id.
- The log shows a delete of `report.md` that nobody made.
- Links to `report.md` are gone.
- If `report.md` had its own ACL, only admins can read the 10 versions, and a folder restore by its
  own writer can delete the file.

## Goal

Renaming a file over an existing file is a save of the existing file. `report.md` keeps its id,
versions, links, metadata and external key, and gets the temp file's content. It keeps its ACL too. The temp file ends as a deleted file at its old path.

Programs see no difference: one that still has the temp file open goes on reading and writing.

### Not in scope

- Saves that replace nothing: rename `f` to a backup name (or delete it), then create a new `f`.
  Some editors do this, vim among them in some setups.
- Telling an editor's save from `mv draft.md report.md`. The server cannot, so the rule covers both.
- Joining version lists that earlier renames already split.
- Folder moves, and moves to a free name. They stay as they are.

## The rule

When `POST /v1/move` with `overwrite` moves a file onto a file, one transaction does this:

1. **Check** as today, in the same order. The caller needs write access on both files.
2. **Save** the temp file's content into `report.md`. Large content is taken over by reference, so
   nothing is uploaded or copied in S3. The version number goes up by one. `media_type` becomes the
   temp file's, if it has one.
3. **Remember the temp file's last ETag** on `report.md` (next section).
4. **Delete** the temp file and its own ACL, as `DELETE /v1/files` does.

This reuses the write of a server-side copy (`store/copy.rs`) and the file delete (`store/files.rs`).

**Rule 2's folder check goes away.** It asked for write access on the folder when `report.md` had its
own ACL, because the folder then held a different file. Now it holds the same file, and whoever can
write `report.md` can already `PUT` the same content.

### The temp file's ETag stays good until the next save

An ETag names a file id and a version. A program writes `tmp`, renames it to `report.md`, and writes
one more line through the same open file. The mount sends that line with the ETag of `tmp`, whose id
is gone. The server would answer `412`, and the program would lose the line with `ESTALE`. A second
save by rename, or `rm report.md`, would fail the same way.

So the server accepts either ETag for `report.md`: its own, or the last one of the temp file. Both
name the same bytes.

- It is stored on the row of `report.md`, with the version of `report.md` that took the content. It counts only while `report.md` is still at that version. So
  the next write ends it, and no writer has to remember to clear it.
- It counts wherever the server compares a tag with the current version: `If-Match` on reads,
  writes, deltas and deletes, `If-None-Match` on reads, a move's `target_if_match`, a copy's source
  tag, and the same fields in a batch and a file restore. One function does the comparison for all.
- Answers always carry the file's own ETag.
- It is a list, for a chain: `a` is renamed over `b`, then `b` over `c`, and a program still has `a`
  open. `c` then accepts the last ETags of both. At most 8 are kept, the newest first.
- Lost updates are still caught. Once anyone else saves `report.md`, the temp file's ETag fails with
  `412`, like any old one.

### ACL

| `report.md` has its own ACL | The temp file has its own ACL | Result |
|---|---|---|
| yes | no or yes | that of `report.md` stays |
| no | no | `report.md` keeps its folder's |
| no | yes | `report.md` keeps its folder's; the temp file's ACL ends with it |

So a rename over a file does what `cp` followed by `rm` does, and never changes who can read
`report.md`. Example: `/team` is readable by Alice and Carol, and Alice renames `/share/draft.md`, which
only she and Bob can read, over `/team/report.md`. Alice and Carol read the new content; Bob does not.
Alice could do the same with a copy: write access always includes read access.

An earlier version gave `report.md` the temp file's ACL in the last row, to keep that content private.
The final review found that Bob could then read all old versions of `report.md`. The owner chose this
rule on 2026-12-27. A file moved to a free name keeps its own ACL, as before.

### History

- **`report.md`** gets a version by the rules of any save. In a folder that keeps history, that is a
  version of kind `save`; two saves by the same person in one minute become one version; equal content
  makes none. In a folder that keeps no history, no version is made.
- **The temp file** gets a delete version if its folder keeps history.
- No `move` version is made. That kind stays for a file that changes its path.

### Log and change feed

Rows with one `operation_id`, in this order: `write` on
`report.md`, `delete` on the temp file, and `unlink` for each link to the temp file. There is no `move`
row, and nothing writes `acl_kept_from` any more. Neither row names the other path, because someone
who can read `report.md` may not be allowed to know where the content came from.

**One gap in the change feed must be closed.** When a file with its own ACL is deleted, its entries go
with it, so the feed cannot tell that a caller could read it, and sends them nothing. Another mount
then keeps listing the file. A plain `DELETE` has this gap today; rule 2 avoided it for renames with an
extra `acl` row. The fix covers both: the delete of a file with its own ACL makes the feed tell mounts
to list its folder again (`relist`), which names no file.

## The mount

One small change, for speed. Nothing else in the mount needs to know.

After the rename, the mount's cached copy is stored under the temp file's id and version. At the next
open it asks "changed since this ETag?". The server knows the ETag and answers `304 Not Modified`, so
nothing is downloaded. The change: the mount then keeps the copy under the new version, so later
opens send no request, as today. If this fails, the cost is one request.

**Handles on the replaced file** keep reading its old content, as today. A large file that is not in
the cache fails with `ESTALE`, also as today.

**Other mounts** see an ordinary save of `report.md`.

## What gets lost

- **The temp file's external key, metadata and links.** `draft.md` has the key `doc-42`. After
  `mv draft.md report.md`, a lookup of `doc-42` finds nothing. Today the key moves along. The mount
  sets none of these; API clients can.
- **`draft.md`'s own versions** stay under `draft.md`, as a deleted file. If it had its own ACL, only
  admins can read them, as for any deleted file.
- **The log says `draft.md` was deleted.** The shared `operation_id` is the only link to the save of
  `report.md`.

## Failure and concurrency

- One transaction: a refused or failed move changes neither file.
- Both paths are locked exclusively, as for any move. Both file rows are locked `FOR UPDATE` in id
  order, before any version or folder row.
- A retry with the same idempotency key gets the first answer. Exception: a caller who could write the
  temp file only through its own ACL no longer has access to its path, and gets that error instead.
- The temp file's chunks go to the delete queue. The worker keeps each chunk that a file or a version
  still holds, so the content of `report.md` is safe.

## Migration and upgrade

A new migration adds two nullable columns to `nodes`. Existing rows need no change.

Server and mounts can be upgraded in any order. An old mount works: the server accepts the ETags it
sends. It only sends one small request more when it opens such a file. Going back to an old server is
safe as well: it ignores the columns, and renames work as before.

## Approaches

- **Keep the old file, and accept the temp file's ETag until the next save (chosen).** Id, versions,
  links and log are right without extra rules, and the mount hardly changes.
- **Keep the old file, and return the new ETag to the mount.** No migration. But the mount must move
  every open file, unsaved buffer and cache to the new ETag while reads are running. The review found
  four ways to get that wrong, one of which loses unsaved data. Old mounts would fail at the second
  save by rename.
- **Keep the temp file, and give it the old versions.** The id still changes, the log still shows the
  false delete, and links need code of their own.

## Costs

- A small file's content (up to the inline limit) is copied inside Postgres on each such rename.
- More than one ETag is good for a file for a while. The API guide says so.

## Tests

Server:

- **Identity:** id, versions, links, metadata, external key and creation time stay; the content is the
  temp file's, for small text, small binary and large files.
- **ETag:** after the rename, each place that takes a tag accepts both. After one more write, a
  metadata change included, each refuses the temp file's.
- **ACL:** the four cases, with who can read the file; a reader of only the temp file reads no old
  version. Write access on the file
  but not on its folder is enough.
- **History:** kept at both paths, at one, at neither; equal content; two saves in one minute.
- **Folder restore:** Alice saves `/wide/f` (own ACL) by rename, then restores `/wide` to a moment
  before. `f` is there with its old content.
- **Log:** the rows, their order and `operation_id`.
- **Safety:** `403` and `412` change nothing; a keyed retry; after the delete queue ran, a large
  `report.md` still reads in full; two opposite renames at once end without a deadlock.

Mount, on FUSE core and NFS:

- Rename, then write on through the same open file: the write is saved. Also with part of the file
  unsaved before the rename.
- Two saves by rename with no read between; then `rm`; then `echo x >` on a file saved by rename.
- A large temp file is read on across the rename, with a read and a read-ahead in flight.
- Reading after such a save downloads nothing, and the second open sends no request. Small and large
  files.
- Another mount stops listing a deleted file that had its own ACL, after a rename and after a plain
  delete.

- A program that writes on after two such renames in a chain.

Real mount, FUSE and NFS: a save through a temp file keeps the id; writing on after the rename; more
saves and a delete with no read between.

## What goes away

`keep_replaced_acl`, `acl_kept_from`, the check of the destination's folder that rule 2 added, and the
replaced-file delete with its history step in `store/moves.rs`. Log rows that already have
`acl_kept_from` stay.

## Documents

Server spec ("Move", invariant 4, History, conditional requests), mount spec ("Rename"), the API,
authentication, file history and mount guides, and a note in the earlier spec that rule 2 is replaced.
