# A restore brings the ACL back, and removing a file needs its folder: design

**Status:** both rules agreed with the owner on 2026-12-27; the cases under "A private folder"
are this design's proposal. Code facts are from `main` at `701a9f0`. One PR.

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

- A file that a restore brings back is readable by the same people as when it was deleted, or by
  fewer, unless the admin names another place for it.
- Removing a name from a folder needs write access on that folder, for files as for folders.

## Not in this design

- **Restoring by the file's owner.** Once a file with its own ACL is deleted, only admins can
  restore it, as today.
- **Copies.** A restore whose source file still exists elsewhere is a copy, and takes the ACL of
  where it lands, as `cp` does.
- **Links, history policies, metadata and external keys** still do not come back.
- **A deleted folder with its own ACL that no restored file took its access from.** It is not made
  again. (Everything restored in it had an ACL of its own, which does come back.)

## Rule 1: a restored file gets back the ACL that governed it

Both facts needed are already in the change log, which is never pruned, so this also works for
files deleted before the upgrade and needs no migration:

- the newest `delete` row of a node records its carrier: itself, when it had its own ACL, or the
  folder (or the root) it inherited from;
- every ACL change writes an `acl` row with the full list of entries (`context.acl_entries`).

The ACL that returns is the one in force **when the node was deleted**, not at the moment being
restored. Otherwise restoring an old version could give access back to someone removed since.

### A file with its own ACL

It comes back as its own carrier with those entries, in the same transaction and from its first
row, so no reader sees it in between. This holds with `--to` another free path too, as `mv` keeps a
file's own ACL. The restore writes an `acl` row, so the log shows who has access and why.

If the log has no usable entries, the file comes back with an empty ACL: admins only.

### A private folder

Files usually get their privacy from a folder. Only Alice reads `/priv`, and she deletes the whole
folder. Restoring `/priv/f` or `/priv` must not put `f` under the ACL of `/`.

So for a file that comes back **to its own path** and inherited from a folder `C` when deleted:

| `C` now | The restore |
|---|---|
| Still governs above that path | Nothing special: today's behaviour |
| Its ACL was removed by an admin before it went | Nothing special: the admin opened it |
| Deleted, and nothing is at or under its path | Makes the folder again, with its node id and ACL, then restores into it |
| Deleted, and a folder with its own ACL governs there now | That ACL stays, as it does for `mv` over an existing file |
| Deleted, and the path is in use without an ACL of its own | Refused, `409 already_exists` |
| Moved elsewhere | Refused, `409 already_exists` |

The two refusals exist because either answer would be wrong: giving the new folder the old ACL
would hide other people's new files, and not giving it would publish the old ones. The message
says what to do: set an ACL on the folder and restore again, or restore to another path with
`--to`. A folder restore that meets one refuses as a whole, as it does for any taken path.

With `--to`, a file that inherited its access takes the ACL of the destination, as with `mv`.
The caller chose the place.

The folder keeps its node id so that what else the log says about it holds: the other files
deleted with it are again visible in history to those who could read the folder.

### Who can do this

Nobody new. When the governing carrier is gone, only `fs:admin` sees the deleted file, so only an
admin reaches the new steps. An admin whose token has `paths` needs the remade folder to be inside
them; otherwise the restore is `403 forbidden`.

A file already at the destination (`--overwrite`, or a folder restore writing an older version
over it) keeps the ACL it has, as today.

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
  folder with its own ACL", and the same check on the single and batch deletes.
- A folder restore deletes files that were not there then. For one with its own ACL it needs the
  same access; without it the restore is refused as "part of the folder is not writable".
- **Error:** `403 forbidden`, "moving or deleting a file or folder with its own ACL needs write
  access on the folder above it".
- Admins are not limited. A file that inherits costs no extra query.
- It protects the file's place and ACL, not its content: Alice can still save an empty file.
- **On a mount** the folder already shows as read-only (`0555`), so `rm` and `mv` there already
  fail with `EACCES` for ordinary users. The server now agrees with what the mount shows.

## Compatibility

No wire or schema change. Two calls that succeeded now answer 403 or 409 as above. An older mount
or CLI shows the server's message.

## Tests

Each fails on `main` first.

- Restore: a private file by path, to `--to`, and by its parent folder; Bob stays at 404 for the
  file and its versions, Alice reads it. The ACL changed after the restored version: the newer one
  returns. No entries in the log: admins only. Deleted, restored and deleted again.
- Private folder: each row of the table, for a single file and a folder restore; two nested private
  folders; a token whose `paths` exclude the folder; two restores of one folder's files at once.
- Removal: each row of the second table, singly, in a batch (both of its code paths), and by a
  folder restore.
- The carrier and history invariants hold after each; the feed tells a mount about the new ACL.
- A delete of an ordinary file runs the same statements as before (`statement_counts`).

## Docs

`authentication.md` (the paragraph on moving and deleting), `file-history.md` (a restore brings the
ACL back, replacing "returns its files under the ACL of the folder above it"), and the server and
file-history specs.
