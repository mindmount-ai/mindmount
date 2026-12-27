# A restore brings the ACL back, and removing a file needs its folder: design

**Status:** both rules agreed with the owner on 2026-12-27; how they apply to private folders was
settled in review. Code facts are from `main` at `701a9f0`. One PR, rule 2 first.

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

- A restore that brings a deleted file back never lets more people read it than its last ACL did,
  unless an admin has since set another ACL there, or the caller names another place for it.
- Removing a name from a folder needs write access on that folder, for files as for folders.

## Not in this design

- **Restoring by the file's owner.** Once a file with its own ACL is deleted, only admins can
  restore it, as today.
- **Copies.** A restore whose source file still exists elsewhere is a copy, and takes the ACL of
  where it lands, as `cp` does. So if `f` was moved from `/w` to a private folder, restoring `/w` to
  before the move puts a copy of the old content in `/w` again.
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

Take the carrier `C` that governed the file when it was deleted.

1. **`C` was the file itself.** The file comes back with its own ACL, also with `--to`, as `mv`
   keeps it.
2. **The caller names another path (`--to`)** and the file inherited: it takes the ACL of the
   destination, as `mv` does.
3. **`C` is still a carrier above the path.** The file inherits from the nearest carrier, as today.
   If an admin set an ACL between `C` and the file since, that one counts.
4. **`C` is gone, and an admin has set an ACL at its old path or between it and the file.** That ACL
   counts, as when a file is moved over an existing one.
5. **`C` is gone, and this restores a folder at or above its old path.** The folder comes back as a
   carrier with its ACL and its node id, if no node is at its path and no node below it would change
   carrier. The file inherits from it. (Two gone carriers of one path: the later one comes back.)
6. **Anything else:** the file comes back with an ACL of its own, a copy of `C`'s. This covers one
   file restored alone, a folder path in use, `C` moved away or no longer a carrier, and a file
   whose restore path `C` never covered (`/pub/f` moved to `/priv/f`, deleted, restored at `/pub/f`).

Case 6 is the safe default: nobody's other files change, nothing is refused, and the worst result is
an ACL an admin removes with one command. A later change to the folder's ACL does not reach such a
file.

**Alternatives.** *Only case 6*, never making a folder again: simplest, but a restored private folder
would publish new files put in it. *Refusing when the path is in use*: the advice would be to
restore elsewhere, which can publish the file. *Remaking the folder for a single file too*: the path
lock covers only the file, so a save beside it at the same moment could keep the old carrier and
stay public. A folder restore already holds the lock on everything below it.

### Which entries

- A carrier's **last** entries: its current ones while it is a carrier, else those of its newest
  `acl` row in the change log. Not those at the moment being restored: that could give access back to
  someone removed since. `granted_by` is kept.
- The log has what this needs and is never pruned, so files deleted before the upgrade are covered
  and there is no migration. Every `delete` row records the carrier, and every `PUT /v1/acl` writes
  an `acl` row with the full list. Rows that *remove* an ACL also hold an empty list, so only rows
  whose carrier is the node itself count.
- **No such row:** an empty ACL, admins only. This is for files and folders alike.

A deleted file is matched to `C` by its newest `delete` row. A file that the restore itself deletes
and puts back at an older path (it was moved inside the folder) is matched to its carrier now.

### A different file at the path

A folder restore writes an old version over the file that is there now. If that file is not the
deleted one, inherits its ACL, and the deleted one would come back with an ACL of its own (cases 1
and 6), the path counts as taken and the restore is refused with `409 already_exists`, as for any
taken path. Otherwise Alice's text would land in Bob's public file. A single-file restore already
refuses this without `--overwrite`; with it, the file there keeps its ACL.

### Who, and what is recorded

- When `C` is gone, only `fs:admin` sees the deleted file, so only an admin meets cases 4 and 5. A
  caller who still reads `C` can meet case 6 when `C` moved, and case 1 for a file moved within the
  folder. They gain nothing: the file has the entries it had.
- The ACL is there from the file's first row, in the restore's transaction. Each carrier made writes
  an `acl` row, so the log shows who has access and mounts refresh. A folder made again also writes
  the `policy` row that `PUT /v1/acl` writes for a new anchor.
- The folder's old node id comes back because the other files deleted with it name it in the log:
  their history is again visible to those who read the folder.
- **Cost:** one extra statement per restore for the deleted files' carriers, and one for the entries
  of those that are gone, whatever the number of files.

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
- Admins are not limited. A file that inherits costs no extra query.
- It protects the file's place and ACL, not its content: Alice can still save an empty file.
- **On a mount** the folder already shows as read-only (`0555`), so `rm` and `mv` there already
  fail with `EACCES` for ordinary users. The server now agrees with what the mount shows.

## Compatibility

No wire or schema change. Calls that succeeded now answer 403 or 409 as above.

## Tests

Each fails on `main` first.

- Restore: one test per case, 1 to 6, and per row of the example, reading as Alice and Bob, the file
  and its version list. Case 5 again after case 6 for the same folder.
- An ACL changed after the restored version: the newer one returns. No `acl` row: admins only.
- A different file at the path: `409`, and Bob's file unchanged; the same content or the same ACL
  still restores.
- Removal: each row of the second table, singly, in a batch (both of its code paths), and by a
  folder restore.
- The carrier and history invariants hold after each; the feed tells a mount about the new ACL.
- A delete of an ordinary file runs the same statements as before (`statement_counts`); the new log
  lookups use `changes_node` (`query_plans`).

## Docs

`authentication.md` (the paragraph on moving and deleting), `file-history.md` (a restore brings the
ACL back, replacing "returns its files under the ACL of the folder above it"), and the server and
file-history specs.
