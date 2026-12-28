# A restore brings the ACL back, and removing a file needs its folder: design

**Status:** both rules agreed with the owner on 2026-12-27. How rule 1 treats a folder path that is in
use (the example's last row) is this design's default, for the owner to confirm in the PR. Code facts
are from `main` at `701a9f0`. One PR, rule 2 first.

A **carrier** is a file or folder with its own ACL; everything else takes the ACL of the nearest
carrier above it (`docs/glossary.md`).

## Why

Throwaway tests on `main` showed both problems.

1. **A restore can make a private file public.** Everyone reads `/w`; only Alice reads
   `/w/secret`. Alice deletes it and an admin restores it. Bob's read goes from 404 to 200, and he
   can list its versions. Restoring the folder `/w` does the same. The delete removes the file's
   ACL entries with its row, and the restore gives the file the ACL of the folder it lands in.
2. **Write access to one file is enough to remove it from its folder.** Alice can read `/ro` and
   write only `/ro/a`, which has its own ACL. She cannot add a file to `/ro`, but she can delete
   `/ro/a` or move it away, alone or in a batch. For folders that was fixed in
   [the parent write design](2026-12-27-parent-write-and-kept-permissions.md), which left files out.

## Goals

- A restore that brings a deleted file back gives nobody access that the file's last ACL did not give,
  unless the caller names another place for it.
- Removing a name from a folder needs write access on that folder, for files as for folders.

## Not in this design

- **Restoring by the file's owner.** Once a file with its own ACL is deleted, only admins can
  restore it, as today.
- **Copies.** A restore whose source file still exists elsewhere is a copy, and takes the ACL of
  where it lands, as `cp` does. So if `f` was moved from `/w` to a private folder, restoring `/w` to
  before the move puts a copy of the old content in `/w` again. It is refused only where another file,
  open to more people, holds the path (see "A different file at the path").
- **Making a private folder again by hand.** After `/priv` is deleted, a new `/priv` has the ACL of
  the folder above. The authentication guide says so.
- **Links, history policies, metadata and external keys** still do not come back. A folder that
  comes back with its ACL inherits the history policy above it.

## Rule 1: a restored file gets back the ACL that governed it

**Example.** Everyone reads `/`. Only Alice reads `/priv`, which holds `f` and `g`. She deletes the
folder. Bob makes a new `/priv/notes`, which everyone reads.

| An admin restores | `f` | New files in `/priv` |
|---|---|---|
| `/priv/f` | back, only Alice reads it (its own ACL) | everyone, as before |
| `/priv`, had Bob not used the path | back, only Alice reads it (the folder's ACL) | only Alice: the folder's ACL is back |
| `/priv`, with Bob's file there | back, only Alice reads it (its own ACL) | everyone: Bob's file is not hidden |

(In the last row, if the history of `/priv` is on, the restore deletes Bob's file, as it does with any
file that was not there then. Nothing is left in the way, so the folder's ACL comes back.)

### The rule

The file's **last ACL** is the one that governed it when it was deleted: its own, or that of the carrier
it inherited from.

1. **It had its own ACL:** it gets that back, also with `--to`, as `mv` keeps it.
2. **It inherited, and the caller names another path (`--to`):** it takes the ACL of the destination, as
   with `mv`.
3. **It inherited otherwise:** it inherits again if the carrier above it now is the same one, or grants
   nothing the last ACL did not. If not, it comes back with a copy of its last ACL as its own.

Before 3 is decided, a **folder restore brings back the carrier folders** its files need: a folder with
its own ACL when it was deleted, that governed a file coming back below it, and that lies at or below the
restored folder. It returns with its ACL and its node id, unless its path is in use or a node below it
would change carrier. Of two such folders at one path, the later one returns.

"Grants nothing the last ACL did not" compares entries: each entry of the carrier above must be covered
by one of the last ACL, for the same principal or for `tenant:*`, with at least the same rights. It is
strict: when unsure the file gets the copy. So:

| Only Alice read `/priv/f`; now | `f` comes back |
|---|---|
| `/priv` still has its ACL | inheriting, as today |
| an admin opened `/priv` to Bob | inheriting: the same carrier |
| `/priv` was made again, open to everyone, by anyone | with a copy of the old ACL |
| `/priv` was made again and closed to Alice too | inheriting: the new ACL is tighter |
| `/priv` was moved, or lost its ACL | with a copy of the old ACL |
| `f` was last in `/priv`, and is restored to `/pub/f`, where it was before | with a copy of `/priv`'s ACL |

A copy has a cost: later changes to the folder's ACL do not reach that file, and a folder restore can
make up to one per file (1,000). To get the folder's ACL back instead, move what is at the path away and
restore the folder. The file-history guide says so.

**Alternatives.** *Only copies*, never bringing a folder back: new files in a restored private folder
would be public. *Refusing when the path is in use*: the way out would be to restore elsewhere, which can
publish the file. *Bringing the folder back for a single file too*: the path lock covers only the file, so
a save beside it at the same moment could keep the old carrier. A folder restore holds the lock on
everything below it. *Deciding by which ACL was set when, and where*: four leaks were found in review.

### Which entries

- A carrier's entries now while it is one, else those of its newest `acl` row in the change log, which
  is never pruned: so files deleted before the upgrade are covered, and there is no migration. Not the
  entries at the moment being restored: that could give access back to someone removed since.
- Every `PUT /v1/acl` writes an `acl` row with the full list. Rows that *remove* an ACL hold an empty
  list too, so only rows whose carrier is the node itself count.
- **No such row:** an empty ACL, admins only.

A deleted file's carrier is on its newest `delete` row. For a file that the restore itself deletes and
puts back at an older path (it was moved inside the folder) it is the carrier it has now.

### A different file at the path

A folder restore writes an old version over the file that is there now. When that is not the file that
was there, the old text gets the ACL of the file there. So the same comparison applies, also when the
old file still exists elsewhere, for example after two files swapped names: if that ACL grants something
the old file's ACL (its last one, or its current one) did not, the path counts as taken and the restore is refused
with `409 already_exists`, as for any taken path. A single-file restore already refuses a different file
without `--overwrite`; with it, the file there keeps its ACL.

### Who, and what is recorded

- When the carrier's node is gone, only `fs:admin` sees the deleted file, as today. Others can meet the
  new steps when the carrier was moved or the file moved within the restored folder. They gain nothing:
  the comparison sees to that.
- The ACL is there when the restore commits, never later. Each new carrier writes an `acl` row, so the log
  shows who has access and mounts refresh, and `granted_by` names who restored. A folder that returns also
  writes the `policy` row that `PUT /v1/acl` writes for a new anchor.
- The folder returns with its old node id because the other files deleted with it name it in the log:
  their history is again visible to those who read the folder.
- **Cost:** at most five lookups per restore, whatever the number of files, then a few writes for each
  file or folder that gets its own ACL. Finding an ACL reads the file's log back to its last `acl` row:
  0.8 ms for a file saved 5,000 times since (measured), so there is no new index.

## Rule 2: removing a file that has its own ACL

> To delete or move a file, the caller needs write access on the file (as today). If the file has
> its own ACL, the caller also needs write access on the carrier that governs its parent folder.

| Alice writes `/ro/a`, reads `/ro` | Today | New |
|---|---|---|
| Edits `/ro/a`, or renames another file over it | 200 | 200 |
| `DELETE /v1/files/ro/a`, or a batch delete | 204 | 403 |
| Moves `/ro/a` away, or renames it over another file | 200 | 403 |
| Deletes or moves a plain folder that holds `a`, without write access above it | 200 | 403 |
| Any of these on a file without its own ACL | as `/ro` allows | the same |

- It is `Access::check_subtree_removable`'s rule with "folder with its own ACL" widened to "file or
  folder with its own ACL", and the same check on the single delete, the batch delete and a rename
  over another file.
- A folder restore deletes files that were not there then. For one with its own ACL it needs the
  same access, or the whole restore is refused with the same error.
- **Error:** `403 forbidden`, "moving or deleting a file or folder with its own ACL needs write
  access on the folder above it".
- Admins are not limited. A file that inherits costs no extra query; one with its own ACL costs one
  lookup of its folder's carrier, also in a batch.
- It protects the file's place and ACL, not its content: Alice can still save an empty file.
- **On a mount** the folder already shows as read-only (`0555`), so `rm` and `mv` there already
  fail with `EACCES` for ordinary users. The kernel lets root and some NFS clients past those modes, and
  the mount sends deletes later, so it refuses such an `rm` itself, as it does a `create`: else `rm` would
  succeed and the file come back.

## Compatibility

No wire or schema change. Calls that succeeded now answer 403 or 409 as above. Files an earlier restore
already made public are not repaired.

## Tests

Each fails on `main` first.

- Restore: each row of both tables, for one file and by the folder, reading as Alice and Bob: the file,
  its version list, and who has access. The folder after one of its files was restored alone.
- An ACL changed after the restored version: the newer one returns. No `acl` row: admins only.
- A different file at the path, with and without its own ACL: `409` and nothing changed; the same content,
  or a tighter ACL, still restores.
- A caller who is not an admin restoring after the carrier moved.
- Removal: each row of the second table, singly, in a batch (both of its code paths), and by a
  folder restore.
- The carrier and history invariants hold after each; the feed tells a mount about the new ACL.
- A delete of an ordinary file runs the same statements as before (`statement_counts`); the new log
  lookups use `changes_node` (`query_plans`).

## Docs

`authentication.md` (the paragraph on moving and deleting), `file-history.md` (a restore brings the
ACL back, replacing "returns its files under the ACL of the folder above it"), and the server and
file-history specs.
